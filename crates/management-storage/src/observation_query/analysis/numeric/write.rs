//! One maintenance transaction owns the source lock, E advance and work acknowledgement.
use super::{Error, input, live::metadata, storage};
use crate::observation_query::{decode, encode, ingest};
use deadpool_postgres::Transaction;
use tokio_postgres::Row;

// Only attempt identity, matching candidates and turn admission are used by
// this projection. Keep unrelated timeline payloads out of the returned rows.
pub(super) const MODEL_FACTS: &str = "(SELECT json_agg(f.fact ORDER BY f.position)::text
    FROM json_array_elements(r.timeline_facts::json) WITH ORDINALITY AS f(fact,position)
    WHERE f.fact->'fact'->>'kind' IN ('attempt_started','candidate_decision','agent_turn_admitted'))";

async fn target(tx: &Transaction<'_>, workspace: &str, epoch: &str) -> Result<Option<i64>, Error> {
    let row = tx
        .query_one(
            &tx.prepare_cached(
                "WITH active AS (SELECT target_sequence FROM observation_query_numeric_progress p
         WHERE workspace=$1 AND control_epoch=$2 AND running
           AND EXISTS(SELECT 1 FROM observation_query_numeric_dirty d
               WHERE d.workspace=p.workspace AND d.control_epoch=p.control_epoch
                 AND d.queue_sequence<=p.target_sequence))
         SELECT COALESCE((SELECT target_sequence FROM active),
             (SELECT MAX(queue_sequence) FROM observation_query_numeric_dirty
              WHERE workspace=$1 AND control_epoch=$2)), EXISTS(SELECT 1 FROM active)",
            )
            .await
            .map_err(storage)?,
            &[&workspace, &epoch],
        )
        .await
        .map_err(storage)?;
    let Some(target) = row.try_get::<_, Option<i64>>(0).map_err(storage)? else {
        return Ok(None);
    };
    if !row.try_get::<_, bool>(1).map_err(storage)? {
        tx.execute(&tx.prepare_cached("INSERT INTO observation_query_numeric_progress
            (workspace,control_epoch,target_sequence,started_ms,last_progress_ms,running)
            VALUES($1,$2,$3,(floor(extract(epoch FROM clock_timestamp())*1000)::bigint),0,true)
            ON CONFLICT(workspace,control_epoch) DO UPDATE SET
              target_sequence=excluded.target_sequence,started_ms=excluded.started_ms,last_progress_ms=0,running=true").await.map_err(storage)?,
            &[&workspace,&epoch,&target]).await.map_err(storage)?;
    }
    Ok(Some(target))
}

mod batch;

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
    reconcile_locked(tx, workspace, epoch, limit).await
}

/// Caller holds the metadata row FOR UPDATE (maintenance) or FOR NO KEY
/// UPDATE (Direct projection) through the same commit as the source writes.
pub(in crate::observation_query) async fn reconcile_locked(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    limit: u32,
) -> Result<usize, Error> {
    let limit = limit.min(200);
    if limit == 0 {
        return Ok(0);
    }
    let Some(target) = target(tx, workspace, epoch).await? else {
        return Ok(0);
    };
    let keys = tx
        .query(
            &tx.prepare_cached(
                "SELECT d.request_id,
             COALESCE(octet_length(r.timeline_facts)::bigint,0)
             + COALESCE(octet_length(r.billing)::bigint,0)
             + COALESCE(octet_length(r.valuation)::bigint,0)
             + COALESCE(octet_length(t.state)::bigint,0)
             + COALESCE(octet_length(v.body)::bigint,0)
         FROM observation_query_numeric_dirty d
         LEFT JOIN observation_query_request r USING(workspace,control_epoch,request_id)
         LEFT JOIN observation_query_turn_member t USING(workspace,control_epoch,request_id)
         LEFT JOIN observation_query_numeric_version v
           ON (v.workspace,v.control_epoch,v.request_id)=(d.workspace,d.control_epoch,d.request_id)
             AND v.superseded_at IS NULL
         WHERE d.workspace=$1 AND d.control_epoch=$2 AND d.queue_sequence<=$3
         ORDER BY d.queue_sequence,d.request_id LIMIT $4",
            )
            .await
            .map_err(storage)?,
            &[&workspace, &epoch, &target, &i64::from(limit)],
        )
        .await
        .map_err(storage)?;
    let keys = keys
        .into_iter()
        .map(|row| {
            Ok((
                row.try_get::<_, String>(0).map_err(storage)?,
                row.try_get::<_, i64>(1).map_err(storage)?,
            ))
        })
        .collect::<Result<Vec<_>, Error>>()?;
    let mut revision = None;
    let mut pending = keys.as_slice();
    while !pending.is_empty() {
        let count = batch::group_len(pending);
        batch::apply(tx, workspace, epoch, &pending[..count], &mut revision).await?;
        pending = &pending[count..];
    }
    if !keys.is_empty() {
        tx.execute(
            &tx.prepare_cached(
                "UPDATE observation_query_numeric_progress p
            SET last_progress_ms=(floor(extract(epoch FROM clock_timestamp())*1000)::bigint),
                running=EXISTS(SELECT 1 FROM observation_query_numeric_dirty d
                    WHERE d.workspace=p.workspace AND d.control_epoch=p.control_epoch
                      AND d.queue_sequence<=p.target_sequence)
            WHERE workspace=$1 AND control_epoch=$2 AND target_sequence=$3",
            )
            .await
            .map_err(storage)?,
            &[&workspace, &epoch, &target],
        )
        .await
        .map_err(storage)?;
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
    tx: &tokio_postgres::Transaction<'_>,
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
