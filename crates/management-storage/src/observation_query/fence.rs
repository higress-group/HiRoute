//! Shared transaction fence for Tier 2 writers and session erasure.
use super::*;
use tokio_postgres::Transaction;

/// Hold the existing observation meta row through the caller's outer commit.
/// A retired request never regains content, including when a late chunk carries
/// a newer occurrence time. Per-content expiry tombstones remain an additional
/// check in the owning write helper. This function creates no top-level tx.
pub(crate) async fn content_write(
    tx: &Transaction<'_>,
    workspace: &str,
    control_epoch: &str,
    request_id: &str,
) -> Result<(), Error> {
    ingest::lock(tx, workspace, control_epoch)
        .await
        .map_err(storage)?;
    if ingest::retired(tx, workspace, control_epoch, request_id)
        .await
        .map_err(storage)?
    {
        return Err(Error::StalePreview);
    }
    let row = tx.query_opt(
        "SELECT r.session_id,r.started_at_ms FROM observation_query_request r WHERE r.workspace=$1 AND r.control_epoch=$2 AND r.request_id=$3",
        &[&workspace, &control_epoch, &request_id],
    ).await.map_err(storage)?.ok_or(Error::NotFound)?;
    let session: String = row.try_get(0).map_err(storage)?;
    let started: i64 = row.try_get(1).map_err(storage)?;
    let retired: bool = tx.query_one(
        "SELECT EXISTS(SELECT 1 FROM observation_query_session_tombstone WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3 AND through_ms>=$4)",
        &[&workspace, &control_epoch, &session, &started],
    ).await.map_err(storage)?.try_get(0).map_err(storage)?;
    if retired {
        return Err(Error::StalePreview);
    }
    Ok(())
}
