//! Source-side business witnesses. All queries use the caller's pinned read transactions.
use std::collections::BTreeSet;

use hiroute_domain::{
    AgentAccessGrantScopeV1, CanonicalDigest, ClassifierAuthHeaderV1, ComplexityClassifierModeV1,
    ComputeManagementSourceV2, ConnectorRuntimeKind, CredentialPoolV1, CredentialRefV1,
    DecisionServiceRecord, GatewayAuthenticationSemanticsV1, GatewayExecutableCandidateV2,
    GatewayPublicationRevision, GatewayPublicationV1, PlanHeadV1, PlanVersionV1,
    PublicationRecordV1, RequestOwnedRouteV1, WorkspaceId,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

use crate::LocalStorageError;
mod routing;
use routing::{policies, publications};

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct SourceEvidence {
    pub policy_summary_digest: String,
    pub policy_version_count: u64,
    pub policy_heads: Vec<PlanHeadV1>,
    pub publication_count: u64,
    pub publication_heads: Vec<PublicationHeadEvidence>,
    pub credential_ids: Vec<String>,
    /// CPA bridge capabilities require destination-side resolution before cutover.
    pub external_credential_refs: Vec<ExternalCredentialReference>,
    /// Recovery of the listed pending Operations must publish these heads before cutover.
    pub unpublished_grant_ids: Vec<String>,
    pub pending_operation_ids: Vec<String>,
    pub budget_balances: Vec<BudgetBalanceEvidence>,
    pub accounting: Vec<TableEvidence>,
    pub idempotency: Vec<TableEvidence>,
    pub deletion_barriers: Vec<TableEvidence>,
    pub pending_work: Vec<TableEvidence>,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct ExternalCredentialReference {
    pub connector_runtime: ConnectorRuntimeKind,
    pub credential_ref: String,
    pub destination_ref: String,
}

type GrantIdentity = (String, u64, String, String);

struct Publications {
    count: u64,
    heads: Vec<PublicationHeadEvidence>,
    grants: BTreeSet<GrantIdentity>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PublicationHeadEvidence {
    pub workspace_id: String,
    pub generation: u64,
    pub active_revision: Option<u64>,
    pub active_digest: Option<String>,
    pub lkg_revision: Option<u64>,
    pub lkg_digest: Option<String>,
}

/// Counts cover the complete table, including completed effects and retained barriers.
/// The database manifest binds the corresponding table's complete row digest.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct TableEvidence {
    pub database: String,
    pub table: String,
    pub row_count: u64,
}

/// Preserve the durable spending account across a change of storage engine.
/// A configured budget limit cannot be used to reconstruct these counters.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct BudgetBalanceEvidence {
    pub workspace_id: String,
    pub budget_id: String,
    pub currency: String,
    pub budget_epoch: u64,
    pub balance_micros: i64,
    pub reserved_micros: u64,
    pub spent_micros: u64,
    pub lifetime_spent_micros: u64,
    pub renewal_index: u64,
}

pub(super) fn summarize(
    control: &Connection,
    runtime: &Connection,
    secrets: &Connection,
    observation: &Connection,
) -> Result<SourceEvidence, LocalStorageError> {
    let (policy_summary_digest, policy_version_count, policy_heads) = policies(control)?;
    let mut credentials = BTreeSet::new();
    let mut external = BTreeSet::new();
    let publications = publications(control, secrets, &mut credentials, &mut external)?;
    current_credentials(control, secrets, &mut credentials)?;
    for credential in &credentials {
        require_secret(secrets, credential)?;
    }
    let pending_operation_ids =
        crate::control::current_dependencies::validate_recovery_members(control)
            .map_err(|_| LocalStorageError::InvalidData)?;
    let unpublished_grant_ids = grant_heads(secrets, &publications.grants, &pending_operation_ids)?;
    // The normal startup reader checks the durable member set and its producer guards.
    // An offline full audit also checks every journal row for an omitted member.
    reject_if(
        control,
        "SELECT EXISTS(SELECT 1 FROM operations o LEFT JOIN operation_recovery_members m USING(operation_id) WHERE (o.state NOT IN ('succeeded','rolled_back') OR o.finalization_pending=1) != (m.operation_id IS NOT NULL))",
    )?;
    reject_if(
        control,
        "SELECT EXISTS(SELECT 1 FROM operations GROUP BY workspace_id,principal,operation_kind,idempotency_key HAVING COUNT(*)>1)",
    )?;
    crate::migrations::key_budgets_v37::validate(control)?;
    let mut budgets = control.prepare(
        "SELECT workspace_id,budget_id,budget_epoch,balance_micros,reserved_micros,
                spent_micros,lifetime_spent_micros,renewal_index,json_extract(definition_json,'$.policy.currency')
         FROM compute_key_budgets ORDER BY workspace_id,budget_id",
    )?;
    let budget_balances = budgets
        .query_map([], |row| {
            Ok(BudgetBalanceEvidence {
                workspace_id: row.get(0)?,
                budget_id: row.get(1)?,
                currency: row.get(8)?,
                budget_epoch: row.get(2)?,
                balance_micros: row.get(3)?,
                reserved_micros: row.get(4)?,
                spent_micros: row.get(5)?,
                lifetime_spent_micros: row.get(6)?,
                renewal_index: row.get(7)?,
            })
        })?
        .collect::<Result<_, _>>()?;

    let mut accounting = inventory(
        control,
        "control",
        &[
            "compute_key_budgets",
            "compute_key_budget_bindings",
            "compute_key_spend_reservations",
            "compute_key_spend_charges",
            "compute_key_budget_effects",
        ],
    )?;
    accounting.extend(inventory(
        observation,
        "observation",
        &[
            "value_ledger_entries",
            "session_value_rollup_contributions",
            "daily_value_rollups",
            "valuation_requests_v2",
            "valuation_attempt_inputs_v2",
            "valuation_records_v2",
            "valuation_contributions_v2",
            "valuation_archives_v2",
            "observation_usage_archives_v2",
        ],
    )?);
    let mut idempotency = inventory(
        control,
        "control",
        &[
            "operations",
            "operation_steps",
            "operation_payloads",
            "control_effects",
            "publication_grant_proofs",
        ],
    )?;
    idempotency.extend(inventory(runtime, "runtime", &["runtime_effects"])?);
    idempotency.extend(inventory(
        secrets,
        "secrets",
        &[
            "secret_effects",
            "secret_generation_heads",
            "secret_absence_markers",
            "agent_access_grant_versions",
            "agent_access_grant_heads",
            "agent_access_grant_effects",
        ],
    )?);
    idempotency.extend(inventory(
        observation,
        "observation",
        &[
            "observation_checkpoints",
            "observation_current_commits_v6",
            "observation_current_batch_v6",
            "execution_fact_events",
            "observation_delete_jobs_v2",
        ],
    )?);
    let deletion_barriers = inventory(
        observation,
        "observation",
        &[
            "observation_tombstones",
            "observation_session_barriers_v2",
            "observation_request_tombstones_v2",
            "managed_text_scopes",
            "managed_text_delete_jobs",
        ],
    )?;
    let mut pending_work = inventory(
        control,
        "control",
        &[
            "operation_recovery_members",
            "operation_recovery_coverage",
            "writer_claim",
            "plan_version_holds",
            "agent_locator_pending",
        ],
    )?;
    pending_work.extend(inventory(
        runtime,
        "runtime",
        &[
            "runtime_state",
            "runtime_effects",
            "delegation_tasks",
            "delegation_runs",
        ],
    )?);
    pending_work.extend(inventory(
        observation,
        "observation",
        &[
            "valuation_pending_v2",
            "managed_text_delete_jobs",
            "managed_text_progress",
            "managed_text_progress_blocks",
            "observation_capacity_pending_v5",
            "observation_capacity_blobs_v5",
        ],
    )?);
    Ok(SourceEvidence {
        policy_summary_digest,
        policy_version_count,
        policy_heads,
        publication_count: publications.count,
        publication_heads: publications.heads,
        credential_ids: credentials.into_iter().collect(),
        external_credential_refs: external.into_iter().collect(),
        unpublished_grant_ids,
        pending_operation_ids,
        budget_balances,
        accounting,
        idempotency,
        deletion_barriers,
        pending_work,
    })
}

fn current_credentials(
    control: &Connection,
    secrets: &Connection,
    credentials: &mut BTreeSet<String>,
) -> Result<(), LocalStorageError> {
    let mut query = control.prepare("SELECT source_id,revision,source_json FROM compute_management_sources ORDER BY workspace_id,source_id")?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let source: ComputeManagementSourceV2 = decode(&row.get::<_, String>(2)?)?;
        source
            .validate()
            .map_err(|_| LocalStorageError::InvalidData)?;
        if source.source_id != row.get::<_, String>(0)?
            || source.revision != row.get::<_, u64>(1)?
        {
            return Err(LocalStorageError::InvalidData);
        }
        for key in &source.credentials {
            configured_credential(secrets, &key.credential, &key.fingerprint)?;
            credentials.insert(key.credential.credential_id().to_owned());
        }
    }
    let mut query = control.prepare(
        "SELECT pool_id,revision,pool_json FROM credential_pools WHERE active=1 ORDER BY pool_id",
    )?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let pool: CredentialPoolV1 = decode(&row.get::<_, String>(2)?)?;
        pool.validate()
            .map_err(|_| LocalStorageError::InvalidData)?;
        if pool.pool_id != row.get::<_, String>(0)? || pool.revision != row.get::<_, u64>(1)? {
            return Err(LocalStorageError::InvalidData);
        }
        for key in &pool.credentials {
            configured_credential(secrets, &key.credential, &key.fingerprint)?;
            credentials.insert(key.credential.credential_id().to_owned());
        }
    }
    let mut query = control.prepare("SELECT workspace_id,service_id,revision,service_json FROM decision_services ORDER BY workspace_id,service_id,revision")?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let service: DecisionServiceRecord = decode(&row.get::<_, String>(3)?)?;
        if service.id() != row.get::<_, String>(1)? || service.revision() != row.get::<_, u64>(2)? {
            return Err(LocalStorageError::InvalidData);
        }
        service_credentials(
            control,
            secrets,
            &row.get::<_, String>(0)?,
            &service,
            credentials,
        )?;
    }
    Ok(())
}

fn candidate_credentials(
    control: &Connection,
    secrets: &Connection,
    workspace: &str,
    candidate: &GatewayExecutableCandidateV2,
    credentials: &mut BTreeSet<String>,
    external: &mut BTreeSet<ExternalCredentialReference>,
) -> Result<(), LocalStorageError> {
    if candidate.connector_runtime == ConnectorRuntimeKind::BuiltinNative {
        let binding = candidate
            .source_binding_id
            .as_deref()
            .unwrap_or(&candidate.stable_target_key);
        let mut query = control.prepare(
            "SELECT source_json FROM compute_management_sources s WHERE workspace_id=?1
             AND EXISTS(SELECT 1 FROM json_each(s.source_json,'$.models') m
             WHERE json_extract(m.value,'$.binding_id')=?2)",
        )?;
        let mut rows = query.query(params![workspace, binding])?;
        if let Some(row) = rows.next()? {
            let source: ComputeManagementSourceV2 = decode(&row.get::<_, String>(0)?)?;
            source
                .validate()
                .map_err(|_| LocalStorageError::InvalidData)?;
            if rows.next()?.is_some() || !source.provenance.is_native() {
                return Err(LocalStorageError::InvalidData);
            }
            // The production resolver refreshes managed membership by binding before leasing.
            // Retained publication selectors can therefore precede a completed Key rotation.
            for key in source.enabled_credentials() {
                configured_credential(secrets, &key.credential, &key.fingerprint)?;
                credentials.insert(key.credential.credential_id().to_owned());
            }
            return Ok(());
        }
    }
    for profile in &candidate.protocol_profiles {
        let authentication = profile
            .connector
            .authentication
            .exact()
            .ok_or(LocalStorageError::InvalidData)?;
        if *authentication == GatewayAuthenticationSemanticsV1::None {
            continue;
        }
        for reference in &candidate.credential_refs {
            match candidate.connector_runtime {
                ConnectorRuntimeKind::BuiltinNative => {
                    credentials.insert(reference.clone());
                }
                ConnectorRuntimeKind::CpaBridge => {
                    external.insert(ExternalCredentialReference {
                        connector_runtime: ConnectorRuntimeKind::CpaBridge,
                        credential_ref: reference.clone(),
                        destination_ref: profile
                            .native_target
                            .as_ref()
                            .map(|target| target.credential_destination_ref.clone())
                            .unwrap_or_else(|| candidate.credential_destination_ref.clone()),
                    });
                }
            }
        }
    }
    Ok(())
}

fn classifier_credentials(
    control: &Connection,
    secrets: &Connection,
    workspace: &str,
    route: &RequestOwnedRouteV1,
    credentials: &mut BTreeSet<String>,
) -> Result<(), LocalStorageError> {
    let classifier = match route {
        RequestOwnedRouteV1::Branches { classifier, .. }
        | RequestOwnedRouteV1::Classified { classifier, .. } => classifier,
        RequestOwnedRouteV1::Ordered { .. } => return Ok(()),
    };
    let service = match &classifier.mode {
        ComplexityClassifierModeV1::LocalRules => return Ok(()),
        ComplexityClassifierModeV1::DecisionService { service } => {
            DecisionServiceRecord::V1((**service).clone())
        }
        ComplexityClassifierModeV1::DecisionServiceV2 { service } => {
            DecisionServiceRecord::V2((**service).clone())
        }
        ComplexityClassifierModeV1::DecisionServiceV3 { service } => {
            DecisionServiceRecord::V3((**service).clone())
        }
    };
    service_credentials(control, secrets, workspace, &service, credentials)
}

fn service_credentials(
    control: &Connection,
    secrets: &Connection,
    workspace: &str,
    service: &DecisionServiceRecord,
    credentials: &mut BTreeSet<String>,
) -> Result<(), LocalStorageError> {
    if !service.validate() {
        return Err(LocalStorageError::InvalidData);
    }
    if let Some(header) = service.auth_header() {
        header_credential(secrets, header)?;
        credentials.insert(header.value_secret_ref.clone());
    }
    if let Some(binding) = service
        .credential_binding()
        .map_err(|_| LocalStorageError::InvalidData)?
    {
        // The source can be disabled while its immutable service still retains its authority.
        let json: String = control.query_row(
            "SELECT source_json FROM compute_management_sources WHERE workspace_id=?1 AND source_id=?2 AND lineage_digest=?3",
            params![workspace, binding.source_id, binding.source_lineage_digest.as_str()],
            |row| row.get(0),
        )?;
        let source: ComputeManagementSourceV2 = decode(&json)?;
        source
            .validate()
            .map_err(|_| LocalStorageError::InvalidData)?;
        let owned = source.decision_targets.iter().any(|target| {
            target.destination_id == binding.destination_id
                && target.consumers.iter().any(|consumer| {
                    consumer.service_id == binding.service_id
                        && consumer.revision == binding.service_revision
                        && consumer.consumer_binding_id == binding.consumer_binding_id
                })
        });
        if !owned {
            return Err(LocalStorageError::InvalidData);
        }
    }
    Ok(())
}

fn header_credential(
    db: &Connection,
    header: &ClassifierAuthHeaderV1,
) -> Result<(), LocalStorageError> {
    require_secret(db, &header.value_secret_ref)?;
    let permitted: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM secret_entries e JOIN secret_generation_heads h USING(credential_id)
         WHERE e.credential_id=?1 AND e.generation=h.generation AND e.kind='provider-api-key'
         AND e.subject='hirouted' AND e.purpose='http-header'
         AND json_array_length(e.allowed_destinations_json)=0)",
        [&header.value_secret_ref], |row| row.get(0),
    )?;
    if !permitted {
        return Err(LocalStorageError::InvalidData);
    }
    Ok(())
}

fn grant_heads(
    secrets: &Connection,
    publications: &BTreeSet<GrantIdentity>,
    pending: &[String],
) -> Result<Vec<String>, LocalStorageError> {
    let mut unpublished = BTreeSet::new();
    let mut query = secrets.prepare(
        "SELECT v.grant_id,v.generation,v.material_sha256,v.scope_json,h.owner_operation_id
         FROM agent_access_grant_heads h LEFT JOIN agent_access_grant_versions v
         ON v.connection_id=h.connection_id AND v.generation=h.active_version_generation
         WHERE h.active_version_generation IS NOT NULL",
    )?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let scope: AgentAccessGrantScopeV1 = decode(&row.get::<_, String>(3)?)?;
        let identity = (
            row.get::<_, String>(0)?,
            row.get::<_, u64>(1)?,
            row.get::<_, String>(2)?,
            CanonicalDigest::of(scope.model_grant())
                .map_err(|_| LocalStorageError::InvalidData)?
                .as_str()
                .to_owned(),
        );
        if !publications.contains(&identity) {
            if !pending.contains(&row.get::<_, String>(4)?) {
                return Err(LocalStorageError::InvalidData);
            }
            unpublished.insert(identity.0);
        }
    }
    Ok(unpublished.into_iter().collect())
}

fn configured_credential(
    db: &Connection,
    reference: &CredentialRefV1,
    fingerprint: &CanonicalDigest,
) -> Result<(), LocalStorageError> {
    exact_credential(db, reference)?;
    let matches: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM secret_entries WHERE credential_id=?1 AND fingerprint=?2)",
        params![reference.credential_id(), fingerprint.as_str()],
        |row| row.get(0),
    )?;
    if !matches {
        return Err(LocalStorageError::InvalidData);
    }
    Ok(())
}

fn exact_credential(db: &Connection, reference: &CredentialRefV1) -> Result<(), LocalStorageError> {
    let row = db.query_row("SELECT owner_scope,subject,purpose,allowed_destinations_json,generation FROM secret_entries WHERE credential_id=?1", [reference.credential_id()], |row| Ok((
        row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?,
        row.get::<_, String>(3)?, row.get::<_, u64>(4)?,
    ))).optional()?.ok_or(LocalStorageError::InvalidData)?;
    let destinations: BTreeSet<String> = decode(&row.3)?;
    if row.0 != reference.owner_scope()
        || row.1 != reference.subject()
        || row.2 != reference.purpose()
        || destinations != *reference.allowed_destinations()
        || row.4 != reference.generation()
    {
        return Err(LocalStorageError::InvalidData);
    }
    require_secret(db, reference.credential_id())
}

fn require_secret(db: &Connection, id: &str) -> Result<(), LocalStorageError> {
    let exists: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM secret_entries WHERE credential_id=?1 AND aad_schema=?2
         AND generation>0 AND length(ciphertext)>=16 AND length(nonce)=12)",
        [id, crate::secrets::AAD_SCHEMA],
        |row| row.get(0),
    )?;
    if !exists {
        return Err(LocalStorageError::InvalidData);
    }
    Ok(())
}

fn inventory(
    db: &Connection,
    database: &str,
    tables: &[&str],
) -> Result<Vec<TableEvidence>, LocalStorageError> {
    tables
        .iter()
        .map(|table| {
            // Every identifier comes from a literal owner-maintained list above.
            let row_count = db.query_row(
                &format!("SELECT COUNT(*) FROM \"{table}\" NOT INDEXED"),
                [],
                |row| row.get(0),
            )?;
            Ok(TableEvidence {
                database: database.to_owned(),
                table: (*table).to_owned(),
                row_count,
            })
        })
        .collect()
}

fn reject_if(db: &Connection, sql: &str) -> Result<(), LocalStorageError> {
    if db.query_row(sql, [], |row| row.get::<_, bool>(0))? {
        return Err(LocalStorageError::InvalidData);
    }
    Ok(())
}

fn decode<T: serde::de::DeserializeOwned>(json: &str) -> Result<T, LocalStorageError> {
    serde_json::from_str(json).map_err(|_| LocalStorageError::InvalidData)
}

#[cfg(test)]
#[path = "evidence_tests.rs"]
mod tests;
