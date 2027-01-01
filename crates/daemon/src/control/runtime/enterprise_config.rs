//! Enterprise management adapts the existing Application ports to the workspace PG owner.
use hiroute_application::control::{ControlReadError, ControlStatePort, ControlStateSnapshotV1};
use hiroute_application::trust::context::{TrustContextV1, TrustRunV1};
use hiroute_application_api::{CanonicalDigest, PrincipalKind, RevisionSetV1};
use hiroute_domain::{
    AgentPlanId, ControlRepositoryPort, IdempotencyScopeV1, OperationId, OperationV1,
    PlanLifecycleV1, PortResult, ProtectedApplyCapability, PublicationRecordV1,
    TrustPopulationQueryV1, TrustTaskPopulationV1, WorkspaceId,
};
use hiroute_integrations::TrustedReleaseCatalog;
use hiroute_management_storage::repository::PgControlRepository;
use std::{collections::BTreeMap, sync::Arc};

mod client_access;
mod context;
mod decision;
mod model_catalog;
pub(crate) mod mutation;
mod prices;
pub(crate) mod provider;
mod routing;

pub(crate) struct EnterpriseConfig {
    pub(crate) repository: PgControlRepository,
    pub(crate) catalog: Arc<TrustedReleaseCatalog>,
    pub(crate) publication: Arc<mutation::EnterprisePublication>,
}

impl EnterpriseConfig {
    pub(crate) fn new(
        repository: PgControlRepository,
        catalog: Arc<TrustedReleaseCatalog>,
        publication: Arc<mutation::EnterprisePublication>,
    ) -> Self {
        Self {
            repository,
            catalog,
            publication,
        }
    }

    pub(crate) fn active_publication(
        &self,
        workspace: &WorkspaceId,
    ) -> PortResult<Option<PublicationRecordV1>> {
        self.publication.active(workspace)
    }
}

pub(crate) fn principal(kind: PrincipalKind) -> Result<&'static str, ControlReadError> {
    match kind {
        PrincipalKind::InteractiveUser => Ok("interactive-user"),
        PrincipalKind::Desktop => Ok("desktop"),
        PrincipalKind::Skill | PrincipalKind::SealedCollaboration => Err(ControlReadError::Denied),
    }
}

impl ControlStatePort for EnterpriseConfig {
    fn try_observation_revision(
        &self,
        workspace: &WorkspaceId,
        deadline: std::time::Instant,
    ) -> Result<hiroute_application::control::ControlReadAttempt<u64>, ControlReadError> {
        if std::time::Instant::now() >= deadline {
            return Err(ControlReadError::Unavailable);
        }
        let revisions = self.revisions(workspace)?;
        if std::time::Instant::now() >= deadline {
            return Err(ControlReadError::Unavailable);
        }
        Ok(hiroute_application::control::ControlReadAttempt::Ready(
            revisions.target,
        ))
    }

    fn try_validate_observation_capability(
        &self,
        raw: &str,
        workspace: &WorkspaceId,
        kind: PrincipalKind,
        operation: &str,
        digest: &CanonicalDigest,
        deadline: std::time::Instant,
    ) -> Result<hiroute_application::control::ControlReadAttempt<u64>, ControlReadError> {
        if std::time::Instant::now() >= deadline {
            return Err(ControlReadError::Unavailable);
        }
        let revisions = self.revisions(workspace)?;
        self.validate_protected_capability(raw, workspace, kind, operation, digest, &revisions)?;
        if std::time::Instant::now() >= deadline {
            return Err(ControlReadError::Unavailable);
        }
        Ok(hiroute_application::control::ControlReadAttempt::Ready(
            revisions.target,
        ))
    }

    fn trust_plan_ids(&self, workspace: &WorkspaceId) -> Result<Vec<String>, ControlReadError> {
        let heads = self
            .repository
            .plan_heads(workspace)
            .map_err(super::map_port)?;
        Ok(heads
            .into_iter()
            .filter(|head| head.status == PlanLifecycleV1::Enabled)
            .map(|head| head.reference.plan_id.as_str().to_owned())
            .collect())
    }

    fn trust_context(
        &self,
        workspace: &WorkspaceId,
        plan_id: &str,
    ) -> Result<TrustContextV1, ControlReadError> {
        let plan_id = AgentPlanId::parse(plan_id).map_err(|_| ControlReadError::NotFound)?;
        let head = self
            .repository
            .plan_head(workspace, &plan_id)
            .map_err(super::map_port)?
            .ok_or(ControlReadError::NotFound)?;
        let version = self
            .repository
            .lookup_exact_plan_version(&head.reference)
            .map_err(super::map_port)?;
        // This runtime holds one immutable bundled catalog for its lifetime.
        let generation = CanonicalDigest::of(&head).map_err(|_| ControlReadError::Corrupt)?;
        super::trust::context_from_plan(head, version, &self.catalog, generation)
    }

    fn trust_primary_bindings(
        &self,
        workspace: &WorkspaceId,
        plan_id: &str,
        revision: Option<u64>,
        branch_id: Option<&str>,
    ) -> Result<Vec<String>, ControlReadError> {
        let plan_id = AgentPlanId::parse(plan_id).map_err(|_| ControlReadError::NotFound)?;
        let versions = self
            .repository
            .published_plan_versions_for_trust(workspace, &plan_id, revision)
            .map_err(super::map_port)?;
        Ok(super::trust::primary_bindings(versions, branch_id))
    }

    // Worker task/run history is workstation Runtime data. Enterprise Trust uses
    // the observed PG stages without adding workstation-only outcome evidence.
    fn trust_task_population(
        &self,
        workspace: &WorkspaceId,
        _query: &TrustPopulationQueryV1,
        _from_ms: i64,
        _to_ms: i64,
    ) -> Result<TrustTaskPopulationV1, ControlReadError> {
        if workspace != self.repository.workspace() {
            return Err(ControlReadError::Denied);
        }
        Ok(TrustTaskPopulationV1::default())
    }

    fn trust_runs(
        &self,
        workspace: &WorkspaceId,
        _ids: &[String],
    ) -> Result<BTreeMap<String, TrustRunV1>, ControlReadError> {
        if workspace != self.repository.workspace() {
            return Err(ControlReadError::Denied);
        }
        Ok(BTreeMap::new())
    }

    fn revisions(&self, workspace: &WorkspaceId) -> Result<RevisionSetV1, ControlReadError> {
        self.repository
            .current_revisions(workspace)
            .map_err(super::map_port)
    }

    fn snapshot(
        &self,
        workspace: &WorkspaceId,
    ) -> Result<ControlStateSnapshotV1, ControlReadError> {
        let revisions = self.revisions(workspace)?;
        let snapshot = ControlStateSnapshotV1 {
            revisions: revisions.clone(),
            desired_state: self
                .repository
                .desired_state(workspace)
                .map_err(super::map_port)?,
            recoverable_operations: self
                .repository
                .recoverable_operations()
                .map_err(super::map_port)?,
        };
        if revisions != self.revisions(workspace)? {
            return Err(ControlReadError::SnapshotChanged);
        }
        Ok(snapshot)
    }

    fn operation(&self, id: &OperationId) -> Result<Option<OperationV1>, ControlReadError> {
        self.repository.load_operation(id).map_err(super::map_port)
    }

    fn operation_for_idempotency(
        &self,
        workspace: &WorkspaceId,
        kind: PrincipalKind,
        operation: &str,
        key: &str,
    ) -> Result<Option<OperationV1>, ControlReadError> {
        let scope = IdempotencyScopeV1::new(principal(kind)?, operation, key)
            .map_err(|_| ControlReadError::Corrupt)?;
        self.repository
            .operation_for_idempotency(workspace, &scope)
            .map_err(super::map_port)
    }

    fn validate_protected_capability(
        &self,
        raw: &str,
        workspace: &WorkspaceId,
        kind: PrincipalKind,
        operation: &str,
        digest: &CanonicalDigest,
        revisions: &RevisionSetV1,
    ) -> Result<(), ControlReadError> {
        let capability =
            ProtectedApplyCapability::new(raw.to_owned()).map_err(|_| ControlReadError::Denied)?;
        self.repository
            .verify_apply_authorization(
                &capability,
                workspace,
                principal(kind)?,
                operation,
                digest,
                revisions,
            )
            .map(|_| ())
            .map_err(super::map_port)
    }
}
