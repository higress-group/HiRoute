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

/// A batch uses only its constituent commands, preserving read-only ACLs.
pub(super) enum Command {
    Single(redis::Cmd),
    Pipeline(redis::Pipeline),
}

type PendingReply = std::pin::Pin<
    Box<
        dyn std::future::Future<Output = Result<(Command, Reply), tokio::time::error::Elapsed>>
            + Send,
    >,
>;

enum Reply {
    Command(redis::RedisResult<redis::Value>),
    Loaded(redis::RedisResult<String>),
}

struct Operation {
    client: Arc<SharedRedis>,
    connection: Arc<Connection>,
    script: Option<RedisScript>,
    scope: ExecutionScope,
    deadline: Instant,
    probe: bool,
    submitted: Submission,
    started: bool,
    pending: PendingReply,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

fn query(connection: &Connection, command: Command, deadline: Instant) -> PendingReply {
    let mut multiplexed = connection.multiplexed.clone();
    Box::pin(tokio::time::timeout_at(
        tokio::time::Instant::from_std(deadline),
        async move {
            let result = match &command {
                Command::Single(command) => command.query_async(&mut multiplexed).await,
                Command::Pipeline(pipeline) => pipeline.query_async(&mut multiplexed).await,
            };
            (command, Reply::Command(result))
        },
    ))
}

impl Operation {
    fn finish(&self, result: Result<redis::Value, RedisError>) -> Result<redis::Value, RedisError> {
        match result {
            Ok(value) => {
                self.client.success(self.probe, &self.connection);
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
                    self.client.invalidate(&self.connection);
                }
                self.client.failure(error);
                Err(error)
            }
        }
    }
}

impl std::future::Future for Operation {
    type Output = Result<redis::Value, RedisError>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        use std::task::Poll;
        let this = self.get_mut();
        if !this.started {
            if let Err(error) = this.scope.ensure_active() {
                return Poll::Ready(this.finish(Err(scope_error(error, false))));
            }
            if this.connection.failed.load(Ordering::Acquire) {
                return Poll::Ready(
                    this.finish(Err(RedisError::new(RedisErrorCode::Unavailable, false))),
                );
            }
            if !this.submitted.begin() {
                return Poll::Ready(
                    this.finish(Err(RedisError::new(RedisErrorCode::Cancelled, false))),
                );
            }
            this.started = true;
        }
        loop {
            let (command, reply) = match this.pending.as_mut().poll(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(_)) => {
                    return Poll::Ready(this.finish(Err(RedisError::new(
                        RedisErrorCode::Timeout,
                        this.submitted.possible(),
                    ))));
                }
                Poll::Ready(Ok(reply)) => reply,
            };
            match reply {
                Reply::Command(Ok(value)) => return Poll::Ready(this.finish(Ok(value))),
                Reply::Command(Err(error)) => {
                    if error.code() != Some("NOSCRIPT") {
                        return Poll::Ready(this.finish(Err(sdk_error(&error, true))));
                    }
                    // NOSCRIPT proves the business command did not execute.
                    this.submitted.proven_unexecuted();
                    let Some(script) = this.script.take() else {
                        return Poll::Ready(this.finish(Err(sdk_error(&error, false))));
                    };
                    if let Err(error) = this.scope.ensure_active() {
                        return Poll::Ready(this.finish(Err(scope_error(error, false))));
                    }
                    let mut multiplexed = this.connection.multiplexed.clone();
                    this.script = Some(script.clone());
                    this.pending = Box::pin(tokio::time::timeout_at(
                        tokio::time::Instant::from_std(this.deadline),
                        async move {
                            let result = script.0.load_async(&mut multiplexed).await;
                            (command, Reply::Loaded(result))
                        },
                    ));
                }
                Reply::Loaded(result) => {
                    let hash = match result {
                        Ok(hash) => hash,
                        Err(error) => {
                            return Poll::Ready(this.finish(Err(sdk_error(&error, false))));
                        }
                    };
                    if this
                        .script
                        .as_ref()
                        .is_none_or(|script| hash != script.hash())
                    {
                        return Poll::Ready(
                            this.finish(Err(RedisError::new(RedisErrorCode::Protocol, false))),
                        );
                    }
                    // Only one reload/retry is allowed for this operation.
                    this.script = None;
                    {
                        let mut state = this.client.state.lock();
                        state.script_reloads = state.script_reloads.saturating_add(1);
                    }
                    if let Err(error) = this.scope.ensure_active() {
                        return Poll::Ready(this.finish(Err(scope_error(error, false))));
                    }
                    if !this.submitted.begin() {
                        return Poll::Ready(
                            this.finish(Err(RedisError::new(RedisErrorCode::Cancelled, false))),
                        );
                    }
                    this.pending = query(&this.connection, command, this.deadline);
                }
            }
        }
    }
}

/// Successful calls are polled by their caller. Only an abandoned operation
/// needs a task to retain its permit and finish its diagnostic accounting.
struct PendingOperation {
    operation: Option<Operation>,
    runtime: tokio::runtime::Handle,
}

impl std::future::Future for PendingOperation {
    type Output = Result<redis::Value, RedisError>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let this = self.get_mut();
        let result =
            std::pin::Pin::new(this.operation.as_mut().expect("operation is pending")).poll(cx);
        if result.is_ready() {
            this.operation.take();
        }
        result
    }
}

impl Drop for PendingOperation {
    fn drop(&mut self) {
        if let Some(operation) = self.operation.take() {
            if !operation.started
                && let Err(error) = operation.scope.ensure_active()
            {
                let _ = operation.finish(Err(scope_error(error, false)));
                return;
            }
            self.runtime.spawn(operation);
        }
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
        self.execute_command(|| Command::Single(build()), script, probe, scope)
            .await
    }

    pub(super) async fn execute_pipeline(
        self: &Arc<Self>,
        pipeline: redis::Pipeline,
        scope: &ExecutionScope,
    ) -> Result<redis::Value, RedisError> {
        self.execute_command(|| Command::Pipeline(pipeline), None, false, scope)
            .await
    }

    async fn execute_command<F>(
        self: &Arc<Self>,
        build: F,
        script: Option<RedisScript>,
        probe: bool,
        scope: &ExecutionScope,
    ) -> Result<redis::Value, RedisError>
    where
        F: FnOnce() -> Command,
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
        let connection = self.connect(scope, deadline).await.inspect_err(|error| {
            self.failure(*error);
        })?;
        let pending = query(&connection, command, deadline);
        let mut operation = PendingOperation {
            operation: Some(Operation {
                client: self.clone(),
                connection,
                script,
                scope: scope.clone(),
                deadline,
                probe,
                submitted: Submission::default(),
                started: false,
                pending,
                _permit: permit,
            }),
            runtime: tokio::runtime::Handle::current(),
        };
        match scope.run(&mut operation).await {
            Ok(result) => result,
            Err(error) => Err(scope_error(
                error,
                operation
                    .operation
                    .as_ref()
                    .is_some_and(|operation| operation.submitted.cancel()),
            )),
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

#[cfg(test)]
mod tests;
