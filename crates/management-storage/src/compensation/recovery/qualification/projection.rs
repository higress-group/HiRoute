//! Independently compare the installed projection with the real checkpoint rows.
use super::*;

pub(super) async fn verify(
    pg: &tokio_postgres::Transaction<'_>,
    inputs: &Inputs,
) -> Result<Value, PgError> {
    for (table, column, removed, filter) in [
        (
            "gateway_deletion_barriers",
            "workspace_id",
            "-'control_epoch'",
            "TRUE",
        ),
        (
            "gateway_budget_periods",
            "workspace_id",
            "-'control_epoch'",
            "TRUE",
        ),
        (
            "deletion_compensation",
            "workspace",
            "-'control_epoch'-'barrier_generation'",
            "r.barrier_generation IS NULL OR EXISTS(SELECT 1 FROM deletion_compensation_replica p WHERE p.workspace=r.workspace AND p.control_epoch=r.control_epoch AND p.operation_id=r.operation_id AND p.cleared_through IS NULL)",
        ),
        (
            "deletion_compensation_replica",
            "workspace",
            "-'control_epoch'",
            "r.cleared_through IS NULL AND EXISTS(SELECT 1 FROM deletion_compensation c WHERE c.workspace=r.workspace AND c.control_epoch=r.control_epoch AND c.operation_id=r.operation_id)",
        ),
    ] {
        // All fragments are constants above; the two real epoch scopes remain
        // parameters. No acknowledged old replica can become a new obligation.
        let sql = format!(
            "WITH prior_rows AS(SELECT to_jsonb(r){removed} AS item FROM {table} r WHERE {column}=$1 AND control_epoch=$2 AND ({filter})),restored_rows AS(SELECT to_jsonb(r){removed} AS item FROM {table} r WHERE {column}=$1 AND control_epoch=$3) SELECT NOT EXISTS((SELECT item FROM prior_rows EXCEPT ALL SELECT item FROM restored_rows) UNION ALL (SELECT item FROM restored_rows EXCEPT ALL SELECT item FROM prior_rows))"
        );
        let equal: bool = pg
            .query_one(
                &sql,
                &[
                    &inputs.workspace_id,
                    &inputs.checkpoint_control_epoch,
                    &inputs.control_epoch,
                ],
            )
            .await
            .map_err(PgError::database)?
            .get(0);
        if !equal {
            return Err(PgError::Schema);
        }
    }
    let source_head=pg.query_opt("SELECT sequence FROM deletion_compensation_head WHERE workspace=$1 AND control_epoch=$2",&[&inputs.workspace_id,&inputs.checkpoint_control_epoch]).await.map_err(PgError::database)?;
    if source_head.map_or(0, |r| r.get::<_, i64>(0)) != inputs.compensation.head {
        return Err(PgError::Schema);
    }
    let prior:bool=pg.query_one("SELECT EXISTS(SELECT 1 FROM gateway_control_epochs e WHERE e.workspace_id=$1 AND e.control_epoch=$2 AND ((e.recovery_id IS NULL AND NOT EXISTS(SELECT 1 FROM deletion_recovery_frontier f WHERE f.workspace=e.workspace_id AND f.control_epoch=e.control_epoch)) OR (e.recovery_id IS NOT NULL AND EXISTS(SELECT 1 FROM deletion_recovery_frontier f JOIN gateway_control_epochs previous ON previous.workspace_id=f.workspace AND previous.control_epoch=f.checkpoint_control_epoch WHERE f.workspace=e.workspace_id AND f.control_epoch=e.control_epoch AND f.recovery_id=e.recovery_id AND f.checkpoint_inventory_sha256 ~ '^[0-9a-f]{64}$' AND f.component_head BETWEEN 0 AND $3))))",&[&inputs.workspace_id,&inputs.checkpoint_control_epoch,&inputs.compensation.head]).await.map_err(PgError::database)?.get(0);
    if !prior {
        return Err(PgError::Schema);
    }
    let source_floors=pg.query("SELECT session_id,max(generation)::text FROM(SELECT session_id,session_generation::numeric AS generation FROM deletion_compensation WHERE workspace=$1 AND control_epoch=$2 UNION ALL SELECT session_id,session_generation FROM gateway_deletion_barriers WHERE workspace_id=$1 AND control_epoch=$2 UNION ALL SELECT session_id,generation FROM deletion_recovery_generation_floor WHERE workspace=$1 AND control_epoch=$2) prior GROUP BY session_id ORDER BY session_id",&[&inputs.workspace_id,&inputs.checkpoint_control_epoch]).await.map_err(PgError::database)?;
    let rows = source_floors
        .into_iter()
        .map(|r| Generation {
            session_id: r.get(0),
            generation: r.get(1),
        })
        .collect::<Vec<_>>();
    if generations(&rows)? != generations(&inputs.compensation.generation_floors)? {
        return Err(PgError::Schema);
    }
    // A new-epoch witness is never a fabricated/relabelled local commit. The
    // production witness validator authenticates these older local coordinates.
    let relabelled:bool=pg.query_one("SELECT EXISTS(SELECT 1 FROM deletion_recovery_job_witness WHERE workspace=$1 AND control_epoch=$2 AND local_control_epoch=$2)",&[&inputs.workspace_id,&inputs.control_epoch]).await.map_err(PgError::database)?.get(0);
    if relabelled {
        return Err(PgError::Schema);
    }
    let tombstones:bool=pg.query_one("WITH expected AS(SELECT c.session_id,bool_and(t.content_only) AS content_only,bool_or(t.delete_rollups) AS delete_rollups,max(t.deleted_at_ms) AS deleted_at_ms,max(t.through_ms) AS through_ms FROM deletion_recovery_job_witness p JOIN deletion_compensation c USING(workspace,control_epoch,operation_id) JOIN observation_query_session_tombstone t ON t.workspace=p.workspace AND t.control_epoch=p.local_control_epoch AND t.session_id=c.session_id WHERE p.workspace=$1 AND p.control_epoch=$2 GROUP BY c.session_id),actual AS(SELECT session_id,content_only,delete_rollups,deleted_at_ms,through_ms FROM observation_query_session_tombstone WHERE workspace=$1 AND control_epoch=$2) SELECT NOT EXISTS((SELECT * FROM expected EXCEPT ALL SELECT * FROM actual) UNION ALL (SELECT * FROM actual EXCEPT ALL SELECT * FROM expected))",&[&inputs.workspace_id,&inputs.control_epoch]).await.map_err(PgError::database)?.get(0);
    if !tombstones {
        return Err(PgError::Schema);
    }
    Ok(
        json!({"checkpoint_control_epoch":inputs.checkpoint_control_epoch,"eligible_jobs_and_exact_replica_identities_equal":true,"barriers_and_budget_periods_equal":true,"historical_generation_maxima_equal":true,"projected_tombstones_equal":true,"local_commit_relabelled":false}),
    )
}
