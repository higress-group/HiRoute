//! One maintenance transaction owns the source lock, E advance and work acknowledgement.
use super::{Error, input, live::metadata, storage};
use crate::observation_query::{decode, encode, ingest};
use tokio_postgres::{Row, Transaction};

// Only attempt identity, matching candidates and turn admission are used by
// this projection. Keep unrelated timeline payloads out of the returned rows.
pub(super) const MODEL_FACTS: &str = "(SELECT json_agg(f.fact ORDER BY f.position)::text
    FROM json_array_elements(r.timeline_facts::json) WITH ORDINALITY AS f(fact,position)
    WHERE f.fact->'fact'->>'kind' IN ('attempt_started','candidate_decision','agent_turn_admitted'))";

async fn processing_time(tx: &Transaction<'_>) -> Result<i64, Error> {
    tx.query_one(
        "SELECT floor(extract(epoch FROM clock_timestamp())*1000)::bigint",
        &[],
    )
    .await
    .map_err(storage)?
    .try_get(0)
    .map_err(storage)
}
async fn target(tx: &Transaction<'_>, workspace: &str, epoch: &str) -> Result<Option<i64>, Error> {
    let active=tx.query_opt("SELECT target_sequence FROM observation_query_numeric_progress p WHERE workspace=$1 AND control_epoch=$2 AND running AND EXISTS(SELECT 1 FROM observation_query_numeric_dirty d WHERE d.workspace=p.workspace AND d.control_epoch=p.control_epoch AND d.queue_sequence<=p.target_sequence)",&[&workspace,&epoch]).await.map_err(storage)?;
    if let Some(row) = active {
        return Ok(Some(row.try_get(0).map_err(storage)?));
    }
    let row=tx.query_one("SELECT MAX(queue_sequence) FROM observation_query_numeric_dirty WHERE workspace=$1 AND control_epoch=$2",&[&workspace,&epoch]).await.map_err(storage)?;
    let Some(target) = row.try_get::<_, Option<i64>>(0).map_err(storage)? else {
        return Ok(None);
    };
    let started = processing_time(tx).await?;
    tx.execute("INSERT INTO observation_query_numeric_progress(workspace,control_epoch,target_sequence,started_ms,last_progress_ms,running) VALUES($1,$2,$3,$4,0,true) ON CONFLICT(workspace,control_epoch) DO UPDATE SET target_sequence=excluded.target_sequence,started_ms=excluded.started_ms,last_progress_ms=0,running=true",&[&workspace,&epoch,&target,&started]).await.map_err(storage)?;
    Ok(Some(target))
}
/// Reconcile at most 200 dirty requests. A failed extraction rolls back with the
/// enclosing transaction, leaving both the previous E and the work item intact.
pub(crate) async fn reconcile(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    limit: u32,
    now: i64,
) -> Result<usize, Error> {
    if now < 0 {
        return Err(Error::InvalidQuery);
    }
    ingest::lock(tx, workspace, epoch).await.map_err(storage)?;
    let limit = limit.min(200);
    if limit == 0 {
        return Ok(0);
    }
    let Some(target) = target(tx, workspace, epoch).await? else {
        return Ok(0);
    };
    let keys = tx
        .query(
            "SELECT request_id FROM observation_query_numeric_dirty
         WHERE workspace=$1 AND control_epoch=$2 AND queue_sequence<=$3 ORDER BY queue_sequence,request_id LIMIT $4",
            &[&workspace, &epoch, &target, &i64::from(limit)],
        )
        .await
        .map_err(storage)?;
    let source_sql = format!(
        "SELECT r.request_id,r.session_id,r.turn_id,r.started_at_ms,r.finished_at_ms,
                    r.plan_id,s.agent_id,r.traffic_kind,r.accepted_ordinal,r.native_model,
                    r.valuation,r.billing,{MODEL_FACTS},t.state,r.outcome,r.receipt_id
             FROM observation_query_request r JOIN observation_query_legacy_session s USING(workspace,control_epoch,session_id)
             LEFT JOIN observation_query_turn_member t
             USING(workspace,control_epoch,request_id)
             WHERE r.workspace=$1 AND r.control_epoch=$2 AND r.request_id=$3"
    );
    let mut revision = None;
    for key in &keys {
        let id: &str = key.try_get(0).map_err(storage)?;
        let source = tx
            .query_one(&source_sql, &[&workspace, &epoch, &id])
            .await
            .map_err(storage)?;
        let input = project(workspace, &source)?;
        let body = encode(&input)?;
        let changed: bool = tx
            .query_one(
                "SELECT NOT EXISTS (SELECT 1 FROM observation_query_numeric_version
             WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3
             AND superseded_at IS NULL AND body=$4)",
                &[&workspace, &epoch, &id, &body],
            )
            .await
            .map_err(storage)?
            .get(0);
        if changed {
            let e = if let Some(e) = revision {
                e
            } else {
                let advanced = tx
                    .query_one(
                        "UPDATE observation_query_meta SET numeric_revision=numeric_revision+1
                     WHERE workspace=$1 AND control_epoch=$2 RETURNING numeric_revision",
                        &[&workspace, &epoch],
                    )
                    .await
                    .map_err(storage)?;
                let e: i64 = advanced.try_get(0).map_err(storage)?;
                revision = Some(e);
                e
            };
            tx.execute("UPDATE observation_query_numeric_version SET superseded_at=$4
                WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND superseded_at IS NULL",
                &[&workspace,&epoch,&id,&e]).await.map_err(storage)?;
            let thin = encode(&metadata(input))?;
            tx.execute("INSERT INTO observation_query_numeric_version
                (workspace,control_epoch,request_id,e,projected_ms,body,metadata) VALUES($1,$2,$3,$4,(floor(extract(epoch FROM clock_timestamp())*1000)::bigint),$5,$6)",
                &[&workspace,&epoch,&id,&e,&body,&thin]).await.map_err(storage)?;
        }
        tx.execute(
            "DELETE FROM observation_query_numeric_dirty
            WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",
            &[&workspace, &epoch, &id],
        )
        .await
        .map_err(storage)?;
    }
    if !keys.is_empty() {
        let progressed = processing_time(tx).await?;
        tx.execute("UPDATE observation_query_numeric_progress p SET last_progress_ms=$4,running=EXISTS(SELECT 1 FROM observation_query_numeric_dirty d WHERE d.workspace=p.workspace AND d.control_epoch=p.control_epoch AND d.queue_sequence<=p.target_sequence) WHERE workspace=$1 AND control_epoch=$2 AND target_sequence=$3",&[&workspace,&epoch,&target,&progressed]).await.map_err(storage)?;
    }
    Ok(keys.len())
}

pub(super) fn project(workspace: &str, row: &Row) -> Result<super::AnalysisNumericRow, Error> {
    let source = input::Source {
        request_id: row.try_get(0).map_err(storage)?,
        session_id: row.try_get(1).map_err(storage)?,
        turn_id: row.try_get(2).map_err(storage)?,
        started_at_ms: row.try_get(3).map_err(storage)?,
        finished_at_ms: row.try_get(4).map_err(storage)?,
        plan_id: row.try_get(5).map_err(storage)?,
        agent_id: row.try_get(6).map_err(storage)?,
        traffic: row.try_get(7).map_err(storage)?,
        accepted_ordinal: row
            .try_get::<_, Option<i32>>(8)
            .map_err(storage)?
            .map(u32::try_from)
            .transpose()
            .map_err(|_| Error::Corrupt)?,
        native_model: row.try_get(9).map_err(storage)?,
        outcome: row.try_get(14).map_err(storage)?,
        receipt_id: row.try_get(15).map_err(storage)?,
    };
    let optional = |index| row.try_get::<_, Option<&str>>(index).map_err(storage);
    let valuation = optional(10)?.map(decode).transpose()?;
    let billing = optional(11)?.map(decode).transpose()?.unwrap_or_default();
    let facts: Vec<hiroute_domain::ExecutionFactEnvelopeV1> =
        optional(12)?.map(decode).transpose()?.unwrap_or_default();
    if facts
        .iter()
        .any(|fact| fact.correlation.workspace_id.as_str() != workspace)
    {
        return Err(Error::Corrupt);
    }
    let turn = optional(13)?.map(decode).transpose()?;
    input::project(source, valuation, billing, facts, turn)
}

/// Caller serializes E pin/finalization and obtains the oldest live pin in the
/// same transaction. An interval ending at the floor is no longer selectable.
pub(crate) async fn release(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    minimum_live_e: Option<u64>,
) -> Result<u64, Error> {
    let floor = minimum_live_e
        .map(i64::try_from)
        .transpose()
        .map_err(|_| Error::Corrupt)?
        .unwrap_or(i64::MAX);
    tx.execute(
        "WITH expired AS (SELECT workspace,control_epoch,request_id,e FROM observation_query_numeric_version
         WHERE workspace=$1 AND control_epoch=$2 AND superseded_at<=$3
         ORDER BY superseded_at LIMIT 200)
         DELETE FROM observation_query_numeric_version v USING expired x
         WHERE (v.workspace,v.control_epoch,v.request_id,v.e)=(x.workspace,x.control_epoch,x.request_id,x.e)",
        &[&workspace,&epoch,&floor],
    ).await.map_err(storage)
}
