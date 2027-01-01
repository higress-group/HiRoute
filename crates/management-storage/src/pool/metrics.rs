//! One set of counters per physical pool, shared by all its clones.
use super::{PgError, PgPool};
use serde::Serialize;
use std::{
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[derive(Default)]
pub(super) struct Counters {
    completed: AtomicU64,
    elapsed_us: AtomicU64,
    max_elapsed_us: AtomicU64,
    failures: AtomicU64,
    timeouts: AtomicU64,
    last_failure: Mutex<Option<Failure>>,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct Failure {
    pub at_unix_ms: u64,
    pub phase: &'static str,
    pub error: PgError,
    pub elapsed_us: u64,
    pub size: usize,
    pub available: usize,
    pub waiting: usize,
}

#[derive(Debug, Serialize)]
pub struct PgPoolMetrics {
    pub max_size: usize,
    pub size: usize,
    pub available: usize,
    pub waiting: usize,
    pub acquire_timeout_ms: u64,
    pub connect_timeout_ms: u64,
    pub completed: u64,
    pub elapsed_us: u64,
    pub max_elapsed_us: u64,
    pub failures: u64,
    pub timeouts: u64,
    pub last_failure: Option<Failure>,
}

impl PgPool {
    /// Approximate, like deadpool's status. Never acquires a database connection.
    pub fn metrics(&self) -> PgPoolMetrics {
        let pool = self.status();
        let c = &self.counters;
        PgPoolMetrics {
            max_size: pool.max_size,
            size: pool.size,
            available: pool.available,
            waiting: pool.waiting,
            acquire_timeout_ms: self.config.acquire_timeout_ms,
            connect_timeout_ms: self.config.connect_timeout_ms,
            completed: c.completed.load(Relaxed),
            elapsed_us: c.elapsed_us.load(Relaxed),
            max_elapsed_us: c.max_elapsed_us.load(Relaxed),
            failures: c.failures.load(Relaxed),
            timeouts: c.timeouts.load(Relaxed),
            last_failure: *c.last_failure.lock().unwrap_or_else(|e| e.into_inner()),
        }
    }

    pub(super) fn observe_checkout(
        &self,
        elapsed: Duration,
        failure: Option<(&'static str, PgError)>,
    ) {
        let c = &self.counters;
        let elapsed_us = elapsed.as_micros().min(u64::MAX as u128) as u64;
        c.completed.fetch_add(1, Relaxed);
        c.elapsed_us.fetch_add(elapsed_us, Relaxed);
        c.max_elapsed_us.fetch_max(elapsed_us, Relaxed);
        if let Some((phase, error)) = failure {
            c.failures.fetch_add(1, Relaxed);
            if error == PgError::AcquireTimeout {
                c.timeouts.fetch_add(1, Relaxed);
            }
            let pool = self.status();
            *c.last_failure.lock().unwrap_or_else(|e| e.into_inner()) = Some(Failure {
                at_unix_ms: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64,
                phase,
                error,
                elapsed_us,
                size: pool.size,
                available: pool.available,
                waiting: pool.waiting,
            });
        }
    }
}
