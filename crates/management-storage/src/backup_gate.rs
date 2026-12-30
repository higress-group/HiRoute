//! Production cut admission. A missing or disconnected boot is never a drained one.
use crate::{PgConfig, PgError, PgPool, migration::MIGRATION_LOCK};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::JoinHandle,
    time::Duration,
};
use tokio::{sync::mpsc as async_mpsc, time::timeout};

type DrainReply = mpsc::SyncSender<Result<(), PgError>>;

// Shared with scripts/management-backup-cut.py. Short-lived registration and
// freeze exclusion, independent of the T16 lifetime lock held during drain.
const REGISTRATION_LOCK: i64 = MIGRATION_LOCK + 1;

pub struct BackupParticipant {
    freeze: Arc<AtomicBool>,
    finish: async_mpsc::UnboundedSender<DrainReply>,
    worker: Option<JoinHandle<()>>,
    reply: Option<mpsc::Receiver<Result<(), PgError>>>,
    outcome: Option<Result<(), PgError>>,
}

impl BackupParticipant {
    pub(crate) fn start(config: PgConfig, freeze: Arc<AtomicBool>) -> Result<Self, PgError> {
        let timeout = Duration::from_millis(
            config
                .connect_timeout_ms
                .checked_add(config.acquire_timeout_ms)
                .and_then(|value| value.checked_add(config.statement_timeout_ms))
                .ok_or(PgError::Configuration)?,
        );
        let observed = freeze.clone();
        // A successful rendezvous transfers the boot to its startup owner.
        // An expired startup caller cannot leave a buffered success unread.
        let (ready, started) = mpsc::sync_channel(0);
        let (finish, commands) = async_mpsc::unbounded_channel();
        let worker = std::thread::Builder::new()
            .name("hiroute-backup-participant".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(_) => {
                        let _ = ready.send(Err(PgError::Connection));
                        return;
                    }
                };
                runtime.block_on(participate(config, observed, ready, commands));
            })
            .map_err(|_| PgError::Connection)?;
        started
            .recv_timeout(timeout)
            .map_err(|_| PgError::AcquireTimeout)??;
        Ok(Self {
            freeze,
            finish,
            worker: Some(worker),
            reply: None,
            outcome: None,
        })
    }

    pub fn freeze_requested(&self) -> bool {
        self.freeze.load(Ordering::Acquire)
    }

    /// Call only after transports joined, background writers stopped and queued
    /// repository work drained. A failed acknowledgement keeps this boot fenced.
    pub fn finish_drained(&mut self, timeout: Duration) -> Result<(), PgError> {
        if let Some(result) = self.outcome {
            return result;
        }
        if self.reply.is_none() {
            let (reply, done) = mpsc::sync_channel(1);
            self.finish.send(reply).map_err(|_| PgError::Connection)?;
            self.reply = Some(done);
        }
        let result =
            self.reply
                .as_ref()
                .unwrap()
                .recv_timeout(timeout)
                .map_err(|error| match error {
                    mpsc::RecvTimeoutError::Timeout => PgError::AcquireTimeout,
                    mpsc::RecvTimeoutError::Disconnected => PgError::Connection,
                })?;
        self.reply.take();
        let result = if self
            .worker
            .take()
            .is_some_and(|worker| worker.join().is_err())
        {
            Err(PgError::Connection)
        } else {
            result
        };
        self.outcome = Some(result);
        result
    }
}

async fn participate(
    config: PgConfig,
    observed: Arc<AtomicBool>,
    ready: mpsc::SyncSender<Result<(), PgError>>,
    mut commands: async_mpsc::UnboundedReceiver<DrainReply>,
) {
    let pool = match PgPool::open(config).await {
        Ok(pool) => pool,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    let mut session = match pool.raw_get().await {
        Ok(session) => session,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    let schema = &pool.config.schema;
    let mut random = [0u8; 32];
    if getrandom::fill(&mut random).is_err() {
        let _ = ready.send(Err(PgError::Connection));
        return;
    }
    let boot = random
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let registration = async {
        session.query_one("SELECT pg_advisory_lock_shared($1)", &[&MIGRATION_LOCK])
            .await.map_err(PgError::database)?;
        let gate = format!("\"{schema}\".management_backup_gate");
        let privileges = session.query_one(
            "SELECT has_table_privilege($1,'INSERT') OR has_table_privilege($1,'UPDATE') OR has_table_privilege($1,'DELETE') OR has_table_privilege($1,'TRUNCATE')",
            &[&gate],
        ).await.map_err(PgError::database)?;
        if privileges.get::<_, bool>(0) { return Err(PgError::Permission); }
        let check=session.build_transaction().read_only(true).start().await.map_err(PgError::database)?;
        admit_schema(&check,schema).await?;
        check.commit().await.map_err(PgError::database)?;
        let register = session.build_transaction()
            .isolation_level(tokio_postgres::IsolationLevel::ReadCommitted)
            .start().await.map_err(PgError::database)?;
        register.query_one("SELECT pg_advisory_xact_lock_shared($1)", &[&REGISTRATION_LOCK])
            .await.map_err(PgError::database)?;
        if commands.is_closed() {
            return Err(PgError::AcquireTimeout);
        }
        let row = register.query_opt(
            &format!("INSERT INTO \"{schema}\".management_backup_participant(boot_id,backend_pid) SELECT $1,pg_backend_pid() FROM \"{schema}\".management_backup_gate WHERE singleton AND freeze_id IS NULL AND previous_connection_limit IS NULL RETURNING boot_id"),
            &[&boot],
        ).await.map_err(PgError::database)?;
        row.ok_or(PgError::Permission)?;
        register.commit().await.map_err(PgError::database)
    }.await;
    if let Err(error) = registration {
        let _ = ready.send(Err(error));
        return;
    }
    if ready.send(Ok(())).is_err() {
        // No startup work could have used this boot before the handoff. The
        // same backend can finish it, provided PostgreSQL confirms the update.
        let _ = record_drained(&session, schema, &boot).await;
        return;
    }
    let mut failed = false;
    loop {
        // Leave the connection task runnable between polls on this runtime.
        match timeout(Duration::from_millis(250), commands.recv()).await {
            Ok(Some(reply)) => {
                let result = if failed {
                    Err(PgError::Connection)
                } else {
                    record_drained(&session, schema, &boot).await
                };
                let _ = reply.send(result);
                break;
            }
            Ok(None) => break,
            Err(_) => {
                if !failed {
                    match session.query_one(
                        &format!("SELECT freeze_id IS NOT NULL OR previous_connection_limit IS NOT NULL FROM \"{schema}\".management_backup_gate WHERE singleton"), &[],
                    ).await {
                        Ok(row) => { if row.get::<_, bool>(0) { observed.store(true, Ordering::Release); } }
                        Err(_) => { failed = true; observed.store(true, Ordering::Release); }
                    }
                }
            }
        }
    }
    observed.store(true, Ordering::Release);
    // No successful receipt is invented on Drop, connection loss or timeout.
    drop(crate::PgSession::take(session));
    pool.close();
}

async fn record_drained(
    session: &crate::PgSession,
    schema: &str,
    boot: &str,
) -> Result<(), PgError> {
    let count = session.execute(
        &format!("UPDATE \"{schema}\".management_backup_participant SET drained=true,drained_at=clock_timestamp(),drained_freeze_id=(SELECT freeze_id FROM \"{schema}\".management_backup_gate WHERE singleton) WHERE boot_id=$1 AND backend_pid=pg_backend_pid() AND NOT drained"),
        &[&boot],
    ).await.map_err(PgError::database)?;
    if count == 1 {
        Ok(())
    } else {
        Err(PgError::Permission)
    }
}

pub(crate) async fn hold_runtime_lock(
    session: &tokio_postgres::Client,
) -> Result<(), tokio_postgres::Error> {
    // Every checked-out production backend holds T16's shared session lock until
    // pool closure. The operator cannot win exclusive cut ownership before any
    // unknown COMMIT/backend cleanup has actually completed.
    session.batch_execute(&format!("DO $gate$ BEGIN IF current_setting('hiroute.backup_runtime_lock',true) IS DISTINCT FROM 'held' THEN PERFORM pg_advisory_lock_shared({MIGRATION_LOCK}); PERFORM set_config('hiroute.backup_runtime_lock','held',false); END IF; END $gate$;")).await
}

pub(crate) async fn require_open(session: &crate::PgSession, schema: &str) -> Result<(), PgError> {
    require_open_with_lock(session, schema, true).await
}

pub(crate) async fn require_open_with_lock(
    session: &crate::PgSession,
    schema: &str,
    needs_lock: bool,
) -> Result<(), PgError> {
    if needs_lock {
        hold_runtime_lock(session)
            .await
            .map_err(PgError::database)?;
    }
    let stmt = session
        .prepare_cached(&format!(
            "SELECT freeze_id IS NULL AND previous_connection_limit IS NULL FROM \"{schema}\".management_backup_gate WHERE singleton"
        ))
        .await
        .map_err(PgError::database)?;
    let row = session
        .query_opt(&stmt, &[])
        .await
        .map_err(PgError::database)?;
    if row.is_some_and(|row| row.get::<_, bool>(0)) {
        Ok(())
    } else {
        Err(PgError::Permission)
    }
}

pub(crate) async fn admit_schema(
    tx: &deadpool_postgres::Transaction<'_>,
    schema: &str,
) -> Result<(), PgError> {
    let objects=tx.query("SELECT c.relname,c.relkind='r' FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname=$1 AND c.relname IN ('management_backup_gate','management_backup_participant') ORDER BY c.relname",&[&schema]).await.map_err(PgError::database)?;
    if objects.is_empty() {
        return Ok(());
    }
    if objects.len() != 2 || objects.iter().any(|row| !row.get::<_, bool>(1)) {
        return Err(PgError::Schema);
    }
    let expected = [
        (
            "management_backup_gate",
            vec![
                ("singleton", "boolean", true),
                ("freeze_id", "text", false),
                ("previous_connection_limit", "integer", false),
            ],
        ),
        (
            "management_backup_participant",
            vec![
                ("boot_id", "text", true),
                ("backend_pid", "integer", true),
                ("joined_at", "timestamp with time zone", true),
                ("drained", "boolean", true),
                ("drained_at", "timestamp with time zone", false),
                ("drained_freeze_id", "text", false),
            ],
        ),
    ];
    for (table, columns) in expected {
        let rows=tx.query("SELECT a.attname,format_type(a.atttypid,a.atttypmod),a.attnotnull FROM pg_attribute a JOIN pg_class c ON c.oid=a.attrelid JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname=$1 AND c.relname=$2 AND a.attnum>0 AND NOT a.attisdropped ORDER BY a.attnum",&[&schema,&table]).await.map_err(PgError::database)?;
        if rows.len() != columns.len()
            || rows
                .iter()
                .zip(columns)
                .any(|(row, (name, kind, required))| {
                    row.get::<_, String>(0) != name
                        || row.get::<_, String>(1) != kind
                        || row.get::<_, bool>(2) != required
                })
        {
            return Err(PgError::Schema);
        }
        let primary:bool=tx.query_one("SELECT EXISTS(SELECT 1 FROM pg_index i JOIN pg_class c ON c.oid=i.indrelid JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname=$1 AND c.relname=$2 AND i.indisprimary AND i.indkey::text='1')",&[&schema,&table]).await.map_err(PgError::database)?.get(0);
        if !primary {
            return Err(PgError::Schema);
        }
    }
    let gates=tx.query(&format!("SELECT singleton,freeze_id,previous_connection_limit FROM \"{schema}\".management_backup_gate LIMIT 2"),&[]).await.map_err(PgError::database)?;
    if gates.len() != 1 || !gates[0].get::<_, bool>(0) {
        return Err(PgError::Schema);
    }
    let freeze: Option<String> = gates[0].get(1);
    let previous: Option<i32> = gates[0].get(2);
    if freeze.is_some() != previous.is_some() || previous.is_some_and(|value| value < -1) {
        return Err(PgError::Schema);
    }
    if freeze.as_ref().is_some_and(|value| {
        !(16..=128).contains(&value.len())
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    }) {
        return Err(PgError::Schema);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drain_requires_a_reply_before_the_deadline() {
        let (finish, mut commands) = async_mpsc::unbounded_channel();
        let mut participant = BackupParticipant {
            freeze: Arc::new(AtomicBool::new(false)),
            finish,
            worker: None,
            reply: None,
            outcome: None,
        };

        assert_eq!(
            participant.finish_drained(Duration::ZERO),
            Err(PgError::AcquireTimeout)
        );
        drop(commands.try_recv().unwrap());
        drop(commands);
        assert_eq!(
            participant.finish_drained(Duration::ZERO),
            Err(PgError::Connection)
        );
    }

    #[test]
    fn retry_can_collect_the_same_explicit_drain_reply() {
        let (finish, mut commands) = async_mpsc::unbounded_channel();
        let mut participant = BackupParticipant {
            freeze: Arc::new(AtomicBool::new(false)),
            finish,
            worker: None,
            reply: None,
            outcome: None,
        };
        assert_eq!(
            participant.finish_drained(Duration::ZERO),
            Err(PgError::AcquireTimeout)
        );
        assert_eq!(
            participant.finish_drained(Duration::ZERO),
            Err(PgError::AcquireTimeout)
        );
        commands.try_recv().unwrap().send(Ok(())).unwrap();
        assert_eq!(participant.finish_drained(Duration::ZERO), Ok(()));
        assert!(commands.try_recv().is_err());
    }
}
