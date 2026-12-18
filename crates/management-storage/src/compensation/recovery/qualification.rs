//! Closed-target owner proof: reuse real T34 readers without ACKs or admission.
use super::*;
use crate::PgError;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

mod inventory;
mod projection;
#[cfg(test)]
mod tests;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Inventory {
    count: u64,
    sha256: String,
}
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Generation {
    session_id: String,
    generation: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Witnesses {
    count: u64,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Compensation {
    status: String,
    head: i64,
    jobs: Inventory,
    replicas: Inventory,
    generation_floors: Vec<Generation>,
    shared_barriers_ready: bool,
    local_witnesses: Witnesses,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Inputs {
    workspace_id: String,
    checkpoint_control_epoch: String,
    control_epoch: String,
    deletion_head: u64,
    deletion_floor: u64,
    deletion_barriers: Inventory,
    budget_periods: Inventory,
    compensation: Compensation,
    shared_state_ready: bool,
}

fn text<'a>(value: &'a Value, key: &str) -> Result<&'a str, PgError> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .ok_or(PgError::Configuration)
}
fn consumer(error: Error) -> PgError {
    match error {
        Error::Storage(error) => error,
        _ => PgError::Schema,
    }
}
fn parse(plan: &Value) -> Result<Inputs, PgError> {
    let inputs: Inputs =
        serde_json::from_value(plan["epoch_inputs"].clone()).map_err(|_| PgError::Configuration)?;
    if inputs.workspace_id != text(plan, "workspace")?
        || inputs.control_epoch != text(plan, "next_epoch")?
        || inputs.checkpoint_control_epoch != text(plan, "checkpoint_epoch")?
        || inputs.control_epoch == inputs.checkpoint_control_epoch
        || inputs.deletion_floor > inputs.deletion_head
        || inputs.compensation.status != "staged"
        || inputs.shared_state_ready
        || inputs.compensation.shared_barriers_ready
        || inputs.compensation.head < 0
        || inputs.compensation.head as u64 > inputs.deletion_head
        || inputs.compensation.local_witnesses.count != inputs.compensation.jobs.count
        || !super::super::hex_digest(text(plan, "checkpoint_inventory_sha256")?)
    {
        return Err(PgError::Configuration);
    }
    for inventory in [
        &inputs.deletion_barriers,
        &inputs.budget_periods,
        &inputs.compensation.jobs,
        &inputs.compensation.replicas,
    ] {
        if !super::super::hex_digest(&inventory.sha256) {
            return Err(PgError::Configuration);
        }
    }
    generations(&inputs.compensation.generation_floors)?;
    Ok(inputs)
}
fn generations(rows: &[Generation]) -> Result<BTreeMap<String, u64>, PgError> {
    let mut values = BTreeMap::new();
    for row in rows {
        hiroute_domain::SessionId::parse(&row.session_id).map_err(|_| PgError::Configuration)?;
        let generation = row
            .generation
            .parse::<u64>()
            .map_err(|_| PgError::Configuration)?;
        if generation == 0
            || generation.to_string() != row.generation
            || values.insert(row.session_id.clone(), generation).is_some()
        {
            return Err(PgError::Configuration);
        }
    }
    Ok(values)
}

/// The common operator owns physical identity, private plan/journal pins, T16,
/// the actual runtime role, read-only snapshot and explicit rollback on this same
/// connection. This consumer has no connection, mutation or readiness authority.
pub(crate) async fn qualify_restored_obligations(
    tx: &deadpool_postgres::Transaction<'_>,
    plan: &Value,
) -> Result<Value, PgError> {
    let inputs = parse(plan)?;
    let pg: &tokio_postgres::Transaction<'_> = tx;
    let scope = Scope {
        workspace: &inputs.workspace_id,
        control_epoch: &inputs.control_epoch,
    };
    let read_only: bool = pg
        .query_one("SELECT current_setting('transaction_read_only')='on'", &[])
        .await
        .map_err(PgError::database)?
        .get(0);
    if !read_only {
        return Err(PgError::Permission);
    }
    if !production::installed(pg, text(plan, "schema")?)
        .await
        .map_err(consumer)?
    {
        return Err(PgError::Schema);
    }
    if !matches!(
        production::current_epoch(pg, scope).await,
        Err(Error::RecoveryPending)
    ) {
        return Err(PgError::Schema);
    }
    if !super::super::recovery_witness::guarded(pg, scope)
        .await
        .map_err(consumer)?
    {
        return Err(PgError::Schema);
    }
    let inventories = inventory::verify(pg, &inputs).await?;
    let projection = projection::verify(pg, &inputs).await?;
    let row=pg.query_one("SELECT f.recovery_id,f.checkpoint_control_epoch,f.checkpoint_inventory_sha256,f.component_head,w.deletion_head::text,w.deletion_floor::text FROM deletion_recovery_frontier f JOIN gateway_sync_workspaces w ON w.workspace_id=f.workspace AND w.control_epoch=f.control_epoch WHERE f.workspace=$1 AND f.control_epoch=$2",&[&scope.workspace,&scope.control_epoch]).await.map_err(PgError::database)?;
    if row.get::<_, String>(0) != text(plan, "recovery_id")?
        || row.get::<_, String>(1) != inputs.checkpoint_control_epoch
        || row.get::<_, String>(2) != text(plan, "checkpoint_inventory_sha256")?
        || row.get::<_, i64>(3) != inputs.compensation.head
        || row
            .get::<_, String>(4)
            .parse::<u64>()
            .map_err(|_| PgError::Schema)?
            != inputs.deletion_head
        || row
            .get::<_, String>(5)
            .parse::<u64>()
            .map_err(|_| PgError::Schema)?
            != inputs.deletion_floor
    {
        return Err(PgError::Schema);
    }
    let head=pg.query_opt("SELECT sequence FROM deletion_compensation_head WHERE workspace=$1 AND control_epoch=$2",&[&scope.workspace,&scope.control_epoch]).await.map_err(PgError::database)?;
    if head.map_or(0, |row| row.get::<_, i64>(0)) != inputs.compensation.head {
        return Err(PgError::Schema);
    }
    let rows=pg.query("SELECT session_id,generation::text FROM deletion_recovery_generation_floor WHERE workspace=$1 AND control_epoch=$2 ORDER BY session_id",&[&scope.workspace,&scope.control_epoch]).await.map_err(PgError::database)?;
    let actual_floors = rows
        .into_iter()
        .map(|row| Generation {
            session_id: row.get(0),
            generation: row.get(1),
        })
        .collect::<Vec<_>>();
    let expected_floors = generations(&inputs.compensation.generation_floors)?;
    if generations(&actual_floors)? != expected_floors {
        return Err(PgError::Schema);
    }
    for (session, generation) in &expected_floors {
        let actual = floor(pg, scope, session).await.map_err(consumer)?;
        if actual.component_head != inputs.compensation.head
            || u64::try_from(actual.session_generation).map_err(|_| PgError::Schema)? != *generation
        {
            return Err(PgError::Schema);
        }
    }
    // No synthetic job/session is introduced when the real recovered population
    // is empty. The actual frontier and all proof ACLs above remain required.
    let witnesses:i64=pg.query_one("SELECT count(*) FROM deletion_recovery_job_witness WHERE workspace=$1 AND control_epoch=$2",&[&scope.workspace,&scope.control_epoch]).await.map_err(PgError::database)?.get(0);
    if u64::try_from(witnesses).map_err(|_| PgError::Schema)?
        != inputs.compensation.local_witnesses.count
    {
        return Err(PgError::Schema);
    }
    let replicas = inventory::replicas(pg, scope).await?;
    let mut cursor = 0;
    let mut jobs = Vec::new();
    let mut replica_total = 0_u64;
    loop {
        let page = super::super::pending_shared(pg, scope, cursor, 128)
            .await
            .map_err(consumer)?;
        if page.is_empty() {
            break;
        }
        for job in page {
            if job.sequence <= cursor
                || job.sequence > inputs.compensation.head
                || job.session_generation <= 0
                || expected_floors
                    .get(&job.session_id)
                    .is_none_or(|generation| *generation < job.session_generation as u64)
            {
                return Err(PgError::Schema);
            }
            production::validate_job(pg, scope, &job)
                .await
                .map_err(consumer)?;
            super::super::recovery_witness::validate(pg, scope, &job)
                .await
                .map_err(consumer)?;
            let progress = super::super::progress(pg, scope, &job.operation_id)
                .await
                .map_err(consumer)?
                .ok_or(PgError::Schema)?;
            if progress.job != job || progress.barrier_generation.is_some() {
                return Err(PgError::Schema);
            }
            let pending = u64::try_from(progress.replicas_pending).map_err(|_| PgError::Schema)?;
            replica_total = replica_total.checked_add(pending).ok_or(PgError::Schema)?;
            if !inventory::tombstone_covers(pg, scope, &job.operation_id).await? {
                return Err(PgError::Schema);
            }
            cursor = job.sequence;
            jobs.push(json!({"operation_id":job.operation_id,"session_id":job.session_id,"sequence":job.sequence,"session_generation":job.session_generation,"shared_barrier_generation":null,"replicas_pending":pending,"production_local_witness_validated":true,"projected_tombstone_covers":true}));
        }
    }
    if jobs.len() as u64 != inputs.compensation.jobs.count
        || replica_total != inputs.compensation.replicas.count
    {
        return Err(PgError::Schema);
    }
    Ok(
        json!({"normal_admission_refused":true,"read_only":true,"inventory":inventories,"checkpoint_projection":projection,"component_head":inputs.compensation.head,
        "generation_floors":actual_floors,"floor_consumer_checks":expected_floors.len(),"local_witnesses":witnesses,"pending_jobs":jobs,"restored_replicas":replicas,
        "shared_barriers_or_replica_ACKs_written":false,"readiness_or_grants_changed":false,"empty_population_not_synthesized":true}),
    )
}
