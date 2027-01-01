//! Shared asynchronous Redis transport. Store state machines and business Lua remain callers.
pub mod billing;
mod config;
mod connection;
mod content;
mod operation;
pub mod quota_balance;
mod types;

pub use config::{RedisConfig, RedisConfigError};
pub use types::{
    RedisDiagnostics, RedisError, RedisErrorCode, RedisOutcome, RedisStatus, RedisValue,
};

use std::fmt;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use parking_lot::{Mutex, RwLock};
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::ports::ExecutionScope;
use connection::Connection;

pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

pub(crate) fn is_hex_digest(value: &str, len: usize) -> bool {
    value.len() == len && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(crate) fn random_hex<const N: usize>() -> Option<String> {
    let mut bytes = [0_u8; N];
    getrandom::fill(&mut bytes).ok()?;
    Some(hex_encode(&bytes))
}

/// Immutable source and SHA shared across calls. Debug never includes Lua or arguments.
#[derive(Clone)]
pub struct RedisScript(Arc<redis::Script>);

impl RedisScript {
    pub fn new(source: &str) -> Self {
        Self(Arc::new(redis::Script::new(source)))
    }
    pub fn hash(&self) -> &str {
        self.0.get_hash()
    }
}

impl fmt::Debug for RedisScript {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RedisScript")
            .field("sha1", &self.hash())
            .finish()
    }
}

pub struct SharedRedis {
    config: RedisConfig,
    content_cipher: Option<content::ContentCipher>,
    connection: RwLock<Option<Arc<Connection>>>,
    connecting: AsyncMutex<()>,
    permits: Arc<Semaphore>,
    state: Mutex<RedisDiagnostics>,
    monitoring: AtomicBool,
}

impl fmt::Debug for SharedRedis {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedRedis")
            .field("diagnostics", &self.diagnostics())
            .finish()
    }
}

impl SharedRedis {
    pub fn new(config: RedisConfig) -> Result<Arc<Self>, RedisConfigError> {
        config.validate()?;
        if rustls::crypto::CryptoProvider::get_default().is_none() {
            let _ = rustls::crypto::ring::default_provider().install_default();
        }
        let content_cipher = config
            .content_key_file
            .as_deref()
            .map(content::ContentCipher::load)
            .transpose()?;
        let permits = Arc::new(Semaphore::new(config.max_in_flight));
        Ok(Arc::new(Self {
            config,
            content_cipher,
            connection: RwLock::new(None),
            connecting: AsyncMutex::new(()),
            permits,
            state: Mutex::new(RedisDiagnostics {
                status: RedisStatus::Degraded,
                error_code: Some(RedisErrorCode::Unverified),
                ..RedisDiagnostics::local()
            }),
            monitoring: AtomicBool::new(false),
        }))
    }

    pub(crate) fn encode_content(&self, key: &str, payload: Vec<u8>) -> Result<Vec<u8>, ()> {
        match &self.content_cipher {
            Some(cipher) => cipher.seal(key, payload),
            None => Ok(payload),
        }
    }

    pub(crate) fn decode_content(&self, key: &str, payload: Vec<u8>) -> Result<Vec<u8>, ()> {
        match &self.content_cipher {
            Some(cipher) => cipher.open(key, payload),
            None if payload.starts_with(content::MAGIC) => Err(()),
            None => Ok(payload),
        }
    }

    pub fn prefix(&self) -> &str {
        &self.config.prefix
    }

    pub fn diagnostics(&self) -> RedisDiagnostics {
        let mut state = self.state.lock().clone();
        state.in_flight = self.config.max_in_flight - self.permits.available_permits();
        state
    }

    pub(crate) fn monitored_transport_outage(&self) -> bool {
        self.monitoring.load(Ordering::Acquire)
            && matches!(
                self.state.lock().error_code,
                Some(RedisErrorCode::Unavailable | RedisErrorCode::Timeout)
            )
    }

    /// Starts once from an active listener runtime. The task retains only a Weak between probes.
    pub fn ensure_monitoring(self: &Arc<Self>) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if self.monitoring.swap(true, Ordering::AcqRel) {
            return;
        }
        let weak = Arc::downgrade(self);
        runtime.spawn(async move {
            loop {
                let Some(client) = weak.upgrade() else {
                    break;
                };
                let interval = client.config.probe_interval;
                let deadline = Instant::now()
                    .checked_add(client.config.connection_timeout)
                    .and_then(|value| value.checked_add(client.config.operation_timeout))
                    .unwrap_or_else(Instant::now);
                let scope = ExecutionScope::new(deadline, CancellationToken::new());
                let _ = client.ping(&scope).await;
                drop(client);
                tokio::time::sleep(interval).await;
            }
        });
    }

    fn key(&self, key: &str) -> Result<(), RedisError> {
        if key.len() <= self.config.prefix.len()
            || !key.starts_with(&self.config.prefix)
            || key.contains('\0')
        {
            return Err(RedisError::new(RedisErrorCode::InvalidKey, false));
        }
        Ok(())
    }

    pub async fn ping(self: &Arc<Self>, scope: &ExecutionScope) -> Result<(), RedisError> {
        match self
            .execute(|| redis::cmd("PING"), None, true, scope)
            .await?
        {
            redis::Value::SimpleString(value) if value == "PONG" => Ok(()),
            _ => Err(self.protocol_error(false)),
        }
    }

    pub async fn get(
        self: &Arc<Self>,
        key: &str,
        scope: &ExecutionScope,
    ) -> Result<Option<Vec<u8>>, RedisError> {
        self.key(key)?;
        match self
            .execute(
                || {
                    let mut command = redis::cmd("GET");
                    command.arg(key);
                    command
                },
                None,
                false,
                scope,
            )
            .await?
        {
            redis::Value::Nil => Ok(None),
            redis::Value::BulkString(value) => Ok(Some(value)),
            _ => Err(self.protocol_error(false)),
        }
    }

    pub async fn set(
        self: &Arc<Self>,
        key: &str,
        value: &[u8],
        ttl: Duration,
        scope: &ExecutionScope,
    ) -> Result<(), RedisError> {
        self.key(key)?;
        let milliseconds = i64::try_from(ttl.as_nanos().div_ceil(1_000_000))
            .ok()
            .filter(|ms| *ms > 0)
            .ok_or_else(|| RedisError::new(RedisErrorCode::InvalidTtl, false))?;
        match self
            .execute(
                || {
                    let mut command = redis::cmd("SET");
                    command.arg(key).arg(value).arg("PX").arg(milliseconds);
                    command
                },
                None,
                false,
                scope,
            )
            .await?
        {
            redis::Value::Okay => Ok(()),
            _ => Err(self.protocol_error(true)),
        }
    }

    /// ARGV[1] is the original op_id. NOSCRIPT reload reuses this exact encoded command.
    pub async fn eval(
        self: &Arc<Self>,
        script: &RedisScript,
        keys: &[String],
        args: &[Vec<u8>],
        op_id: &str,
        scope: &ExecutionScope,
    ) -> Result<RedisValue, RedisError> {
        if op_id.is_empty() {
            return Err(RedisError::new(RedisErrorCode::InvalidKey, false));
        }
        for key in keys {
            self.key(key)?;
        }
        self.execute(
            || {
                let mut command = redis::cmd("EVALSHA");
                command.arg(script.hash()).arg(keys.len());
                for key in keys {
                    command.arg(key);
                }
                command.arg(op_id);
                for arg in args {
                    command.arg(arg);
                }
                command
            },
            Some(script.clone()),
            false,
            scope,
        )
        .await?
        .try_into()
        .inspect_err(|error| self.failure(*error))
    }

    fn protocol_error(&self, submitted: bool) -> RedisError {
        let error = RedisError::new(RedisErrorCode::Protocol, submitted);
        self.failure(error);
        error
    }

    fn failure(&self, error: RedisError) {
        let mut state = self.state.lock();
        state.failures = state.failures.saturating_add(1);
        if error.code != RedisErrorCode::Cancelled {
            state.status = RedisStatus::Degraded;
            state.error_code = Some(error.code);
        }
    }

    fn success(&self, probe: bool, connection: &Arc<Connection>) {
        let mut state = self.state.lock();
        state.successes = state.successes.saturating_add(1);
        if !connection.failed.load(Ordering::Acquire)
            && (!probe || state.error_code != Some(RedisErrorCode::PermissionDenied))
        {
            state.status = RedisStatus::Healthy;
            state.error_code = None;
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod runtime_state_outage_tests {
    use super::*;
    use crate::ports::{RuntimeStateError, RuntimeStateKey, RuntimeStateStore};
    use crate::runtime_state::RedisRuntimeStateStore;

    #[tokio::test]
    async fn monitored_outage_reads_locally_without_masking_permission_errors() {
        let client = SharedRedis::new(RedisConfig::new(
            "rediss://localhost:16379".into(),
            "gateway".into(),
            "/unused/password".into(),
            "/unused/ca".into(),
            "test:".into(),
        ))
        .unwrap();
        let store = RedisRuntimeStateStore::new(client.clone());
        let key = RuntimeStateKey::binding("binding");
        let scope = ExecutionScope::new(
            Instant::now() + Duration::from_secs(2),
            CancellationToken::new(),
        )
        .with_runtime_state_namespace("epoch");

        client.failure(RedisError::new(RedisErrorCode::Unavailable, false));
        assert!(!client.monitored_transport_outage());
        client.monitoring.store(true, Ordering::Release);
        assert!(store.read(&key, &scope).await.is_ok());
        assert_eq!(client.diagnostics().failures, 1);
        client.failure(RedisError::new(RedisErrorCode::PermissionDenied, false));
        assert_eq!(
            store.read(&key, &scope).await,
            Err(RuntimeStateError::Rejected)
        );
        assert_eq!(client.diagnostics().failures, 3);
    }
}

#[cfg(all(test, unix))]
pub(crate) mod native_tests;
