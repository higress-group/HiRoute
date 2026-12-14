//! Management-side session deletion outbox. The owner authenticates the workspace,
//! pins the serving control epoch for the transaction, and authorizes the deletion
//! before calling this module (including on replay). Recovery fences old consumers
//! before opening a restored epoch. Redis calls belong after the outer commit.
pub(crate) mod production;
mod progress;
pub(crate) mod recovery;
mod recovery_witness;
#[cfg(test)]
mod tests;
pub use progress::{Job, Progress, acknowledge, confirm_shared, pending_shared, progress};

use hiroute_domain::{CanonicalDigest, DeletionDataClass, SessionDeletionSpecV1};
use serde::Deserialize;
use tokio_postgres::{Client, Transaction, error::SqlState};

/// Run explicitly in a migration transaction with the management schema selected.
pub const SCHEMA: &str = include_str!("schema.sql");

/// From management's trusted serving context, independently of the deletion or ACK.
#[derive(Clone, Copy)]
pub struct Scope<'a> {
    pub workspace: &'a str,
    pub control_epoch: &'a str,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperationScope {
    pub control_epoch: String,
    pub operation_id: String,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Deletion {
    pub scope: OperationScope,
    pub spec: SessionDeletionSpecV1,
    pub through_ms: i64,
    pub accepted_change_digest: CanonicalDigest,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Replica {
    pub pod_uid: String,
    pub process_epoch: String,
}

#[derive(Debug, Eq, PartialEq)]
pub struct Recorded {
    pub sequence: i64,
    pub session_generation: i64,
    pub replayed: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("deletion belongs to a different workspace or control epoch")]
    WrongScope,
    #[error("deletion serving epoch is not ready")]
    RecoveryPending,
    #[error("invalid deletion compensation input")]
    Invalid,
    #[error("deletion identity conflicts with the durable record")]
    Conflict,
    #[error("concurrent transaction conflict; retry the same operation")]
    RetryTransaction,
    #[error(transparent)]
    Storage(#[from] crate::PgError),
}

impl From<tokio_postgres::Error> for Error {
    fn from(error: tokio_postgres::Error) -> Self {
        match error.code() {
            Some(&SqlState::T_R_SERIALIZATION_FAILURE | &SqlState::T_R_DEADLOCK_DETECTED) => {
                Self::RetryTransaction
            }
            _ => Self::Storage(crate::PgError::database(error)),
        }
    }
}

impl Scope<'_> {
    fn validate(self) -> Result<(), Error> {
        if self.workspace.is_empty() || self.control_epoch.is_empty() {
            return Err(Error::WrongScope);
        }
        Ok(())
    }

    fn check(self, workspace: &str, epoch: &str) -> Result<(), Error> {
        self.validate()?;
        if self.workspace != workspace || self.control_epoch != epoch {
            return Err(Error::WrongScope);
        }
        Ok(())
    }
}

fn hex_digest(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl Deletion {
    fn validate(&self, active: Scope<'_>) -> Result<(), Error> {
        active.check(self.spec.workspace_id.as_str(), &self.scope.control_epoch)?;
        if self.through_ms < 0
            || hiroute_domain::SessionId::parse(self.spec.session_id.as_str()).is_err()
            || hiroute_domain::WorkspaceId::parse(self.spec.workspace_id.as_str()).is_err()
            || !hex_digest(&self.scope.operation_id)
            || !self
                .accepted_change_digest
                .as_str()
                .strip_prefix("sha256:")
                .is_some_and(hex_digest)
        {
            return Err(Error::Invalid);
        }
        Ok(())
    }

    fn matches_record(
        &self,
        session: &str,
        content_only: bool,
        delete_rollups: bool,
        through_ms: i64,
        digest: &str,
    ) -> bool {
        self.spec.session_id.as_str() == session
            && (self.spec.data_class == DeletionDataClass::ContentOnly) == content_only
            && self.spec.delete_rollups == delete_rollups
            && self.through_ms == through_ms
            && self.accepted_change_digest.as_str() == digest
    }
}

/// The callback checks the accepted T95 preview, deletes the local data, writes
/// its tombstones and supplies the complete affected process set under the same
/// transaction. An empty set asserts there were zero affected mirrors. Failure
/// to establish membership must return an error. Exact replay skips the callback.
///
/// Takes an idle management connection. The callback uses the actual top-level
/// transaction so its tombstone and this record carry the same committing xid.
/// Returns local success only after commit. A lost reply can be retried by ID.
pub async fn apply<E: From<Error>>(
    client: &mut Client,
    active: Scope<'_>,
    deletion: &Deletion,
    delete_local: impl AsyncFnOnce(&Transaction<'_>) -> Result<Vec<Replica>, E>,
) -> Result<Recorded, E> {
    deletion.validate(active)?;
    let tx = client.transaction().await.map_err(Error::from)?;
    tx.batch_execute("SET LOCAL synchronous_commit = on")
        .await
        .map_err(Error::from)?;
    let (sequence, existing) = lock_operation(&tx, active, deletion).await?;
    let recorded = if let Some(existing) = existing {
        existing
    } else {
        let replicas = delete_local(&tx).await?;
        record(&tx, active, deletion, sequence, &replicas).await?
    };
    tx.commit().await.map_err(Error::from)?;
    Ok(recorded)
}

pub(crate) async fn lock_operation(
    tx: &Transaction<'_>,
    scope: Scope<'_>,
    deletion: &Deletion,
) -> Result<(i64, Option<Recorded>), Error> {
    deletion.validate(scope)?;
    // Hold this row through the outer commit so readers can never advance a
    // cursor past a lower, still uncommitted deletion in the same scope.
    tx.execute(
        "INSERT INTO deletion_compensation_head (workspace, control_epoch, sequence)
         VALUES ($1, $2, 0) ON CONFLICT DO NOTHING",
        &[&scope.workspace, &scope.control_epoch],
    )
    .await?;
    let head = tx
        .query_one(
            "SELECT sequence FROM deletion_compensation_head
         WHERE workspace=$1 AND control_epoch=$2 FOR UPDATE",
            &[&scope.workspace, &scope.control_epoch],
        )
        .await?
        .try_get(0)?;
    let row = tx
        .query_opt(
            "SELECT sequence, session_generation, session_id, content_only, delete_rollups,
                    through_ms, accepted_change_digest
             FROM deletion_compensation WHERE workspace=$1 AND control_epoch=$2 AND operation_id=$3",
            &[&scope.workspace, &scope.control_epoch, &deletion.scope.operation_id],
        )
        .await?;
    let Some(row) = row else {
        return Ok((head, None));
    };
    if !deletion.matches_record(
        row.try_get("session_id")?,
        row.try_get("content_only")?,
        row.try_get("delete_rollups")?,
        row.try_get("through_ms")?,
        row.try_get("accepted_change_digest")?,
    ) {
        return Err(Error::Conflict);
    }
    Ok((
        head,
        Some(Recorded {
            sequence: row.try_get(0)?,
            session_generation: row.try_get(1)?,
            replayed: true,
        }),
    ))
}

async fn record(
    tx: &Transaction<'_>,
    scope: Scope<'_>,
    deletion: &Deletion,
    head: i64,
    replicas: &[Replica],
) -> Result<Recorded, Error> {
    let sequence = head.checked_add(1).ok_or(Error::Invalid)?;
    record_at(tx, scope, deletion, sequence, None, replicas).await
}

pub(crate) async fn record_at(
    tx: &Transaction<'_>,
    scope: Scope<'_>,
    deletion: &Deletion,
    sequence: i64,
    generation: Option<i64>,
    replicas: &[Replica],
) -> Result<Recorded, Error> {
    deletion.validate(scope)?;
    if sequence <= 0 {
        return Err(Error::Invalid);
    }
    let op = &deletion.scope.operation_id;
    let session = deletion.spec.session_id.as_str();
    let row = tx
        .query_one(
            "INSERT INTO deletion_compensation
           (workspace, control_epoch, operation_id, session_id, content_only, delete_rollups,
            through_ms, accepted_change_digest, sequence, session_generation)
         SELECT $1,$2,$3,$4,$5,$6,$7,$8,$9,COALESCE($10::bigint,COALESCE(max(session_generation),0)+1)
           FROM deletion_compensation WHERE workspace=$1 AND control_epoch=$2 AND session_id=$4
         HAVING $10::bigint IS NULL OR $10>COALESCE(max(session_generation),0)
         RETURNING session_generation",
            &[
                &scope.workspace,
                &scope.control_epoch,
                op,
                &session,
                &(deletion.spec.data_class == DeletionDataClass::ContentOnly),
                &deletion.spec.delete_rollups,
                &deletion.through_ms,
                &deletion.accepted_change_digest.as_str(),
                &sequence,
                &generation,
            ],
        )
        .await?;
    if replicas
        .iter()
        .any(|r| r.pod_uid.is_empty() || r.process_epoch.is_empty())
    {
        return Err(Error::Invalid);
    }
    let (pods, processes): (Vec<_>, Vec<_>) = replicas
        .iter()
        .map(|r| (r.pod_uid.as_str(), r.process_epoch.as_str()))
        .unzip();
    tx.execute(
        "INSERT INTO deletion_compensation_replica
             (workspace, control_epoch, operation_id, pod_uid, process_epoch)
             SELECT $1,$2,$3,pod,process FROM unnest($4::text[], $5::text[]) AS r(pod,process)
             ON CONFLICT DO NOTHING",
        &[
            &scope.workspace,
            &scope.control_epoch,
            op,
            &pods,
            &processes,
        ],
    )
    .await?;
    let advanced=tx.execute(
        "UPDATE deletion_compensation_head SET sequence=$3 WHERE workspace=$1 AND control_epoch=$2 AND sequence<$3",
        &[&scope.workspace, &scope.control_epoch, &sequence],
    ).await?;
    if advanced != 1 {
        return Err(Error::Conflict);
    }
    Ok(Recorded {
        sequence,
        session_generation: row.try_get(0)?,
        replayed: false,
    })
}
