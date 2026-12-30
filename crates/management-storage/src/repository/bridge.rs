//! Synchronous domain ports execute only on this management-owned async runtime.
use crate::{PgConfig, PgPool};
use hiroute_domain::{PortError, PortErrorCode, PortResult};
use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Condvar, Mutex, atomic::Ordering, mpsc},
    time::{Duration, Instant},
};
use tokio::{sync::mpsc as async_channel, task::JoinSet};

const QUEUED_JOBS: usize = 64;
type JobFuture = Pin<Box<dyn Future<Output = ()> + Send>>;
type Job = Box<dyn FnOnce(PgPool) -> JobFuture + Send>;

pub(super) struct Bridge {
    sender: async_channel::Sender<Job>,
    timeout: Duration,
    schema: String,
    pool: PgPool,
    drain: Arc<Drain>,
}

#[derive(Default)]
struct Drain {
    state: Mutex<(bool, usize)>,
    changed: Condvar,
}
struct Pending(Arc<Drain>);
impl Drop for Pending {
    fn drop(&mut self) {
        let mut state = self
            .0
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.1 -= 1;
        self.0.changed.notify_all();
    }
}

impl Bridge {
    pub(super) fn open(config: PgConfig) -> PortResult<Self> {
        config
            .validate()
            .map_err(|_| unavailable("control.pg.configuration"))?;
        let timeout = Duration::from_millis(config.statement_timeout_ms);
        let startup_timeout = Duration::from_millis(config.acquire_timeout_ms)
            .checked_add(timeout)
            .ok_or_else(|| unavailable("control.pg.deadline"))?;
        let schema = config.schema.clone();
        let maximum_active = config.pool_max_size;
        let (sender, mut receiver) = async_channel::channel::<Job>(QUEUED_JOBS);
        let (started, ready) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("hiroute-management-pg".into())
            .spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                else {
                    let _ = started.send(Err(unavailable("control.pg.runtime")));
                    return;
                };
                runtime.block_on(async move {
                    let pool = match PgPool::open(config).await {
                        Ok(pool) => pool,
                        Err(_) => {
                            let _ = started.send(Err(unavailable("control.pg.connect")));
                            return;
                        }
                    };
                    if pool
                        .check_rollback(crate::migration::CURRENT_CONTROL_VERSION)
                        .await
                        .is_err()
                    {
                        let _ = started.send(Err(unavailable("control.pg.readiness")));
                        return;
                    }
                    if started.send(Ok(pool.clone())).is_err() {
                        return;
                    }
                    let mut active = JoinSet::new();
                    loop {
                        if active.len() >= maximum_active {
                            active.join_next().await;
                            continue;
                        }
                        tokio::select! {
                            job=receiver.recv()=>match job {
                                Some(job)=>{active.spawn(job(pool.clone()));}
                                None=>break,
                            },
                            _=active.join_next(),if !active.is_empty()=>{},
                        }
                    }
                    while active.join_next().await.is_some() {}
                    pool.close();
                });
            })
            .map_err(|_| unavailable("control.pg.runtime"))?;
        let pool = ready
            .recv_timeout(startup_timeout)
            .map_err(|_| unavailable("control.pg.startup_timeout"))??;
        Ok(Self {
            sender,
            timeout,
            schema,
            pool,
            drain: Arc::default(),
        })
    }

    pub(super) fn backup_participant(&self) -> PortResult<crate::backup_gate::BackupParticipant> {
        self.pool.enable_backup_admission();
        crate::backup_gate::BackupParticipant::start(
            (*self.pool.config).clone(),
            self.pool.backup_frozen.clone(),
        )
        .map_err(|_| {
            self.pool.backup_frozen.store(true, Ordering::Release);
            unavailable("control.pg.backup_admission")
        })
    }

    pub(super) fn close_and_drain(&self, timeout: Duration) -> PortResult<()> {
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or_else(|| unavailable("control.pg.backup_deadline"))?;
        let mut state = self
            .drain
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.0 = true;
        while state.1 != 0 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(unavailable("control.pg.backup_drain_pending"));
            }
            let waited = self
                .drain
                .changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(|error| error.into_inner());
            state = waited.0;
        }
        // Closing idle and subsequently returned backends releases their T16
        // shared locks only when PostgreSQL has finished unknown commit cleanup.
        self.pool.close();
        Ok(())
    }

    pub(super) fn pool_metrics(&self) -> crate::PgPoolMetrics {
        self.pool.metrics()
    }

    pub(super) fn schema(&self) -> &str {
        &self.schema
    }

    pub(super) fn run<T, F, Fut>(&self, execute: F) -> PortResult<T>
    where
        T: Send + 'static,
        F: FnOnce(PgPool) -> Fut + Send + 'static,
        Fut: Future<Output = PortResult<T>> + Send + 'static,
    {
        let pending = {
            let mut state = self
                .drain
                .state
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if state.0 {
                return Err(unavailable("control.pg.backup_frozen"));
            }
            state.1 += 1;
            Pending(self.drain.clone())
        };
        let deadline = Instant::now()
            .checked_add(self.timeout)
            .ok_or_else(|| unavailable("control.pg.deadline"))?;
        let (send, receive) = mpsc::sync_channel(1);
        let job: Job = Box::new(move |pool| {
            Box::pin(async move {
                let _pending = pending;
                if Instant::now() >= deadline {
                    let _ = send.send(Err(unavailable("control.pg.queued_deadline")));
                    return;
                }
                let result = tokio::time::timeout_at(deadline.into(), execute(pool))
                    .await
                    .unwrap_or_else(|_| Err(unavailable("control.pg.operation_timeout")));
                // A caller deadline cannot prove whether COMMIT reached PostgreSQL.
                // Never replay a mutation here; domain operation IDs reconcile it.
                let _ = send.send(result);
            })
        });
        self.sender
            .try_send(job)
            .map_err(|_| unavailable("control.pg.queue_unavailable"))?;
        receive
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|_| unavailable("control.pg.operation_unknown"))?
    }
}

pub(super) fn unavailable(context: &'static str) -> PortError {
    PortError::new(PortErrorCode::Unavailable, context)
}
