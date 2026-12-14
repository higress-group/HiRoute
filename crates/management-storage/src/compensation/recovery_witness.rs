//! A restored outbox job is justified by its original checkpoint local commit,
//! never by relabeling a local outcome into the new epoch or an old Redis ACK.
use super::*;

const VERIFIED: &str = "SELECT c.workspace,c.control_epoch,c.operation_id,c.sequence FROM deletion_compensation c JOIN gateway_deletion_barriers b ON b.workspace_id=c.workspace AND b.control_epoch=c.control_epoch AND b.operation_id=c.operation_id AND b.sequence=c.sequence AND b.session_id=c.session_id AND b.session_generation=c.session_generation JOIN deletion_recovery_job_witness p ON p.workspace=c.workspace AND p.control_epoch=c.control_epoch AND p.operation_id=c.operation_id JOIN deletion_recovery_frontier f ON f.workspace=p.workspace AND f.control_epoch=p.control_epoch JOIN gateway_control_epochs e ON e.workspace_id=f.workspace AND e.control_epoch=f.control_epoch AND e.recovery_id=f.recovery_id JOIN observation_query_delete_job d ON d.workspace=c.workspace AND d.control_epoch=p.local_control_epoch AND d.change_digest=c.accepted_change_digest JOIN observation_query_session_tombstone t ON t.workspace=d.workspace AND t.control_epoch=d.control_epoch AND t.session_id=c.session_id AND t.through_ms>=c.through_ms AND (NOT t.content_only OR c.content_only) AND (NOT c.delete_rollups OR t.delete_rollups) WHERE c.workspace=$1 AND c.control_epoch=$2 AND c.accepted_change_digest='sha256:'||c.operation_id AND p.job_sha256=encode(sha256(convert_to((to_jsonb(c)-'control_epoch'-'barrier_generation')::text,'UTF8')),'hex') AND p.outcome_sha256=encode(sha256(convert_to(to_jsonb(d)::text,'UTF8')),'hex') AND p.tombstone_sha256=encode(sha256(convert_to(to_jsonb(t)::text,'UTF8')),'hex')";

pub(super) async fn guarded(tx: &Transaction<'_>, scope: Scope<'_>) -> Result<bool, Error> {
    let recovery: bool = tx.query_one("SELECT recovery_id IS NOT NULL FROM gateway_control_epochs WHERE workspace_id=$1 AND control_epoch=$2", &[&scope.workspace, &scope.control_epoch]).await?.try_get(0)?;
    if !recovery {
        return Ok(false);
    }
    for table in [
        "deletion_recovery_frontier",
        "deletion_recovery_generation_floor",
        "deletion_recovery_job_witness",
    ] {
        let writable: bool = tx.query_one("SELECT has_table_privilege(current_user,$1,'INSERT,UPDATE,DELETE,TRUNCATE,REFERENCES,TRIGGER')", &[&table]).await?.try_get(0)?;
        if writable {
            return Err(Error::Invalid);
        }
    }
    Ok(true)
}

pub(crate) async fn validate(
    tx: &Transaction<'_>,
    scope: Scope<'_>,
    job: &Job,
) -> Result<(), Error> {
    if !guarded(tx, scope).await? {
        return Err(Error::Conflict);
    }
    recovery::floor(tx, scope, &job.session_id).await?;
    let sql = format!(
        "SELECT EXISTS({VERIFIED} AND c.operation_id=$3 AND c.session_id=$4 AND c.sequence=$5 AND c.session_generation=$6)"
    );
    let closed: bool = tx
        .query_one(
            &sql,
            &[
                &scope.workspace,
                &scope.control_epoch,
                &job.operation_id,
                &job.session_id,
                &job.sequence,
                &job.session_generation,
            ],
        )
        .await?
        .try_get(0)?;
    if !closed {
        return Err(Error::Conflict);
    }
    Ok(())
}

/// The real SyncConfig owner already validated the accepted issued/reset ACK.
/// Keep the update set-based; no query per historical or newly covered job.
pub(crate) async fn acknowledge(
    tx: &Transaction<'_>,
    scope: Scope<'_>,
    replica: &Replica,
    cleared: i64,
) -> Result<(), Error> {
    if !guarded(tx, scope).await? {
        return Ok(());
    }
    let sql = format!(
        "UPDATE deletion_compensation_replica r SET cleared_through=$5 FROM ({VERIFIED}) proof WHERE r.workspace=proof.workspace AND r.control_epoch=proof.control_epoch AND r.operation_id=proof.operation_id AND r.pod_uid=$3 AND r.process_epoch=$4 AND proof.sequence<=$5 AND (r.cleared_through IS NULL OR r.cleared_through<$5)"
    );
    tx.execute(
        &sql,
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
