use super::*;

const REQUEST_LIMIT: i64 = 64;
const CANDIDATES: &str = include_str!("candidates.sql");

pub(crate) async fn install(tx: &deadpool_postgres::Transaction<'_>) -> Result<(), PgError> {
    tx.batch_execute(include_str!("schema.sql"))
        .await
        .map_err(PgError::database)
}

/// The caller holds the observation write fence for this workspace and epoch.
/// The original request cutoff and each capture's admitted deadline apply
/// independently. Deleting a capture does not retire its Tier 1 coordinates.
pub(crate) async fn cleanup(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    now: i64,
    record_empty: bool,
) -> Result<(), Error> {
    ensure(tx, workspace, epoch).await?;
    let cutoff = cutoff(tx, workspace, epoch, now).await?;
    let ids = tx
        .query(
            CANDIDATES,
            &[&workspace, &epoch, &cutoff, &now, &REQUEST_LIMIT],
        )
        .await
        .map_err(storage)?
        .into_iter()
        .map(|row| row.get::<_, String>(0))
        .collect::<Vec<_>>();
    if ids.is_empty() && !record_empty {
        return Ok(());
    }
    let before: i64 = tx
        .query_one(
            "SELECT retained_bytes FROM observation_tier2_usage
             WHERE workspace=$1 AND control_epoch=$2 FOR UPDATE",
            &[&workspace, &epoch],
        )
        .await
        .map_err(storage)?
        .get(0);
    if !ids.is_empty() {
        tx.execute(
            include_str!("expire.sql"),
            &[&workspace, &epoch, &ids, &cutoff, &now],
        )
        .await
        .map_err(storage)?;
        // A part can have been admitted under a shorter policy than the
        // enclosing Begin. A subsequent terminal must not publish it.
        tx.execute(
            "UPDATE observation_tier2_capture c SET active_content=NULL,partial=true
             WHERE c.workspace=$1 AND c.control_epoch=$2 AND c.request_id=ANY($3)
               AND EXISTS (
                   SELECT 1 FROM observation_query_content_tombstone t
                   WHERE (t.workspace,t.control_epoch,t.request_id,t.content_id)=
                         (c.workspace,c.control_epoch,c.request_id,c.active_content)
               )
               AND NOT EXISTS (
                   SELECT 1 FROM observation_tier2_part p
                   WHERE (p.workspace,p.control_epoch,p.request_id,p.content_id)=
                         (c.workspace,c.control_epoch,c.request_id,c.active_content)
               )",
            &[&workspace, &epoch, &ids],
        )
        .await
        .map_err(storage)?;
        let id_refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        super::super::content_state::requests(tx, workspace, epoch, &id_refs).await?;
        tx.execute(
            "UPDATE observation_query_meta SET revision=revision+1,visibility=visibility+1
             WHERE workspace=$1 AND control_epoch=$2",
            &[&workspace, &epoch],
        )
        .await
        .map_err(storage)?;
    }
    // The existing triggers measure the physical charged bytes that actually
    // left staging and wire storage, including cascaded chunk deletions.
    tx.execute(
        "UPDATE observation_tier2_usage
         SET last_cleanup_at_ms=$3,last_cleanup_bytes=$4-retained_bytes
         WHERE workspace=$1 AND control_epoch=$2",
        &[&workspace, &epoch, &now, &before],
    )
    .await
    .map_err(storage)?;
    Ok(())
}

pub(crate) async fn pending(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    now: i64,
) -> Result<bool, Error> {
    let cutoff = cutoff(tx, workspace, epoch, now).await?;
    Ok(tx
        .query_one(
            include_str!("pending.sql"),
            &[&workspace, &epoch, &cutoff, &now],
        )
        .await
        .map_err(storage)?
        .get(0))
}

pub(crate) async fn wire_expired(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    request: &str,
    ordinal: i64,
    capture_id: &str,
) -> Result<bool, Error> {
    Ok(tx
        .query_one(
            "SELECT EXISTS (
                 SELECT 1 FROM observation_capture_expired_wire
                 WHERE workspace=$1 AND control_epoch=$2
                   AND (capture_id=$5 OR (request_id=$3 AND attempt_ordinal=$4))
             )",
            &[&workspace, &epoch, &request, &ordinal, &capture_id],
        )
        .await
        .map_err(storage)?
        .get(0))
}

pub(crate) async fn fork_expired(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    request: &str,
    direction: &str,
    fork: &str,
) -> Result<bool, Error> {
    Ok(tx.query_one(
        "SELECT EXISTS (
             SELECT 1 FROM observation_capture_expired_fork
             WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND direction=$4 AND fork_id=$5
         )",
        &[&workspace, &epoch, &request, &direction, &fork],
    ).await.map_err(storage)?.get(0))
}

pub(super) async fn validate_schema(
    client: &impl deadpool_postgres::GenericClient,
    schema: &str,
    allow_absent: bool,
) -> Result<(), PgError> {
    let row = client.query_one(
        "SELECT count(*), count(*) FILTER (WHERE c.relkind='r' AND
             (SELECT count(*) FROM pg_attribute a WHERE a.attrelid=c.oid AND a.attnum>0
              AND NOT a.attisdropped AND a.attnotnull AND
              ((a.attname IN ('workspace','control_epoch','request_id') AND a.atttypid='text'::regtype)
               OR (c.relname='observation_capture_expired_wire' AND
                   ((a.attname='capture_id' AND a.atttypid='text'::regtype)
                    OR (a.attname='attempt_ordinal' AND a.atttypid='bigint'::regtype)))
               OR (c.relname='observation_capture_expired_fork' AND
                   a.attname IN ('direction','fork_id') AND a.atttypid='text'::regtype)))=5)
         FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace
         WHERE n.nspname=$1 AND c.relname IN
             ('observation_capture_expired_wire','observation_capture_expired_fork')",
        &[&schema],
    ).await.map_err(PgError::database)?;
    match (row.get::<_, i64>(0), row.get::<_, i64>(1)) {
        (0, 0) if allow_absent => Ok(()),
        (2, 2) => Ok(()),
        _ => Err(PgError::Schema),
    }
}
