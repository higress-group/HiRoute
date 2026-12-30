//! The enterprise integration shares T07's one issued deletion cursor. The
//! standalone component head is not a second wire sequence authority.
use super::*;
use std::collections::BTreeSet;
use std::sync::atomic::Ordering;

pub(crate) async fn installed_for_pool(
    tx: &Transaction<'_>,
    pool: &crate::PgPool,
) -> Result<bool, Error> {
    if pool.compensation_installed.load(Ordering::Acquire) {
        return Ok(true);
    }
    let present = installed(tx, &pool.config.schema).await?;
    // Runtime schema changes require a new admitted pool. Cache only a complete
    // layout, so legacy databases can still discover a subsequent installation.
    if present {
        pool.compensation_installed.store(true, Ordering::Release);
    }
    Ok(present)
}

pub(crate) async fn installed(tx: &Transaction<'_>, schema: &str) -> Result<bool, Error> {
    let names = [
        "deletion_compensation_head",
        "deletion_compensation",
        "deletion_compensation_replica",
    ]
    .map(|name| format!("{schema}.{name}"));
    let names = names.to_vec();
    let count: i64 = tx
        .query_one(
            "SELECT count(*) FROM unnest($1::text[]) t(name) WHERE to_regclass(name) IS NOT NULL",
            &[&names],
        )
        .await?
        .try_get(0)?;
    if count == 0 {
        return Ok(false);
    }
    if count != 3 {
        return Err(Error::Invalid);
    }
    for (table, required) in [
        (
            "deletion_compensation_head",
            &["workspace", "control_epoch", "sequence"][..],
        ),
        (
            "deletion_compensation",
            &[
                "workspace",
                "control_epoch",
                "operation_id",
                "session_id",
                "content_only",
                "delete_rollups",
                "through_ms",
                "accepted_change_digest",
                "sequence",
                "session_generation",
                "barrier_generation",
            ][..],
        ),
        (
            "deletion_compensation_replica",
            &[
                "workspace",
                "control_epoch",
                "operation_id",
                "pod_uid",
                "process_epoch",
                "cleared_through",
            ][..],
        ),
    ] {
        let ordinary:bool=tx.query_one("SELECT EXISTS(SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname=$1 AND c.relname=$2 AND c.relkind='r')",&[&schema,&table]).await?.try_get(0)?;
        let columns=tx.query("SELECT column_name::text FROM information_schema.columns WHERE table_schema=$1 AND table_name=$2",&[&schema,&table]).await?.iter().map(|row|row.try_get::<_,String>(0)).collect::<Result<BTreeSet<_>,_>>()?;
        if !ordinary || required.iter().any(|name| !columns.contains(*name)) {
            return Err(Error::Invalid);
        }
    }
    Ok(true)
}

/// The caller holds the T07 workspace row before this observation transaction.
/// A restored/replaced epoch must stop old writers; never relabel their jobs.
pub(crate) async fn current_epoch(tx: &Transaction<'_>, scope: Scope<'_>) -> Result<(), Error> {
    scope.validate()?;
    let current=tx.query_opt("SELECT w.control_epoch,e.recovery_ready FROM gateway_sync_workspaces w JOIN gateway_control_epochs e ON e.workspace_id=w.workspace_id AND e.control_epoch=w.control_epoch WHERE w.workspace_id=$1",&[&scope.workspace]).await?;
    let row = current.ok_or(Error::WrongScope)?;
    if row.try_get::<_, String>(0)? != scope.control_epoch {
        return Err(Error::WrongScope);
    }
    if !row.try_get::<_, bool>(1)? {
        return Err(Error::RecoveryPending);
    }
    Ok(())
}

pub(crate) async fn lock_workspace(tx: &Transaction<'_>, scope: Scope<'_>) -> Result<(), Error> {
    fence_workspace(
        tx,
        scope,
        "SELECT revision FROM workspace_revision_heads WHERE workspace_id=$1 FOR UPDATE",
    )
    .await
}

pub(crate) async fn share_workspace(tx: &Transaction<'_>, scope: Scope<'_>) -> Result<(), Error> {
    fence_workspace(
        tx,
        scope,
        "SELECT revision FROM workspace_revision_heads WHERE workspace_id=$1 FOR SHARE",
    )
    .await
}

async fn fence_workspace(tx: &Transaction<'_>, scope: Scope<'_>, lock: &str) -> Result<(), Error> {
    scope.validate()?;
    // Identical row and order to repository::records::lock_workspace, without a
    // nested transaction or a separate advisory lock domain.
    let row = tx.query_opt(lock, &[&scope.workspace]).await?;
    if row.is_none() {
        return Err(Error::WrongScope);
    }
    current_epoch(tx, scope).await
}

/// Only the reviewed T07 session owner calls this after its offered-prefix and
/// sticky-reset checks. Use the session's accepted cleared value, not raw input.
pub(crate) async fn acknowledge_sync(
    tx: &deadpool_postgres::Transaction<'_>,
    pool: &crate::PgPool,
    scope: Scope<'_>,
    replica: &Replica,
    cleared: u64,
    issued: u64,
) -> Result<(), Error> {
    if !installed_for_pool(tx, pool).await? {
        return Ok(());
    }
    scope.validate()?;
    if cleared > issued || replica.pod_uid.is_empty() || replica.process_epoch.is_empty() {
        return Err(Error::Invalid);
    }
    // A legacy T07-only workspace can share a database that contains component
    // tables for another scope. Its ACK must not require an unrelated T95 store.
    let pending_stmt = tx
        .prepare_cached(
            "SELECT EXISTS(
                SELECT 1 FROM deletion_compensation_replica
                WHERE workspace=$1 AND control_epoch=$2 AND pod_uid=$3
                  AND process_epoch=$4 AND cleared_through IS NULL
            )",
        )
        .await?;
    let has_pending: bool = tx
        .query_one(
            &pending_stmt,
            &[
                &scope.workspace,
                &scope.control_epoch,
                &replica.pod_uid,
                &replica.process_epoch,
            ],
        )
        .await?
        .try_get(0)?;
    if !has_pending {
        return Ok(());
    }
    // T07 retains the full u64 accepted cursor. Component jobs are bigint;
    // a higher valid global cursor covers every such job without narrowing the
    // published protocol or pretending the original cursor itself was smaller.
    let cleared = i64::try_from(cleared).unwrap_or(i64::MAX);
    let stmt = tx
        .prepare_cached(
            "UPDATE deletion_compensation_replica r SET cleared_through=$5
             FROM deletion_compensation c
             JOIN gateway_deletion_barriers b
               ON b.workspace_id=c.workspace AND b.control_epoch=c.control_epoch
              AND b.operation_id=c.operation_id AND b.sequence=c.sequence
              AND b.session_id=c.session_id AND b.session_generation=c.session_generation
             JOIN observation_query_delete_job d
               ON d.workspace=c.workspace AND d.control_epoch=c.control_epoch
              AND d.change_digest=c.accepted_change_digest
             JOIN observation_query_session_tombstone t
               ON t.workspace=c.workspace AND t.control_epoch=c.control_epoch
              AND t.session_id=c.session_id AND t.through_ms>=c.through_ms
              AND (NOT t.content_only OR c.content_only)
              AND (NOT c.delete_rollups OR t.delete_rollups)
             WHERE r.workspace=c.workspace AND r.control_epoch=c.control_epoch
               AND r.operation_id=c.operation_id AND c.workspace=$1 AND c.control_epoch=$2
               AND r.pod_uid=$3 AND r.process_epoch=$4 AND c.sequence<=$5
               AND r.cleared_through IS NULL",
        )
        .await?;
    tx.execute(
        &stmt,
        &[
            &scope.workspace,
            &scope.control_epoch,
            &replica.pod_uid,
            &replica.process_epoch,
            &cleared,
        ],
    )
    .await?;
    Ok(())
}

/// A prototype/old outbox row alone cannot assert a production deletion. All
/// immutable identities and the original local commit witness must close.
pub(crate) async fn validate_job(
    tx: &Transaction<'_>,
    scope: Scope<'_>,
    job: &super::Job,
) -> Result<(), Error> {
    scope.check(&job.workspace, &job.control_epoch)?;
    let closed:bool=tx.query_one("SELECT EXISTS(SELECT 1 FROM deletion_compensation c JOIN gateway_deletion_barriers b ON b.workspace_id=c.workspace AND b.control_epoch=c.control_epoch AND b.operation_id=c.operation_id AND b.sequence=c.sequence AND b.session_id=c.session_id AND b.session_generation=c.session_generation JOIN observation_query_delete_job d ON d.workspace=c.workspace AND d.control_epoch=c.control_epoch AND d.change_digest=c.accepted_change_digest JOIN observation_query_session_tombstone t ON t.workspace=c.workspace AND t.control_epoch=c.control_epoch AND t.session_id=c.session_id AND t.through_ms>=c.through_ms AND (NOT t.content_only OR c.content_only) AND (NOT c.delete_rollups OR t.delete_rollups) WHERE c.workspace=$1 AND c.control_epoch=$2 AND c.operation_id=$3 AND c.session_id=$4 AND c.sequence=$5 AND c.session_generation=$6)",&[&scope.workspace,&scope.control_epoch,&job.operation_id,&job.session_id,&job.sequence,&job.session_generation]).await?.try_get(0)?;
    if !closed {
        return Err(Error::Conflict);
    }
    Ok(())
}
