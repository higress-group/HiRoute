//! PG transcript status follows retained request evidence. Tier 1 completion
//! can precede Tier 2 delivery, and an uncertain producer tail is not evidence
//! that a particular request's capture stopped.
use super::*;
use hiroute_domain::{ContentCompleteness, ExecutionFactEnvelopeV1, ExecutionFactV1};
use std::sync::OnceLock;
use tokio_postgres::Transaction;

pub(super) fn capture_policy(facts: &[ExecutionFactEnvelopeV1]) -> Option<bool> {
    facts.iter().find_map(|envelope| match &envelope.fact {
        ExecutionFactV1::RequestFinished {
            content_capture_enabled,
            ..
        } => *content_capture_enabled,
        _ => None,
    })
}

/// The alias is a trusted query fragment for the serving epoch.
pub(super) fn request_sql(alias: &str) -> String {
    format!(include_str!("content_state.sql"), r = alias)
}

/// The same per-epoch policy and permanent cutoff used by content reads.
pub(super) fn cutoff_sql(r: &str, now: &str) -> String {
    format!(
        "COALESCE((SELECT GREATEST({now}::bigint-u.retention_days::bigint*86400000,
                                  u.expired_before_ms)
                   FROM observation_tier2_usage u
                   WHERE (u.workspace,u.control_epoch)=({r}.workspace,{r}.control_epoch)),
                  {now}::bigint-604800000)"
    )
}

/// Add read-time expiry to the stored and live capture evidence. All probes
/// use the selected request's original workspace, epoch and request ID.
pub(super) fn read_sql(r: &str, now: &str) -> String {
    format!(
        include_str!("content_visibility.sql"),
        r = r,
        now = now,
        cutoff = cutoff_sql(r, now),
        request_state = request_sql(r),
    )
}

pub(super) const SESSION_SQL: &str = "CASE
    WHEN bool_or(content_state='deleted') THEN 'deleted'
    WHEN bool_and(content_state='expired') THEN 'expired'
    WHEN bool_or(content_state='expired') THEN 'partial'
    WHEN bool_or(content_state='partial') THEN 'partial'
    WHEN bool_and(content_state='not_captured') THEN 'not_captured'
    WHEN bool_and(content_state='complete') THEN 'complete'
    ELSE 'unknown'
END";

pub(super) async fn catalog(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    request: &str,
    now: i64,
) -> Result<Option<ContentCompleteness>, Error> {
    tx.query_opt(
        &format!(
            "SELECT CASE WHEN s.content_completeness IN ('deleted','expired') THEN s.content_completeness
             ELSE {request_state} END
             FROM observation_query_request r
             JOIN observation_query_legacy_session s USING(workspace,control_epoch,session_id)
             WHERE r.workspace=$1 AND r.control_epoch=$2 AND r.request_id=$3",
            request_state = read_sql("r", "$4"),
        ),
        &[&workspace, &epoch, &request, &now],
    )
    .await
    .map_err(storage)?
    .map(|row| decode(&format!("\"{}\"", row.try_get::<_, String>(0).map_err(storage)?)))
    .transpose()
}

pub(super) async fn request(
    tx: &Transaction<'_>,
    ws: &str,
    epoch: &str,
    id: &str,
) -> Result<(), Error> {
    requests(tx, ws, epoch, &[id]).await
}

pub(super) async fn requests(
    tx: &Transaction<'_>,
    ws: &str,
    epoch: &str,
    ids: &[&str],
) -> Result<(), Error> {
    if ids.is_empty() {
        return Ok(());
    }
    tx.execute(request_update(), &[&ws, &epoch, &ids])
        .await
        .map_err(storage)?;
    Ok(())
}

fn request_update() -> &'static str {
    static SQL: OnceLock<String> = OnceLock::new();
    SQL.get_or_init(|| {
        format!(
            "UPDATE observation_query_request r SET content_completeness={}
         WHERE workspace=$1 AND control_epoch=$2 AND request_id=ANY($3::text[])",
            request_sql("r")
        )
    })
}

pub(super) async fn session_facts(
    tx: &Transaction<'_>,
    ws: &str,
    epoch: &str,
    session: &str,
) -> Result<(), Error> {
    tx.execute(SESSION_FACTS, &[&ws, &epoch, &&[session][..]])
        .await
        .map_err(storage)?;
    Ok(())
}

const SESSION_FACTS: &str = "UPDATE observation_query_legacy_session s
     SET facts_completeness=CASE
         WHEN EXISTS(SELECT 1 FROM observation_query_request r WHERE r.workspace=$1 AND r.control_epoch=$2 AND r.session_id=s.session_id AND r.facts_completeness='partial') THEN 'partial'
         WHEN EXISTS(SELECT 1 FROM observation_query_request r WHERE r.workspace=$1 AND r.control_epoch=$2 AND r.session_id=s.session_id AND r.facts_completeness='unknown')
              OR NOT EXISTS(SELECT 1 FROM observation_query_request r WHERE r.workspace=$1 AND r.control_epoch=$2 AND r.session_id=s.session_id) THEN 'unknown'
         ELSE 'complete' END
     WHERE s.workspace=$1 AND s.control_epoch=$2 AND s.session_id=ANY($3::text[])";

/// The two updates read independent columns. Request writes and session
/// upserts have already completed under the projection lock.
pub(super) async fn refresh_direct(
    tx: &deadpool_postgres::Transaction<'_>,
    ws: &str,
    epoch: &str,
    requests: &[&str],
    sessions: &[&str],
) -> Result<(), tokio_postgres::Error> {
    if !requests.is_empty() {
        let update = tx.prepare_cached(request_update()).await?;
        tx.execute(&update, &[&ws, &epoch, &requests]).await?;
    }
    let update = tx.prepare_cached(SESSION_FACTS).await?;
    tx.execute(&update, &[&ws, &epoch, &sessions]).await?;
    Ok(())
}
