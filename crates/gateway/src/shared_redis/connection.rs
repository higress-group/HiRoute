use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Instant;

use super::{RedisError, RedisErrorCode, SharedRedis};
use crate::ports::ExecutionScope;

pub(super) struct Connection {
    pub(super) multiplexed: redis::aio::MultiplexedConnection,
    pub(super) failed: AtomicBool,
}

impl SharedRedis {
    pub(super) async fn connect(
        &self,
        scope: &ExecutionScope,
        deadline: Instant,
    ) -> Result<Arc<Connection>, RedisError> {
        if let Some(connection) = self.current_connection() {
            return Ok(connection);
        }
        let pending = async {
            let _single_connect = self.connecting.lock().await;
            if let Some(connection) = self.current_connection() {
                return Ok(connection);
            }
            let client = self.config.client().await?;
            let config = redis::AsyncConnectionConfig::new()
                .set_connection_timeout(Some(self.config.connection_timeout))
                .set_response_timeout(Some(self.config.operation_timeout))
                .set_pipeline_buffer_size(self.config.max_in_flight)
                .set_concurrency_limit(self.config.max_in_flight);
            let multiplexed = client
                .get_multiplexed_async_connection_with_config(&config)
                .await
                .map_err(|error| sdk_error(&error, false))?;
            let connection = Arc::new(Connection {
                multiplexed,
                failed: AtomicBool::new(false),
            });
            *self.connection.write() = Some(connection.clone());
            let mut state = self.state.lock();
            state.connections = state.connections.saturating_add(1);
            Ok(connection)
        };
        scope
            .run(async {
                tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), pending)
                    .await
                    .unwrap_or_else(|_| Err(RedisError::new(RedisErrorCode::Timeout, false)))
            })
            .await
            .map_err(|error| super::operation::scope_error(error, false))?
    }

    fn current_connection(&self) -> Option<Arc<Connection>> {
        self.connection
            .read()
            .as_ref()
            .filter(|connection| !connection.failed.load(Ordering::Acquire))
            .cloned()
    }

    pub(super) fn invalidate(&self, connection: &Arc<Connection>) {
        connection.failed.store(true, Ordering::Release);
        let mut current = self.connection.write();
        if current
            .as_ref()
            .is_some_and(|value| Arc::ptr_eq(value, connection))
        {
            current.take();
        }
    }
}

pub(super) fn sdk_error(error: &redis::RedisError, submitted: bool) -> RedisError {
    let code = if error.is_timeout() {
        RedisErrorCode::Timeout
    } else if error.kind() == redis::ErrorKind::AuthenticationFailed
        || matches!(error.code(), Some("WRONGPASS" | "NOAUTH"))
    {
        RedisErrorCode::Authentication
    } else if error.code() == Some("NOPERM") {
        RedisErrorCode::PermissionDenied
    } else if error.code() == Some("NOSCRIPT") {
        RedisErrorCode::ScriptMissing
    } else if is_tls_error(error) {
        RedisErrorCode::Tls
    } else if matches!(
        error.kind(),
        redis::ErrorKind::Parse | redis::ErrorKind::UnexpectedReturnType
    ) {
        RedisErrorCode::Protocol
    } else if error.is_io_error() {
        RedisErrorCode::Unavailable
    } else {
        RedisErrorCode::Remote
    };
    let known_unexecuted = matches!(
        code,
        RedisErrorCode::Authentication
            | RedisErrorCode::PermissionDenied
            | RedisErrorCode::ScriptMissing
    );
    RedisError::new(code, submitted && !known_unexecuted)
}

fn is_tls_error(error: &redis::RedisError) -> bool {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(error) = source {
        if error.is::<rustls::Error>() {
            return true;
        }
        source = error.source();
    }
    false
}
