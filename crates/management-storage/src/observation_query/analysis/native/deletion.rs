//! Keep user deletion and neutral retention barriers distinct, including after
//! a physical session ID is reused. The caller holds the ingest lock.
use super::project;
use crate::observation_query::{decode, encode, storage};
use hiroute_domain::ObservationQueryError as Error;
use tokio_postgres::Transaction;

/// Call after expiring a request, with the detail cutoff of that maintenance
/// pass. Local creates a generic barrier only when the session's detail is gone.
pub(crate) async fn expire_session(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    session: &str,
    cutoff: i64,
) -> Result<(), Error> {
    tx.execute(
        "INSERT INTO observation_query_native_expiry(workspace,control_epoch,session_id,through_ms)
         SELECT $1,$2,$3,$4 WHERE NOT EXISTS(SELECT 1 FROM observation_query_request
             WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3)
         ON CONFLICT(workspace,control_epoch,session_id) DO UPDATE
           SET through_ms=greatest(observation_query_native_expiry.through_ms,excluded.through_ms)",
        &[&workspace, &epoch, &session, &cutoff],
    )
    .await
    .map_err(storage)?;
    Ok(())
}

pub(crate) async fn full_delete(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    session: &str,
    through_ms: i64,
) -> Result<(), Error> {
    tx.execute(
        "INSERT INTO observation_query_native_cut(workspace,control_epoch,session_id,through_ms)
         VALUES($1,$2,$3,$4) ON CONFLICT(workspace,control_epoch,session_id) DO UPDATE
           SET through_ms=greatest(observation_query_native_cut.through_ms,excluded.through_ms)",
        &[&workspace, &epoch, &session, &through_ms],
    )
    .await
    .map_err(storage)?;
    let key: &[&(dyn tokio_postgres::types::ToSql + Sync)] = &[&workspace, &epoch, &session];
    tx.execute(
        "DELETE FROM observation_query_native_root proof USING observation_query_request src
         WHERE src.workspace=$1 AND src.control_epoch=$2 AND src.session_id=$3
           AND proof.workspace=src.workspace AND proof.control_epoch=src.control_epoch
           AND proof.request_id=src.request_id",
        key,
    )
    .await
    .map_err(storage)?;
    for table in [
        "observation_query_native_root",
        "observation_query_native_state",
        "observation_query_native_presence",
        "observation_query_native_origin",
    ] {
        tx.execute(
            &format!(
                "DELETE FROM {table} WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3"
            ),
            key,
        )
        .await
        .map_err(storage)?;
    }
    tx.execute(
        "DELETE FROM observation_query_native_stamp WHERE workspace=$1 AND control_epoch=$2
                AND (parent_id=$3 OR child_id=$3)",
        key,
    )
    .await
    .map_err(storage)?;
    let removed = tx
        .execute(
            "DELETE FROM observation_query_native_edge WHERE workspace=$1 AND control_epoch=$2
           AND (parent_id=$3 OR child_id=$3)",
            key,
        )
        .await
        .map_err(storage)?;
    if removed > 0 {
        tx.execute(
            "UPDATE observation_query_meta SET relation_revision=relation_revision+1
                    WHERE workspace=$1 AND control_epoch=$2",
            &[&workspace, &epoch],
        )
        .await
        .map_err(storage)?;
    }
    // A retained event can still contain the cut member, e.g. a new own-row
    // sample. Keyset progress is independent of whether redaction changed it.
    let mut after: Option<String> = None;
    loop {
        let rows = tx
            .query(
                "SELECT event_id,body FROM observation_query_native_event_member m
             JOIN observation_query_native_event e USING(workspace,control_epoch,event_id)
             WHERE m.workspace=$1 AND m.control_epoch=$2 AND m.session_id=$3
               AND ($4::text IS NULL OR event_id>$4) ORDER BY event_id LIMIT 128",
                &[&workspace, &epoch, &session, &after],
            )
            .await
            .map_err(storage)?;
        if rows.is_empty() {
            break;
        }
        for row in rows {
            let id = row.get::<_, String>(0);
            let body = row.get::<_, String>(1);
            let event = decode(&body)?;
            match project::retained(tx, workspace, epoch, &event)
                .await
                .map_err(storage)?
            {
                Some(retained) => {
                    let next = encode(&retained)?;
                    if next != body {
                        project::store_event(tx, workspace, epoch, &retained, &next)
                            .await
                            .map_err(storage)?;
                    }
                }
                None => {
                    tx.execute(
                        "DELETE FROM observation_query_native_event
                                WHERE workspace=$1 AND control_epoch=$2 AND event_id=$3",
                        &[&workspace, &epoch, &id],
                    )
                    .await
                    .map_err(storage)?;
                }
            }
            after = Some(id);
        }
    }
    Ok(())
}
