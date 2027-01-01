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
                let prefetched =
                    prefetch_entries(&tx, &schema, &workspace, &epoch, &ids).await?;
                for id in ids {
                    budgets.push(
                        read_entry(
                            &tx,
                            &schema,
                            &workspace,
                            &epoch,
                            &id,
                            target,
                            prefix,
                            recovered,
                            &prefetched,
                        )
                        .await?,
                    );
                }
            }
            tx.commit().await.map_err(database)?;
            Ok(KeyBudgetReadSnapshot { bindings, budgets, next_cursor })
        })
    }
}

type BudgetPeriods = BTreeMap<String, Vec<(String, String, String, i64, String)>>;

struct PrefetchedBudgets {
    definitions: BTreeMap<String, (String, String, String)>,
    owners: BTreeMap<String, (String, bool)>,
    periods: BudgetPeriods,
    grants: BTreeMap<String, tokio_postgres::Row>,
    key_counts: BTreeMap<String, u64>,
}

async fn prefetch_entries(
    tx: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    workspace: &WorkspaceId,
    epoch: &str,
    ids: &[String],
) -> PortResult<PrefetchedBudgets> {
    let id_refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    let def_stmt = tx
        .prepare_cached(&format!(
            "SELECT budget_id,definition_json,definition_digest,owner_operation_id \
             FROM \"{schema}\".key_budget_definitions \
             WHERE workspace_id=$1 AND budget_id=ANY($2::text[])"
        ))
        .await
        .map_err(database)?;
    let def_rows = tx
        .query(&def_stmt, &[&workspace.as_str(), &id_refs])
        .await
        .map_err(database)?;
    let mut definitions = BTreeMap::new();
    let mut owner_ids = BTreeSet::new();
    let mut parsed_defs = BTreeMap::new();
    for row in def_rows {
        let budget_id: String = field(&row, 0)?;
        let definition_json: String = field(&row, 1)?;
        let definition_digest: String = field(&row, 2)?;
        let owner: String = field(&row, 3)?;
        owner_ids.insert(owner.clone());
        if let Ok(def) = decode::<hiroute_domain::KeyBudgetDefinitionV1>(&definition_json) {
            parsed_defs.insert(budget_id.clone(), def);
        }
        definitions.insert(budget_id, (definition_json, definition_digest, owner));
    }

    let owner_refs: Vec<&str> = owner_ids.iter().map(String::as_str).collect();
    let mut owners = BTreeMap::new();
    if !owner_refs.is_empty() {
        let owner_stmt = tx
            .prepare_cached(&format!(
                "SELECT operation_id,state,finalization_pending \
                 FROM \"{schema}\".operations \
                 WHERE workspace_id=$1 AND operation_id=ANY($2::text[])"
            ))
            .await
            .map_err(database)?;
        for row in tx
            .query(&owner_stmt, &[&workspace.as_str(), &owner_refs])
            .await
            .map_err(database)?
        {
            owners.insert(
                field::<String>(&row, 0)?,
                (field::<String>(&row, 1)?, field::<bool>(&row, 2)?),
            );
        }
    }

    let period_stmt = tx
        .prepare_cached(&format!(
            "SELECT budget_id,definition_digest,budget_epoch::text,period_id,expires_at_ms,control_epoch \
             FROM \"{schema}\".gateway_budget_periods \
             WHERE workspace_id=$1 AND budget_id=ANY($2::text[]) \
             ORDER BY budget_id,budget_epoch DESC,period_id"
        ))
        .await
        .map_err(database)?;
    let mut periods: BudgetPeriods = BTreeMap::new();
    let mut addresses = BTreeSet::new();
    for row in tx
        .query(&period_stmt, &[&workspace.as_str(), &id_refs])
        .await
        .map_err(database)?
    {
        let budget_id: String = field(&row, 0)?;
        let digest: String = field(&row, 1)?;
        let budget_epoch_str: String = field(&row, 2)?;
        let period_id: String = field(&row, 3)?;
        let expires_at_ms: i64 = field(&row, 4)?;
        let control_epoch: String = field(&row, 5)?;
        if control_epoch == epoch
            && let Some(def) = parsed_defs.get(&budget_id)
            && let Ok(budget_epoch) = budget_epoch_str.parse::<u64>()
            && let Ok(expires_at_unix_ms) = unsigned(expires_at_ms)
        {
            let budget = KeySpendingBudgetV1 {
                definition: def.clone(),
                budget_epoch,
                period_id: period_id.clone(),
                expires_at_unix_ms,
            };
            addresses.insert(budget.ledger_address(workspace.as_str(), epoch));
        }
        periods.entry(budget_id).or_default().push((
            digest,
            budget_epoch_str,
            period_id,
            expires_at_ms,
            control_epoch,
        ));
    }

    let mut grants = BTreeMap::new();
    if !addresses.is_empty() {
        let companion = companion_schema(schema);
        let addr_refs: Vec<&str> = addresses.iter().map(String::as_str).collect();
        let grant_stmt = tx
            .prepare_cached(&format!(
                "SELECT grant_json,grant_digest,claimed,workspace_id,redis_target,redis_prefix,ledger_address,grant_id \
                 FROM \"{companion}\".quota_provision_grants \
                 WHERE ledger_address=ANY($1::text[])"
            ))
            .await
            .map_err(database)?;
        for row in tx
            .query(&grant_stmt, &[&addr_refs])
            .await
            .map_err(database)?
        {
            let address: String = field(&row, 6)?;
            grants.insert(address, row);
        }
    }

    let count_stmt = tx
        .prepare_cached(&format!(
            "SELECT budget_id,count(*)::bigint \
             FROM \"{schema}\".key_budget_bindings \
             WHERE workspace_id=$1 AND budget_id=ANY($2::text[]) \
             GROUP BY budget_id"
        ))
        .await
        .map_err(database)?;
    let mut key_counts = BTreeMap::new();
    for row in tx
        .query(&count_stmt, &[&workspace.as_str(), &id_refs])
        .await
        .map_err(database)?
    {
        key_counts.insert(field::<String>(&row, 0)?, unsigned(field(&row, 1)?)?);
    }

    Ok(PrefetchedBudgets {
        definitions,
        owners,
        periods,
        grants,
        key_counts,
    })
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
    prefetched: &PrefetchedBudgets,
) -> PortResult<KeyBudgetReadEntry> {
    let (definition_json, definition_digest, owner) = prefetched
        .definitions
        .get(id)
        .ok_or_else(|| unavailable("compute.pg.budget_missing"))?;
    let (owner_state, finalization_pending) = prefetched
        .owners
        .get(owner)
        .ok_or_else(|| corrupt("compute.pg.budget_owner_missing"))?;
    if owner_state != "succeeded" || *finalization_pending {
        return Err(unavailable("compute.pg.budget_owner_pending"));
    }
    let Some(periods) = prefetched.periods.get(id).filter(|p| !p.is_empty()) else {
        return Err(unavailable("compute.pg.budget_period_missing"));
    };
    let definition: hiroute_domain::KeyBudgetDefinitionV1 = decode(definition_json)?;
    let mut seen_epochs = BTreeSet::new();
    let mut seen_locators = BTreeSet::new();
    let mut verified = Vec::with_capacity(periods.len());
    for (index, (period_digest, budget_epoch_str, period_id, expires_at_ms, control_epoch)) in
        periods.iter().enumerate()
    {
        if control_epoch != epoch {
            return Err(unavailable("compute.pg.budget_prior_epoch_unknown"));
        }
        let budget = KeySpendingBudgetV1 {
            definition: definition.clone(),
            budget_epoch: budget_epoch_str
                .parse()
                .map_err(|_| corrupt("compute.pg.budget_epoch"))?,
            period_id: period_id.clone(),
            expires_at_unix_ms: unsigned(*expires_at_ms)?,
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
                period_digest,
                (index == 0).then_some((
                    definition_json.as_str(),
                    definition_digest.as_str(),
                    owner.as_str(),
                )),
                prefetched,
            )
            .await?,
        );
    }
    let current = verified.remove(0);
    if recovered {
        let mut creation_owner = owner.clone();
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
    let key_count = prefetched.key_counts.get(id).copied().unwrap_or(0);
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
    prefetched: &PrefetchedBudgets,
) -> PortResult<KeyBudgetReadPeriod> {
    let address = budget.ledger_address(workspace.as_str(), epoch);
    let row = prefetched
        .grants
        .get(&address)
        .ok_or_else(|| unavailable("compute.pg.budget_unprovisioned"))?;
    let grant: QuotaProvisionGrant = decode(&field::<String>(row, 0)?)?;
    if grant.grant_id != field::<String>(row, 7)? {
        return Err(corrupt("compute.pg.budget_grant_identity"));
    }
    let grant_digest: String = field(row, 1)?;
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
        field(row, 2)?,
        &field::<String>(row, 3)?,
        &field::<String>(row, 4)?,
        &field::<String>(row, 5)?,
        &field::<String>(row, 6)?,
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
