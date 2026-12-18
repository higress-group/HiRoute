//! Finish only destination projections of already-retired imported requests.
//! No selection, financial archive, source-file removal or live-body read occurs.
use super::*;
use tokio_postgres::Transaction;

// Persisted target_step indexes this append-only list. Reordering requires an
// explicit conversion of outstanding jobs, not a fresh interpretation of them.
pub(crate) const REQUEST_TABLES: &[&str] = &[
    "observation_query_content_chunk",
    "observation_tier2_chunk",
    "observation_query_content",
    "observation_tier2_part",
    "observation_tier2_capture",
    "observation_query_transcript",
    "observation_query_fact",
    "observation_query_relation",
    "observation_query_attempt_model",
    "observation_query_quality_member",
    "observation_query_turn_member",
    "observation_analysis_reason_decision",
    "observation_analysis_reason_member",
    "observation_query_native_root",
];

/// Default runtime DML cannot manufacture a retired source obligation. Keep
/// existing readers and permit prior writers to advance only the target tail.
pub(crate) async fn protect_jobs(
    tx: &deadpool_postgres::Transaction<'_>,
    schema: &str,
) -> Result<(), PgError> {
    for (table, columns) in [
        (
            "observation_query_capacity_request",
            "target_step,completed",
        ),
        ("observation_query_capacity_blob", "completed"),
    ] {
        let roles = tx.query("SELECT acl.grantee,CASE WHEN acl.grantee=0 THEN 'PUBLIC' ELSE pg_get_userbyid(acl.grantee) END,bool_or(acl.privilege_type='UPDATE') OR CASE WHEN acl.grantee=0 THEN false ELSE has_column_privilege(acl.grantee,c.oid,'completed','UPDATE') END FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace CROSS JOIN LATERAL aclexplode(coalesce(c.relacl,acldefault('r',c.relowner))) acl WHERE n.nspname=$1 AND c.relname=$2 AND acl.grantee<>c.relowner GROUP BY acl.grantee,c.oid", &[&schema,&table]).await.map_err(PgError::database)?;
        for role in roles {
            let oid: u32 = role.get(0);
            let name: String = role.get(1);
            let quoted = if oid == 0 {
                "PUBLIC".into()
            } else {
                format!("\"{}\"", name.replace('"', "\"\""))
            };
            tx.batch_execute(&format!(
                "REVOKE INSERT,UPDATE,DELETE ON \"{schema}\".{table} FROM {quoted}"
            ))
            .await
            .map_err(PgError::database)?;
            if role.get::<_, bool>(2) {
                tx.batch_execute(&format!(
                    "GRANT UPDATE({columns}) ON \"{schema}\".{table} TO {quoted}"
                ))
                .await
                .map_err(PgError::database)?;
            }
        }
    }
    Ok(())
}

pub(crate) async fn validate_schema(
    client: &impl deadpool_postgres::GenericClient,
    schema: &str,
    allow_absent: bool,
) -> Result<(), PgError> {
    let tables = [
        (
            "observation_query_capacity_request",
            vec![
                "source_id",
                "workspace",
                "control_epoch",
                "request_id",
                "session_id",
                "source_step",
                "deleted_at_ms",
                "target_step",
                "completed",
            ],
        ),
        (
            "observation_query_capacity_blob",
            vec![
                "source_id",
                "workspace",
                "control_epoch",
                "digest",
                "completed",
            ],
        ),
    ];
    let names = tables.iter().map(|(name, _)| *name).collect::<Vec<_>>();
    let row = client.query_one("SELECT count(*),count(*) FILTER(WHERE c.relkind='r') FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname=$1 AND c.relname=ANY($2::text[]::name[])", &[&schema,&names]).await.map_err(PgError::database)?;
    if allow_absent && row.get::<_, i64>(0) == 0 {
        return Ok(());
    }
    if row.get::<_, i64>(0) != 2 || row.get::<_, i64>(1) != 2 {
        return Err(PgError::Schema);
    }
    for (table, columns) in tables {
        let actual = client.query("SELECT column_name FROM information_schema.columns WHERE table_schema=$1 AND table_name=$2", &[&schema,&table]).await.map_err(PgError::database)?;
        let actual = actual
            .iter()
            .map(|row| row.get::<_, String>(0))
            .collect::<std::collections::BTreeSet<_>>();
        if columns.iter().any(|column| !actual.contains(*column)) {
            return Err(PgError::Schema);
        }
    }
    Ok(())
}

pub(crate) async fn request_barrier(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    request: &str,
    session: &str,
    deleted: i64,
) -> Result<(), Error> {
    let valid: bool = tx.query_one("SELECT NOT EXISTS(SELECT 1 FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3) AND EXISTS(SELECT 1 FROM observation_query_tombstone WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND session_id=$4 AND NOT content_only AND deleted_at_ms>=$5)", &[&workspace,&epoch,&request,&session,&deleted]).await.map_err(storage)?.get(0);
    if !valid {
        return Err(Error::Corrupt);
    }
    Ok(())
}

pub(crate) async fn request_clean(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    request: &str,
) -> Result<bool, Error> {
    for table in REQUEST_TABLES {
        let found: bool = tx.query_one(&format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3)"), &[&workspace,&epoch,&request]).await.map_err(storage)?.get(0);
        if found {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(crate) async fn blob_clean(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    digest: &str,
) -> Result<bool, Error> {
    Ok(!tx.query_one("SELECT EXISTS(SELECT 1 FROM observation_query_content c WHERE c.workspace=$1 AND c.control_epoch=$2 AND c.page::jsonb->>'original_digest'=$3 AND NOT EXISTS(SELECT 1 FROM observation_query_request r WHERE r.workspace=c.workspace AND r.control_epoch=c.control_epoch AND r.request_id=c.request_id))", &[&workspace,&epoch,&digest]).await.map_err(storage)?.get::<_, bool>(0))
}

/// The caller holds the same namespace lock as ingestion and ordinary erasure.
/// Each row deletion or durable phase advance consumes this pass's shared bound.
pub(crate) async fn drain(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    limit: usize,
) -> Result<usize, Error> {
    if limit == 0 || limit > 200 {
        return Err(Error::InvalidQuery);
    }
    let mut remaining = limit;
    while remaining > 0 {
        if let Some(row) = tx.query_opt("SELECT source_id,request_id,session_id,deleted_at_ms,target_step FROM observation_query_capacity_request WHERE workspace=$1 AND control_epoch=$2 AND NOT completed ORDER BY source_id,request_id LIMIT 1 FOR UPDATE", &[&workspace,&epoch]).await.map_err(storage)? {
            let source: String = row.get(0); let request: String = row.get(1); let session: String = row.get(2); let deleted: i64 = row.get(3);
            let step = usize::try_from(row.get::<_, i64>(4)).map_err(storage)?;
            request_barrier(tx, workspace, epoch, &request, &session, deleted).await?;
            if let Some(table) = REQUEST_TABLES.get(step) {
                let changed = tx.execute(&format!("DELETE FROM {table} WHERE ctid IN(SELECT ctid FROM {table} WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 LIMIT $4)"), &[&workspace,&epoch,&request,&(remaining as i64)]).await.map_err(storage)?;
                if changed == 0 {
                    tx.execute("UPDATE observation_query_capacity_request SET target_step=target_step+1 WHERE source_id=$1 AND workspace=$2 AND control_epoch=$3 AND request_id=$4", &[&source,&workspace,&epoch,&request]).await.map_err(storage)?;
                }
                remaining -= usize::try_from(changed.max(1)).map_err(storage)?;
            } else {
                if step != REQUEST_TABLES.len() || !request_clean(tx, workspace, epoch, &request).await? { return Err(Error::Corrupt); }
                tx.execute("UPDATE observation_query_legacy_session s SET content_completeness='expired',facts_completeness='unknown',tombstone_reason='retention_expired',agent_id='',correlation='unproven' WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3 AND NOT EXISTS(SELECT 1 FROM observation_query_request r WHERE r.workspace=s.workspace AND r.control_epoch=s.control_epoch AND r.session_id=s.session_id)", &[&workspace,&epoch,&session]).await.map_err(storage)?;
                tx.execute("UPDATE observation_query_capacity_request SET completed=true WHERE source_id=$1 AND workspace=$2 AND control_epoch=$3 AND request_id=$4", &[&source,&workspace,&epoch,&request]).await.map_err(storage)?;
                remaining -= 1;
            }
            continue;
        }
        let Some(row) = tx.query_opt("SELECT source_id,digest FROM observation_query_capacity_blob WHERE workspace=$1 AND control_epoch=$2 AND NOT completed ORDER BY source_id,digest LIMIT 1 FOR UPDATE", &[&workspace,&epoch]).await.map_err(storage)? else { break; };
        let source: String = row.get(0);
        let digest: String = row.get(1);
        // Body rows are per request in PG. Never remove a shared survivor merely
        // because the source queued its digest for a reference recheck.
        let chunks = tx.execute("DELETE FROM observation_query_content_chunk chunk WHERE chunk.ctid IN(SELECT chunk.ctid FROM observation_query_content_chunk chunk JOIN observation_query_content c USING(workspace,control_epoch,request_id,content_id) WHERE c.workspace=$1 AND c.control_epoch=$2 AND c.page::jsonb->>'original_digest'=$3 AND NOT EXISTS(SELECT 1 FROM observation_query_request r WHERE r.workspace=c.workspace AND r.control_epoch=c.control_epoch AND r.request_id=c.request_id) LIMIT $4)", &[&workspace,&epoch,&digest,&(remaining as i64)]).await.map_err(storage)?;
        if chunks > 0 {
            remaining -= usize::try_from(chunks).map_err(storage)?;
            continue;
        }
        let rows = tx.execute("DELETE FROM observation_query_content c WHERE c.ctid IN(SELECT c.ctid FROM observation_query_content c WHERE c.workspace=$1 AND c.control_epoch=$2 AND c.page::jsonb->>'original_digest'=$3 AND NOT EXISTS(SELECT 1 FROM observation_query_request r WHERE r.workspace=c.workspace AND r.control_epoch=c.control_epoch AND r.request_id=c.request_id) LIMIT $4)", &[&workspace,&epoch,&digest,&(remaining as i64)]).await.map_err(storage)?;
        if rows > 0 {
            remaining -= usize::try_from(rows).map_err(storage)?;
            continue;
        }
        if !blob_clean(tx, workspace, epoch, &digest).await? {
            return Err(Error::Corrupt);
        }
        tx.execute("UPDATE observation_query_capacity_blob SET completed=true WHERE source_id=$1 AND workspace=$2 AND control_epoch=$3 AND digest=$4", &[&source,&workspace,&epoch,&digest]).await.map_err(storage)?;
        remaining -= 1;
    }
    if remaining != limit {
        tx.execute("UPDATE observation_query_meta SET revision=revision+1,visibility=visibility+1,quality_revision=quality_revision+1 WHERE workspace=$1 AND control_epoch=$2", &[&workspace,&epoch]).await.map_err(storage)?;
    }
    Ok(limit - remaining)
}
