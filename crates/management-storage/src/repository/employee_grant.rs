//! Trusted management issuance for a fresh deployment's employee bearer grant.
//! Only the irreversible verifier enters PostgreSQL. Employee model access is
//! derived from an exact already-published Plan set, never a supplied model map.
use super::{publication, queries, records};
use crate::{PgError, PgPool};
use hiroute_domain::*;
use serde::Serialize;
use std::collections::BTreeSet;

#[derive(Clone)]
pub struct EmployeeGrantSpec {
    pub workspace: WorkspaceId,
    pub grant_id: String,
    pub protocol: AgentIngressProtocolV1,
    pub plans: BTreeSet<AgentPlanId>,
    pub expected_publication_revision: GatewayPublicationRevision,
    pub expected_generation: u64,
}
impl EmployeeGrantSpec {
    pub fn validate(&self) -> Result<(), EmployeeGrantError> {
        let employee = self
            .grant_id
            .strip_prefix("employee/")
            .ok_or(EmployeeGrantError::InvalidInput)?;
        if employee.is_empty()
            || employee.len() > 128
            || !employee
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
            || self.plans.is_empty()
            || self.plans.len() > 32
            || self.expected_generation.checked_add(1).is_none()
        {
            return Err(EmployeeGrantError::InvalidInput);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Serialize, thiserror::Error)]
#[serde(rename_all = "snake_case")]
pub enum EmployeeGrantError {
    #[error("invalid employee grant input")]
    InvalidInput,
    #[error("employee bearer file is unavailable or invalid")]
    SecretFile,
    #[error("a selected Plan is not published or routable for this protocol")]
    PlanUnavailable,
    #[error("employee grant publication or generation changed")]
    PublicationConflict,
    #[error("a control operation or publication still owns the workspace")]
    ControlPending,
    #[error("management authority is unavailable")]
    AuthorityUnavailable,
    #[error("employee grant storage is unavailable")]
    StorageUnavailable,
}
impl From<PgError> for EmployeeGrantError {
    fn from(error: PgError) -> Self {
        match error {
            PgError::Configuration => Self::InvalidInput,
            PgError::Permission | PgError::Authentication => Self::AuthorityUnavailable,
            _ => Self::StorageUnavailable,
        }
    }
}
impl From<PortError> for EmployeeGrantError {
    fn from(error: PortError) -> Self {
        match error.code {
            PortErrorCode::Conflict => Self::PublicationConflict,
            PortErrorCode::InvalidData => Self::InvalidInput,
            PortErrorCode::PermissionDenied => Self::AuthorityUnavailable,
            _ => Self::StorageUnavailable,
        }
    }
}

#[derive(Serialize)]
pub struct EmployeeGrantReceipt {
    pub schema: &'static str,
    pub workspace_id: WorkspaceId,
    pub grant_id: String,
    pub generation: u64,
    pub publication_revision: GatewayPublicationRevision,
    pub publication_digest: CanonicalDigest,
    /// G0 payload identity used by Gateway readiness and request trust. The T93
    /// immutable record hash above names different bytes and is not substituted.
    pub gateway_publication_digest: String,
    pub model_grant_digest: CanonicalDigest,
    pub model_aliases: Vec<String>,
    pub existing: bool,
}
fn receipt(
    record: &PublicationRecordV1,
    grant: &GatewayAccessGrantV1,
    existing: bool,
) -> Result<EmployeeGrantReceipt, EmployeeGrantError> {
    let gateway_publication_digest = record
        .gateway_snapshot()
        .map_err(|_| EmployeeGrantError::StorageUnavailable)?
        .payload_digest
        .clone();
    Ok(EmployeeGrantReceipt {
        schema: "hiroute.employee-grant-published/v1",
        workspace_id: record.workspace_id.clone(),
        grant_id: grant.grant_id.clone(),
        generation: grant.generation,
        publication_revision: record.publication_revision,
        publication_digest: record.digest.clone(),
        gateway_publication_digest,
        model_grant_digest: grant.model_grant.digest.clone(),
        model_aliases: grant.model_grant.routes.keys().cloned().collect(),
        existing,
    })
}
fn desired(
    spec: &EmployeeGrantSpec,
    baseline: &GatewayPublicationV1,
    verifier: CanonicalDigest,
) -> Result<GatewayAccessGrantV1, EmployeeGrantError> {
    let scope = AgentModelGrantV2::from_plan_ids(spec.protocol, spec.plans.clone(), baseline)
        .map_err(|_| EmployeeGrantError::PlanUnavailable)?;
    GatewayAccessGrantV1::new(
        &spec.grant_id,
        spec.expected_generation
            .checked_add(1)
            .ok_or(EmployeeGrantError::InvalidInput)?,
        verifier,
        spec.protocol,
        scope,
    )
    .map_err(|_| EmployeeGrantError::InvalidInput)
}
fn identical(current: &GatewayExecutableGrantV2, desired: &GatewayAccessGrantV1) -> bool {
    current.grant_id == desired.grant_id
        && current.generation == desired.generation
        && current.bearer_token_sha256 == desired.bearer_token_sha256
        && current.model_grant == desired.model_grant
}

impl PgPool {
    /// Caller must hold the trusted management database identity. No Gateway,
    /// employee token or supplied publication bytes can invoke this authority.
    /// A lost response retries against the same baseline, generation and bearer.
    pub async fn publish_employee_grant(
        &self,
        spec: &EmployeeGrantSpec,
        material: &AgentAccessGrantMaterial,
    ) -> Result<EmployeeGrantReceipt, EmployeeGrantError> {
        spec.validate()?;
        self.check_rollback(crate::migration::CURRENT_CONTROL_VERSION)
            .await?;
        self.require_import_cutover().await?;
        let schema = self.config.schema.as_str();
        let mut db = self.get().await?;
        crate::backup_gate::require_open(&db, schema).await?;
        let tx = db
            .transaction()
            .await
            .map_err(|_| EmployeeGrantError::StorageUnavailable)?;
        tx.batch_execute("SET LOCAL synchronous_commit=on")
            .await
            .map_err(|_| EmployeeGrantError::StorageUnavailable)?;
        records::lock_workspace(&tx, schema, spec.workspace.as_str()).await?;
        let active = publication::active_in(&tx, schema, &spec.workspace)
            .await?
            .ok_or(EmployeeGrantError::PlanUnavailable)?;
        let current = active
            .verify_current()
            .map_err(|_| EmployeeGrantError::StorageUnavailable)?;
        let occupied: bool = tx.query_one(&format!("SELECT EXISTS(SELECT 1 FROM \"{schema}\".writer_claim WHERE workspace_id=$1) OR EXISTS(SELECT 1 FROM \"{schema}\".operations WHERE workspace_id=$1 AND finalization_pending) OR EXISTS(SELECT 1 FROM \"{schema}\".publication_heads WHERE workspace_id=$1 AND prepared_revision IS NOT NULL)"), &[&spec.workspace.as_str()]).await.map_err(|_| EmployeeGrantError::StorageUnavailable)?.get(0);
        if occupied {
            return Err(EmployeeGrantError::ControlPending);
        }
        let mut heads = queries::heads_in(&tx, schema, &spec.workspace).await?;
        let mut published = current.plan_heads.clone();
        heads.sort_by(|left, right| left.reference.plan_id.cmp(&right.reference.plan_id));
        published.sort_by(|left, right| left.reference.plan_id.cmp(&right.reference.plan_id));
        if heads != published {
            return Err(EmployeeGrantError::PublicationConflict);
        }
        let (baseline, _) = publication::exact_record(
            &tx,
            schema,
            &spec.workspace,
            spec.expected_publication_revision,
        )
        .await?
        .ok_or(EmployeeGrantError::PublicationConflict)?;
        let baseline = baseline
            .verify_current()
            .map_err(|_| EmployeeGrantError::StorageUnavailable)?;
        let grant = desired(spec, &baseline, material.sha256())?;
        if current
            .grants
            .iter()
            .any(|current| identical(current, &grant))
        {
            let receipt = receipt(&active, &grant, true)?;
            tx.commit()
                .await
                .map_err(|_| EmployeeGrantError::StorageUnavailable)?;
            return Ok(receipt);
        }
        if active.publication_revision != spec.expected_publication_revision
            || current
                .grants
                .iter()
                .find(|current| current.grant_id == spec.grant_id)
                .map_or(0, |current| current.generation)
                != spec.expected_generation
        {
            return Err(EmployeeGrantError::PublicationConflict);
        }
        if current.grants.iter().any(|previous| {
            previous.grant_id == grant.grant_id
                && previous.bearer_token_sha256 == grant.bearer_token_sha256
                && previous.model_grant == grant.model_grant
        }) {
            // Advancing a generation with unchanged material and permissions is
            // not bearer rotation. Exact committed replay returned above.
            return Err(EmployeeGrantError::InvalidInput);
        }
        let revision = GatewayPublicationRevision::new(
            active
                .publication_revision
                .get()
                .checked_add(1)
                .ok_or(EmployeeGrantError::PublicationConflict)?,
        )
        .map_err(|_| EmployeeGrantError::PublicationConflict)?;
        let next = current
            .next_with_access_grant(revision, grant.clone())
            .map_err(|_| EmployeeGrantError::PublicationConflict)?;
        let record = PublicationRecordV1::from_publication(spec.workspace.clone(), &next)
            .map_err(|_| EmployeeGrantError::InvalidInput)?;
        publication::prepare_in(
            &tx,
            schema,
            &record,
            Some(spec.expected_publication_revision),
        )
        .await?;
        publication::activate_in(
            &tx,
            schema,
            &spec.workspace,
            record.publication_revision,
            &record.digest,
        )
        .await?;
        let receipt = receipt(&record, &grant, false)?;
        tx.commit()
            .await
            .map_err(|_| EmployeeGrantError::StorageUnavailable)?;
        Ok(receipt)
    }
}

#[cfg(test)]
#[path = "employee_grant_tests.rs"]
mod tests;
