//! Discover work without excluding Direct writers, then recheck under the fence.
use super::*;

pub(super) async fn lock(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    try_only: bool,
) -> Result<(), Error> {
    if try_only {
        let acquired: bool = tx
            .query_one(
                "SELECT pg_try_advisory_xact_lock(
                    hashtextextended(jsonb_build_array('hiroute.observation_query.fence', $1::text, $2::text)::text, 0)
                 )",
                &[&workspace, &epoch],
            )
            .await
            .map_err(storage)?
            .get(0);
        if !acquired {
            return Err(Error::ReaderBusy);
        }
    }
    // Reentrant for the try-only path. Preserve the single fence/metadata order.
    ingest::lock(tx, workspace, epoch).await.map_err(storage)
}

pub(super) async fn pending(
    tx: &deadpool_postgres::Transaction<'_>,
    workspace: &str,
    epoch: &str,
    now: i64,
) -> Result<bool, Error> {
    let cutoff = now.saturating_sub(hiroute_observation::managed_text::RETENTION_MS);
    let stmt = tx
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM observation_query_request
             WHERE workspace=$1 AND control_epoch=$2 AND started_at_ms<=$3)
         OR EXISTS(SELECT 1 FROM observation_analysis_scope
             WHERE workspace=$1 AND control_epoch=$2 AND expires_ms<=$4)
         OR EXISTS(SELECT 1 FROM observation_analysis_price p
             WHERE workspace=$1 AND control_epoch=$2 AND expires_ms<=$4
             AND NOT EXISTS(SELECT 1 FROM observation_analysis_scope s
                 WHERE s.workspace=p.workspace AND s.control_epoch=p.control_epoch
                 AND s.price_id=p.id AND s.expires_ms>$4))
         OR EXISTS(SELECT 1 FROM observation_query_numeric_dirty
             WHERE workspace=$1 AND control_epoch=$2)",
        )
        .await
        .map_err(storage)?;
    let due: bool = tx
        .query_one(&stmt, &[&workspace, &epoch, &cutoff, &now])
        .await
        .map_err(storage)?
        .get(0);
    if due || super::super::capture_storage::pending(tx, workspace, epoch, now).await? {
        return Ok(true);
    }
    let floor = super::super::analysis::lifecycle::minimum_live_numeric(tx, workspace, epoch, now)
        .await?
        .map(i64::try_from)
        .transpose()
        .map_err(|_| Error::Corrupt)?
        .unwrap_or(i64::MAX);
    Ok(tx
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM observation_query_numeric_version
         WHERE workspace=$1 AND control_epoch=$2 AND superseded_at<=$3)",
            &[&workspace, &epoch, &floor],
        )
        .await
        .map_err(storage)?
        .get(0))
}
