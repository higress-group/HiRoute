use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};
use std::time::Instant;

use super::connection::{Connection, sdk_error};
use super::{RedisError, RedisErrorCode, RedisScript, SharedRedis};
use crate::ports::{ExecutionScope, ScopeError};

const QUEUED: u8 = 0;
const SUBMITTED: u8 = 1;
const CANCELLED: u8 = 2;

#[derive(Default)]
pub(super) struct Submission(AtomicU8);

impl Submission {
    pub(super) fn begin(&self) -> bool {
        self.0
            .compare_exchange(QUEUED, SUBMITTED, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    pub(super) fn proven_unexecuted(&self) {
        let _ = self
            .0
            .compare_exchange(SUBMITTED, QUEUED, Ordering::AcqRel, Ordering::Acquire);
    }

    pub(super) fn possible(&self) -> bool {
        self.0.load(Ordering::Acquire) == SUBMITTED
    }

    /// Either prevent a queued submission or conservatively retain an already issued one.
    pub(super) fn cancel(&self) -> bool {
        matches!(
            self.0
                .compare_exchange(QUEUED, CANCELLED, Ordering::AcqRel, Ordering::Acquire),
            Err(SUBMITTED)
        )
    }
}

impl SharedRedis {
    pub(super) async fn execute<F>(
        self: &Arc<Self>,
        build: F,
        script: Option<RedisScript>,
        probe: bool,
        scope: &ExecutionScope,
    ) -> Result<redis::Value, RedisError>
    where
        F: FnOnce() -> redis::Cmd,
    {
        scope
            .ensure_active()
            .map_err(|error| scope_error(error, false))?;
        let permit = self.permits.clone().try_acquire_owned().map_err(|_| {
            let error = RedisError::new(RedisErrorCode::Busy, false);
            self.failure(error);
            error
        })?;
        let command = build();
        let allowance = if probe {
            self.config.connection_timeout + self.config.operation_timeout
        } else {
            self.config.operation_timeout
        };
        let deadline = Instant::now()
            .checked_add(allowance)
            .unwrap_or(scope.deadline())
            .min(scope.deadline());
        let submitted = Arc::new(Submission::default());
        let worker_submitted = submitted.clone();
        let client = self.clone();
        let worker_scope = scope.clone();
        // A cancelled caller drops only this join handle. The bounded worker retains its permit
        // until the SDK drains the reply or its deadline invalidates the connection.
        let worker = tokio::spawn(async move {
            let _permit = permit;
            let connection = match client.connect(&worker_scope, deadline).await {
                Ok(connection) => connection,
                Err(error) => {
                    client.failure(error);
                    return Err(error);
                }
            };
            let result = tokio::time::timeout_at(
                tokio::time::Instant::from_std(deadline),
                client.query(
                    &connection,
                    &command,
                    script.as_ref(),
                    &worker_scope,
                    &worker_submitted,
                ),
            )
            .await
            .unwrap_or_else(|_| {
                Err(RedisError::new(
                    RedisErrorCode::Timeout,
                    worker_submitted.possible(),
                ))
            });
            match result {
                Ok(value) => {
                    client.success(probe, &connection);
                    Ok(value)
                }
                Err(error) => {
                    if matches!(
                        error.code,
                        RedisErrorCode::Timeout
                            | RedisErrorCode::Unavailable
                            | RedisErrorCode::Tls
                            | RedisErrorCode::Protocol
                    ) {
                        client.invalidate(&connection);
                    }
                    client.failure(error);
                    Err(error)
                }
            }
        });
        match scope.run(worker).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(RedisError::new(
                RedisErrorCode::Unavailable,
                submitted.possible(),
            )),
            Err(error) => Err(scope_error(error, submitted.cancel())),
        }
    }

    async fn query(
        &self,
        connection: &Arc<Connection>,
        command: &redis::Cmd,
        script: Option<&RedisScript>,
        scope: &ExecutionScope,
        submitted: &Submission,
    ) -> Result<redis::Value, RedisError> {
        scope
            .ensure_active()
            .map_err(|error| scope_error(error, false))?;
        if connection.failed.load(Ordering::Acquire) {
            return Err(RedisError::new(RedisErrorCode::Unavailable, false));
        }
        let mut multiplexed = connection.multiplexed.clone();
        if !submitted.begin() {
            return Err(RedisError::new(RedisErrorCode::Cancelled, false));
        }
        let result = command.query_async::<redis::Value>(&mut multiplexed).await;
        let error = match result {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        if error.code() != Some("NOSCRIPT") {
            return Err(sdk_error(&error, true));
        }
        // NOSCRIPT proves the business command did not execute. Loading only changes cache.
        submitted.proven_unexecuted();
        let Some(script) = script else {
            return Err(sdk_error(&error, false));
        };
        scope
            .ensure_active()
            .map_err(|error| scope_error(error, false))?;
        let hash = script
            .0
            .load_async(&mut multiplexed)
            .await
            .map_err(|error| sdk_error(&error, false))?;
        if hash != script.hash() {
            return Err(RedisError::new(RedisErrorCode::Protocol, false));
        }
        {
            let mut state = self.state.lock();
            state.script_reloads = state.script_reloads.saturating_add(1);
        }
        scope
            .ensure_active()
            .map_err(|error| scope_error(error, false))?;
        if !submitted.begin() {
            return Err(RedisError::new(RedisErrorCode::Cancelled, false));
        }
        match command.query_async::<redis::Value>(&mut multiplexed).await {
            Ok(value) => Ok(value),
            Err(error) => {
                if error.code() == Some("NOSCRIPT") {
                    submitted.proven_unexecuted();
                }
                Err(sdk_error(&error, true))
            }
        }
    }
}

pub(super) fn scope_error(error: ScopeError, submitted: bool) -> RedisError {
    RedisError::new(
        match error {
            ScopeError::Cancelled => RedisErrorCode::Cancelled,
            ScopeError::Deadline => RedisErrorCode::Timeout,
        },
        submitted,
    )
}
