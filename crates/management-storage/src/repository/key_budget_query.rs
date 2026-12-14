//! Read-only configuration and provisioning authority for live allowance reads.
//! No balance is inferred from a policy, grant opening amount or absent ledger.
use super::{PgControlRepository, compute, sql::*};
use crate::quota_provision::{QuotaProvisionGrant, companion_schema};
use hiroute_control_protocol::snapshots::KeySpendingBudgetV1;
use hiroute_domain::{CanonicalDigest, PortResult, WorkspaceId};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, serde::Serialize)]
pub struct KeyBudgetReadEntry {
    pub budget: KeySpendingBudgetV1,
    pub key_count: u64,
    pub control_epoch: String,
    pub grant_digest: String,
    pub opening_micros: u64,
    pub lifetime_spent_before_period_micros: u64,
    pub historical_periods: Vec<KeyBudgetReadPeriod>,
}

#[derive(Clone, serde::Serialize)]
pub struct KeyBudgetReadPeriod {
    pub budget: KeySpendingBudgetV1,
    pub control_epoch: String,
    pub grant_digest: String,
    pub opening_micros: u64,
}

#[derive(Clone, serde::Serialize)]
pub struct KeyBudgetReadSnapshot {
    pub bindings: BTreeMap<String, String>,
    pub budgets: Vec<KeyBudgetReadEntry>,
    pub next_cursor: Option<String>,
}

fn valid_text(value: &str) -> bool {
    !value.is_empty() && value.len() <= 256 && !value.chars().any(char::is_control)
}

impl PgControlRepository {
    /// Snapshot only. The caller must read every exact Redis ledger and verify
    /// this metadata again before publishing a response across stores.
    pub fn read_key_budget_metadata(
        &self,
        source_id: Option<&str>,
        cursor: Option<&str>,
        redis_target: &str,
        redis_prefix: &str,
    ) -> PortResult<KeyBudgetReadSnapshot> {
        self.read_key_budget_metadata_in(source_id, cursor, Some((redis_target, redis_prefix)))
    }

    pub fn read_key_budget_metadata_without_redis(
        &self,
        source_id: Option<&str>,
        cursor: Option<&str>,
    ) -> PortResult<KeyBudgetReadSnapshot> {
        self.read_key_budget_metadata_in(source_id, cursor, None)
    }

    fn read_key_budget_metadata_in(
        &self,
        source_id: Option<&str>,
        cursor: Option<&str>,
        redis: Option<(&str, &str)>,
    ) -> PortResult<KeyBudgetReadSnapshot> {
        if source_id.is_some_and(|v| !valid_text(v))
            || cursor.is_some_and(|v| !valid_text(v))
            || (source_id.is_some() && cursor.is_some())
            || redis.is_some_and(|(target, prefix)| !valid_text(target) || !valid_text(prefix))
        {
            return Err(invalid("compute.pg.budget_query"));
        }
        let schema = self.schema().to_owned();
        let workspace = self.workspace().clone();
        let source = source_id.map(str::to_owned);
        let cursor = cursor.map(str::to_owned);
        let redis = redis.map(|(target, prefix)| (target.to_owned(), prefix.to_owned()));
        self.run(move |pool| async move {
            let mut db = pool.get().await.map_err(|_| unavailable("compute.pg.acquire"))?;
            let tx = db.build_transaction()
                .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
                .read_only(true).start().await.map_err(database)?;
            let recovering: bool = field(&tx.query_one(
                &format!("SELECT EXISTS(SELECT 1 FROM \"{schema}\".writer_claim WHERE workspace_id=$1) OR EXISTS(SELECT 1 FROM \"{schema}\".operations WHERE workspace_id=$1 AND finalization_pending)"),
                &[&workspace.as_str()],
            ).await.map_err(database)?, 0)?;
            if recovering { return Err(unavailable("compute.pg.budget_recovery")); }
            let bindings = if let Some(source) = &source {
                let current = compute::load(&tx, &schema, workspace.as_str(), source).await?;
                if let Some((current, owner)) = current {
                    require_owner(&tx, &schema, workspace.as_str(), &owner).await?;
                    let witness = tx.query_opt(&format!("SELECT after_json FROM \"{schema}\".compute_management_effects WHERE workspace_id=$1 AND source_id=$2 AND operation_id=$3"), &[&workspace.as_str(), &source, &owner]).await.map_err(database)?
                        .ok_or_else(|| corrupt("compute.pg.budget_source_witness_missing"))?;
                    let expected: compute::SourceState = decode(&field::<String>(&witness, 0)?)?;
                    if expected != current { return Err(corrupt("compute.pg.budget_source_witness")); }
                    current.bindings
                } else { return Err(error(hiroute_domain::PortErrorCode::NotFound, "compute.pg.budget_source_missing")); }
            } else { BTreeMap::new() };
            let ids = if source.is_some() {
                bindings.values().cloned().collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>()
            } else {
                tx.query(&format!("SELECT budget_id FROM \"{schema}\".key_budget_definitions WHERE workspace_id=$1 AND budget_id>$2 ORDER BY budget_id LIMIT 100"), &[&workspace.as_str(), &cursor.as_deref().unwrap_or("")])
                    .await.map_err(database)?.iter().map(|r| field(r, 0)).collect::<PortResult<Vec<String>>>()?
            };
            if ids.len() > 256 { return Err(invalid("compute.pg.budget_read_limit")); }
            let next_cursor = (source.is_none() && ids.len() == 100).then(|| ids.last().cloned()).flatten();
            let mut budgets = Vec::with_capacity(ids.len());
            if !ids.is_empty() {
                let (target, prefix) = redis.as_ref().ok_or_else(|| unavailable("compute.pg.budget_reader_missing"))?;
                let row = tx.query_opt(&format!("SELECT w.control_epoch,e.recovery_ready,e.previous_control_epoch FROM \"{schema}\".gateway_sync_workspaces w JOIN \"{schema}\".gateway_control_epochs e USING(workspace_id,control_epoch) WHERE workspace_id=$1"), &[&workspace.as_str()]).await.map_err(database)?
                    .ok_or_else(|| unavailable("compute.pg.budget_epoch_missing"))?;
                let epoch: String = field(&row, 0)?;
                if !field::<bool>(&row, 1)? { return Err(unavailable("compute.pg.budget_recovery")); }
                let recovered = field::<Option<String>>(&row, 2)?.is_some();
                for id in ids {
                    budgets.push(read_entry(&tx, &schema, &workspace, &epoch, &id, target, prefix, recovered).await?);
                }
            }
            tx.commit().await.map_err(database)?;
            Ok(KeyBudgetReadSnapshot { bindings, budgets, next_cursor })
        })
    }
}

async fn require_owner(
    tx: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    workspace: &str,
    owner: &str,
) -> PortResult<()> {
    let row = tx.query_opt(&format!("SELECT state,finalization_pending FROM \"{schema}\".operations WHERE workspace_id=$1 AND operation_id=$2"), &[&workspace, &owner]).await.map_err(database)?
        .ok_or_else(|| corrupt("compute.pg.budget_owner_missing"))?;
    if field::<String>(&row, 0)? != "succeeded" || field::<bool>(&row, 1)? {
        return Err(unavailable("compute.pg.budget_owner_pending"));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn read_entry(
    tx: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    workspace: &WorkspaceId,
    epoch: &str,
    id: &str,
    target: &str,
    prefix: &str,
    recovered: bool,
) -> PortResult<KeyBudgetReadEntry> {
    let row = tx.query_one(&format!("SELECT definition_json,definition_digest,owner_operation_id FROM \"{schema}\".key_budget_definitions WHERE workspace_id=$1 AND budget_id=$2"), &[&workspace.as_str(), &id]).await.map_err(database)?;
    let definition_json: String = field(&row, 0)?;
    let definition_digest: String = field(&row, 1)?;
    let owner: String = field(&row, 2)?;
    require_owner(tx, schema, workspace.as_str(), &owner).await?;
    let periods = tx.query(&format!("SELECT definition_digest,budget_epoch::text,period_id,expires_at_ms,control_epoch FROM \"{schema}\".gateway_budget_periods WHERE workspace_id=$1 AND budget_id=$2 ORDER BY budget_epoch DESC,period_id"), &[&workspace.as_str(), &id]).await.map_err(database)?;
    if periods.is_empty() {
        return Err(unavailable("compute.pg.budget_period_missing"));
    }
    let definition: hiroute_domain::KeyBudgetDefinitionV1 = decode(&definition_json)?;
    let mut seen_epochs = BTreeSet::new();
    let mut seen_locators = BTreeSet::new();
    let mut verified = Vec::with_capacity(periods.len());
    for (index, period) in periods.iter().enumerate() {
        if field::<String>(period, 4)? != epoch {
            return Err(unavailable("compute.pg.budget_prior_epoch_unknown"));
        }
        let budget = KeySpendingBudgetV1 {
            definition: definition.clone(),
            budget_epoch: field::<String>(period, 1)?
                .parse()
                .map_err(|_| corrupt("compute.pg.budget_epoch"))?,
            period_id: field(period, 2)?,
            expires_at_unix_ms: unsigned(field(period, 3)?)?,
        };
        if !seen_epochs.insert(budget.budget_epoch)
            || !seen_locators.insert(budget.period_id.clone())
        {
            return Err(corrupt("compute.pg.budget_period_duplicate"));
        }
        verified.push(
            read_period(
                tx,
                schema,
                workspace,
                epoch,
                target,
                prefix,
                budget,
                &field::<String>(period, 0)?,
                (index == 0).then_some((
                    definition_json.as_str(),
                    definition_digest.as_str(),
                    owner.as_str(),
                )),
            )
            .await?,
        );
    }
    let current = verified.remove(0);
    if recovered {
        let mut creation_owner = owner;
        let mut owners = BTreeSet::new();
        let mut expected_definition = None;
        loop {
            if !owners.insert(creation_owner.clone()) {
                return Err(corrupt("compute.pg.budget_owner_cycle"));
            }
            let (definition, before) =
                admitted_definition(tx, schema, workspace, &creation_owner, id).await?;
            if expected_definition
                .as_ref()
                .is_some_and(|expected| expected != &definition)
            {
                return Err(corrupt("compute.pg.budget_historical_before"));
            }
            if let Some((definition, before)) = before {
                creation_owner = before;
                expected_definition = Some(definition);
            } else {
                break;
            }
        }
        let created_here: bool = field(&tx.query_one(&format!("SELECT EXISTS(SELECT 1 FROM \"{schema}\".control_effects c JOIN LATERAL(SELECT configuration_revision FROM \"{schema}\".gateway_bundle_versions WHERE workspace_id=$1 AND control_epoch=$3 ORDER BY bundle_revision LIMIT 1) first ON true WHERE c.workspace_id=$1 AND c.operation_id=$2 AND c.after_revision>first.configuration_revision)"), &[&workspace.as_str(), &creation_owner, &epoch]).await.map_err(database)?, 0)?;
        if !created_here {
            return Err(unavailable("compute.pg.budget_prior_epoch_unknown"));
        }
    }
    let key_count = unsigned(field(&tx.query_one(&format!("SELECT count(*)::bigint FROM \"{schema}\".key_budget_bindings WHERE workspace_id=$1 AND budget_id=$2"), &[&workspace.as_str(), &id]).await.map_err(database)?, 0)?)?;
    Ok(KeyBudgetReadEntry {
        budget: current.budget,
        key_count,
        control_epoch: current.control_epoch,
        grant_digest: current.grant_digest,
        opening_micros: current.opening_micros,
        lifetime_spent_before_period_micros: 0,
        historical_periods: verified,
    })
}

#[allow(clippy::too_many_arguments)]
async fn read_period(
    tx: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    workspace: &WorkspaceId,
    epoch: &str,
    target: &str,
    prefix: &str,
    mut budget: KeySpendingBudgetV1,
    period_digest: &str,
    current: Option<(&str, &str, &str)>,
) -> PortResult<KeyBudgetReadPeriod> {
    let address = budget.ledger_address(workspace.as_str(), epoch);
    let companion = companion_schema(schema);
    let row = tx.query_opt(&format!("SELECT grant_json,grant_digest,claimed,workspace_id,redis_target,redis_prefix,ledger_address,grant_id FROM \"{companion}\".quota_provision_grants WHERE ledger_address=$1"), &[&address]).await.map_err(database)?
        .ok_or_else(|| unavailable("compute.pg.budget_unprovisioned"))?;
    let grant: QuotaProvisionGrant = decode(&field::<String>(&row, 0)?)?;
    if grant.grant_id != field::<String>(&row, 7)? {
        return Err(corrupt("compute.pg.budget_grant_identity"));
    }
    let grant_digest: String = field(&row, 1)?;
    let (definition_json, definition_digest, owner) = if let Some((json, digest, owner)) = current {
        (json.to_owned(), digest.to_owned(), owner.to_owned())
    } else {
        let owner = &grant.definition_owner_operation_id;
        budget.definition =
            admitted_definition(tx, schema, workspace, owner, &budget.definition.budget_id)
                .await?
                .0;
        (
            encode(&budget.definition)?,
            period_digest.to_owned(),
            owner.clone(),
        )
    };
    verify_authority(
        &grant,
        &grant_digest,
        field(&row, 2)?,
        &field::<String>(&row, 3)?,
        &field::<String>(&row, 4)?,
        &field::<String>(&row, 5)?,
        &field::<String>(&row, 6)?,
        workspace,
        epoch,
        target,
        prefix,
        &budget,
        &definition_json,
        &definition_digest,
        period_digest,
        &owner,
    )?;
    if grant.import.is_some() {
        return Err(unavailable("compute.pg.budget_import_baseline_missing"));
    }
    Ok(KeyBudgetReadPeriod {
        budget,
        control_epoch: epoch.into(),
        grant_digest,
        opening_micros: grant.opening_micros,
    })
}

async fn admitted_definition(
    tx: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    workspace: &WorkspaceId,
    owner: &str,
    id: &str,
) -> PortResult<(
    hiroute_domain::KeyBudgetDefinitionV1,
    Option<(hiroute_domain::KeyBudgetDefinitionV1, String)>,
)> {
    require_owner(tx, schema, workspace.as_str(), owner).await?;
    let row = tx.query_opt(&format!("SELECT budget_witness_json FROM \"{schema}\".compute_management_effects WHERE workspace_id=$1 AND operation_id=$2"), &[&workspace.as_str(), &owner]).await.map_err(database)?
        .ok_or_else(|| unavailable("compute.pg.budget_historical_witness_missing"))?;
    let stage: serde_json::Value = decode(&field::<String>(&row, 0)?)?;
    let mutation: hiroute_domain::KeyBudgetMutationV1 = serde_json::from_value(
        stage
            .get("mutation")
            .cloned()
            .ok_or_else(|| corrupt("compute.pg.budget_historical_witness"))?,
    )
    .map_err(|_| corrupt("compute.pg.budget_historical_witness"))?;
    let operation = super::records::load(tx, schema, workspace.as_str(), owner)
        .await?
        .ok_or_else(|| corrupt("compute.pg.budget_historical_operation"))?;
    let admitted: hiroute_domain::ComputeManagementMutation = serde_json::from_value(
        operation
            .plan
            .control()
            .get("compute_management_mutation")
            .cloned()
            .ok_or_else(|| corrupt("compute.pg.budget_historical_operation"))?,
    )
    .map_err(|_| corrupt("compute.pg.budget_historical_operation"))?;
    if admitted.key_budgets() != Some(&mutation) {
        return Err(corrupt("compute.pg.budget_historical_witness"));
    }
    let definitions = mutation
        .definitions_after
        .iter()
        .filter(|d| d.budget_id == id)
        .collect::<Vec<_>>();
    if definitions.len() != 1 {
        return Err(corrupt("compute.pg.budget_historical_definition"));
    }
    let before = mutation
        .definitions_before
        .iter()
        .filter(|d| d.budget_id == id)
        .collect::<Vec<_>>();
    if before.len() > 1 {
        return Err(corrupt("compute.pg.budget_historical_definition"));
    }
    let previous = if let Some(definition) = before.first() {
        let stored: Vec<(hiroute_domain::KeyBudgetDefinitionV1, String)> = serde_json::from_value(
            stage
                .get("before")
                .cloned()
                .ok_or_else(|| corrupt("compute.pg.budget_historical_before"))?,
        )
        .map_err(|_| corrupt("compute.pg.budget_historical_before"))?;
        let owners = stored
            .iter()
            .filter(|(d, _)| d == *definition)
            .collect::<Vec<_>>();
        if owners.len() != 1 {
            return Err(corrupt("compute.pg.budget_historical_before"));
        }
        Some(((**definition).clone(), owners[0].1.clone()))
    } else {
        None
    };
    Ok((definitions[0].clone(), previous))
}

#[allow(clippy::too_many_arguments)]
fn verify_authority(
    grant: &QuotaProvisionGrant,
    stored_digest: &str,
    claimed: bool,
    stored_workspace: &str,
    stored_target: &str,
    stored_prefix: &str,
    stored_address: &str,
    workspace: &WorkspaceId,
    epoch: &str,
    target: &str,
    prefix: &str,
    budget: &KeySpendingBudgetV1,
    definition_json: &str,
    definition_digest: &str,
    period_digest: &str,
    owner: &str,
) -> PortResult<()> {
    grant
        .validate()
        .map_err(|_| corrupt("compute.pg.budget_grant"))?;
    let execution = grant
        .execution_budget(definition_json, definition_digest, owner)
        .map_err(|_| unavailable("compute.pg.budget_reprovision_required"))?;
    if !claimed
        || grant.workspace_id != *workspace
        || stored_workspace != workspace.as_str()
        || grant.control_epoch != epoch
        || grant.redis_target != target
        || stored_target != target
        || grant.redis_prefix != prefix
        || stored_prefix != prefix
        || stored_address != budget.ledger_address(workspace.as_str(), epoch)
        || CanonicalDigest::of(grant)
            .map_err(|_| corrupt("compute.pg.budget_grant_digest"))?
            .as_str()
            != stored_digest
        || period_digest != definition_digest
        || execution.definition != budget.definition
        || execution.budget_epoch != budget.budget_epoch
        || execution.period_id != budget.period_id
        || execution.expires_at_unix_ms != budget.expires_at_unix_ms
    {
        return Err(unavailable("compute.pg.budget_authority_mismatch"));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
