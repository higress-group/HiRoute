//! Shared transaction fence for Tier 2 writers and session erasure.
use super::*;
use tokio_postgres::Transaction;

const CONTENT_WRITE_SQL: &str = "SELECT
    EXISTS(SELECT 1 FROM observation_query_tombstone WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3),
    r.session_id IS NOT NULL,
    CASE WHEN r.session_id IS NULL THEN false ELSE EXISTS(
        SELECT 1 FROM observation_query_session_tombstone
        WHERE workspace=$1 AND control_epoch=$2 AND session_id=r.session_id AND through_ms>=r.started_at_ms
    ) END
 FROM (VALUES (1)) AS seed(n)
 LEFT JOIN observation_query_request r
   ON r.workspace=$1 AND r.control_epoch=$2 AND r.request_id=$3";

fn check_content_write_row(row: &tokio_postgres::Row) -> Result<(), Error> {
    if row.try_get::<_, bool>(0).map_err(storage)? {
        return Err(Error::StalePreview);
    }
    if !row.try_get::<_, bool>(1).map_err(storage)? {
        return Err(Error::NotFound);
    }
    if row.try_get::<_, bool>(2).map_err(storage)? {
        return Err(Error::StalePreview);
    }
    Ok(())
}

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
    let row = tx
        .query_one(
            CONTENT_WRITE_SQL,
            &[&workspace, &control_epoch, &request_id],
        )
        .await
        .map_err(storage)?;
    check_content_write_row(&row)
}

/// Fast path when the caller already holds `ingest::lock` on `tx`.
/// Combines request tombstone, request existence, and session tombstone checks
/// into one cached query.
pub(crate) async fn content_write_fenced(
    tx: &deadpool_postgres::Transaction<'_>,
    workspace: &str,
    control_epoch: &str,
    request_id: &str,
) -> Result<(), Error> {
    let stmt = tx
        .prepare_cached(CONTENT_WRITE_SQL)
        .await
        .map_err(storage)?;
    let row = tx
        .query_one(&stmt, &[&workspace, &control_epoch, &request_id])
        .await
        .map_err(storage)?;
    check_content_write_row(&row)
}
