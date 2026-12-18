use super::{Error, Replica, Scope};
use hiroute_control_protocol::v1::DeletionCursor;
use tokio_postgres::{Row, Transaction};

/// Immutable identity carried from a durable row to a scoped T33 invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Job {
    pub workspace: String,
    pub control_epoch: String,
    pub operation_id: String,
    pub session_id: String,
    pub sequence: i64,
    pub session_generation: i64,
}

impl Job {
    fn read(row: &Row) -> Result<Self, Error> {
        Ok(Self {
            workspace: row.try_get("workspace")?,
            control_epoch: row.try_get("control_epoch")?,
            operation_id: row.try_get("operation_id")?,
            session_id: row.try_get("session_id")?,
            sequence: row.try_get("sequence")?,
            session_generation: row.try_get("session_generation")?,
        })
    }
}

#[derive(Debug)]
pub struct Progress {
    pub job: Job,
    pub barrier_generation: Option<String>,
    pub replicas_pending: i64,
}

/// Read the committed operation and its separate shared/replica completion points.
pub async fn progress(
    tx: &Transaction<'_>,
    scope: Scope<'_>,
    operation_id: &str,
) -> Result<Option<Progress>, Error> {
    scope.validate()?;
    let row = tx.query_opt(
        "SELECT c.*, (SELECT count(*) FROM deletion_compensation_replica r
             WHERE (r.workspace,r.control_epoch,r.operation_id)=(c.workspace,c.control_epoch,c.operation_id)
               AND r.cleared_through IS NULL) AS replicas_pending
         FROM deletion_compensation c WHERE workspace=$1 AND control_epoch=$2 AND operation_id=$3",
        &[&scope.workspace, &scope.control_epoch, &operation_id],
    ).await?;
    row.map(|row| {
        Ok(Progress {
            job: Job::read(&row)?,
            barrier_generation: row.try_get("barrier_generation")?,
            replicas_pending: row.try_get("replicas_pending")?,
        })
    })
    .transpose()
}

/// Page unfinished jobs after a cursor. Start each retry sweep at zero, including
/// after restart. Concurrent readers may dispatch the same idempotent T33 operation.
pub async fn pending_shared(
    tx: &Transaction<'_>,
    scope: Scope<'_>,
    after: i64,
    limit: i32,
) -> Result<Vec<Job>, Error> {
    scope.validate()?;
    if after < 0 || limit <= 0 {
        return Err(Error::Invalid);
    }
    tx.query(
        "SELECT workspace,control_epoch,operation_id,session_id,sequence,session_generation
         FROM deletion_compensation WHERE workspace=$1 AND control_epoch=$2
           AND barrier_generation IS NULL AND sequence>$3 ORDER BY sequence LIMIT $4::int",
        &[&scope.workspace, &scope.control_epoch, &after, &limit],
    )
    .await?
    .iter()
    .map(Job::read)
    .collect()
}

/// Call only with a successful T33 receipt from invalidating this exact job.
/// T33 may return an existing barrier generation when replaying or merging aliases.
/// An ambiguous timeout leaves the row pending for the next sweep.
pub async fn confirm_shared(
    tx: &Transaction<'_>,
    scope: Scope<'_>,
    job: &Job,
    barrier_generation: &str,
) -> Result<(), Error> {
    scope.check(&job.workspace, &job.control_epoch)?;
    if barrier_generation.is_empty() || barrier_generation.len() > 128 {
        return Err(Error::Invalid);
    }
    let matched = tx
        .execute(
            "UPDATE deletion_compensation SET barrier_generation=$7
         WHERE workspace=$1 AND control_epoch=$2 AND operation_id=$3 AND session_id=$4
           AND sequence=$5 AND session_generation=$6
           AND (barrier_generation IS NULL OR barrier_generation=$7)",
            &[
                &scope.workspace,
                &scope.control_epoch,
                &job.operation_id,
                &job.session_id,
                &job.sequence,
                &job.session_generation,
                &barrier_generation,
            ],
        )
        .await?;
    if matched == 0 {
        return Err(Error::Conflict);
    }
    Ok(())
}

/// Record an authenticated process's *cleared* watermark, including a retry.
/// The serving sync owner verifies it issued this cursor to this process. An
/// absent ACK remains pending across timeouts, restarts, and Pod UID reuse.
pub async fn acknowledge(
    tx: &Transaction<'_>,
    scope: Scope<'_>,
    job: &Job,
    replica: &Replica,
    cursor: &DeletionCursor,
) -> Result<(), Error> {
    scope.check(&job.workspace, &job.control_epoch)?;
    scope.check(&job.workspace, &cursor.control_epoch)?;
    let cleared = i64::try_from(cursor.sequence).map_err(|_| Error::Invalid)?;
    if cleared < job.sequence {
        return Err(Error::Invalid);
    }
    let matched = tx.execute(
        "UPDATE deletion_compensation_replica r SET cleared_through=greatest(r.cleared_through,$9)
         FROM deletion_compensation c JOIN deletion_compensation_head h USING (workspace,control_epoch)
         WHERE (r.workspace,r.control_epoch,r.operation_id)=(c.workspace,c.control_epoch,c.operation_id)
           AND c.workspace=$1 AND c.control_epoch=$2 AND c.operation_id=$3 AND c.session_id=$4
           AND c.sequence=$5 AND c.session_generation=$6
           AND r.pod_uid=$7 AND r.process_epoch=$8 AND $9<=h.sequence",
        &[&scope.workspace, &scope.control_epoch, &job.operation_id, &job.session_id, &job.sequence,
          &job.session_generation, &replica.pod_uid, &replica.process_epoch, &cleared],
    ).await?;
    if matched == 0 {
        return Err(Error::Conflict);
    }
    Ok(())
}
