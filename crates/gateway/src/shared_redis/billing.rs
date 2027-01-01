//! Independent Redis Streams delivery for accounting events.
//!
//! A returned append ID proves both the append and the requested AOF confirmations.
//! Uncertain writes retain the original business event ID when retried by callers.
mod decode;
#[cfg(test)]
mod tests;
mod writer;

use std::{
    sync::{Arc, OnceLock},
    time::Duration,
};

use redis::aio::MultiplexedConnection;
use tokio::sync::{Mutex, mpsc};

use super::{RedisConfig, RedisConfigError, RedisError, RedisErrorCode};

pub use decode::{BillingClaim, BillingMessage};

pub const BILLING_GROUP: &str = "billing-v1";
const CLAIM_IDLE: Duration = Duration::from_secs(60);
const MAX_READ: usize = 256;

type ConnectionSlot = Mutex<Option<MultiplexedConnection>>;

/// Connections are separate from ordinary runtime state and from each other.
/// Each group of appends and its confirmation stay on one physical connection.
/// Redis server errors and uncertain I/O invalidate that lane before its next use.
pub struct BillingStream {
    config: RedisConfig,
    key: String,
    group: tokio::sync::OnceCell<()>,
    writer: OnceLock<mpsc::Sender<writer::Pending>>,
    reader: Arc<ConnectionSlot>,
    control: Arc<ConnectionSlot>,
    claim_idle: Duration,
}

impl BillingStream {
    pub fn new(config: RedisConfig, workspace: &str) -> Result<Self, RedisConfigError> {
        config.validate()?;
        if workspace.is_empty() || workspace.chars().any(char::is_control) {
            return Err(RedisConfigError::Prefix);
        }
        // Encoding prevents braces or delimiters in identifiers changing scope/slots.
        let key = format!(
            "{}billing:{{{}}}:v1",
            config.prefix,
            super::hex_encode(workspace.as_bytes())
        );
        if rustls::crypto::CryptoProvider::get_default().is_none() {
            let _ = rustls::crypto::ring::default_provider().install_default();
        }
        Ok(Self {
            config,
            key,
            group: tokio::sync::OnceCell::new(),
            writer: OnceLock::new(),
            reader: Arc::new(Mutex::new(None)),
            control: Arc::new(Mutex::new(None)),
            claim_idle: CLAIM_IDLE,
        })
    }

    pub fn with_claim_idle(mut self, idle: Duration) -> Self {
        self.claim_idle = idle;
        self
    }

    pub fn stream_key(&self) -> &str {
        &self.key
    }

    /// Only Management should have the ACL needed for this operation.
    /// Starting at 0-0 preserves entries written before group creation.
    pub async fn ensure_group(&self) -> Result<(), RedisError> {
        self.group
            .get_or_try_init(|| self.create_group())
            .await
            .map(|_| ())
    }

    async fn create_group(&self) -> Result<(), RedisError> {
        let mut conn = self.connection(&self.control).await?;
        let result: redis::RedisResult<String> = redis::cmd("XGROUP")
            .arg("CREATE")
            .arg(&self.key)
            .arg(BILLING_GROUP)
            .arg("0-0")
            .arg("MKSTREAM")
            .query_async(&mut conn)
            .await;
        match result {
            Ok(value) if value == "OK" => Ok(()),
            Err(error) if error.code() == Some("BUSYGROUP") => Ok(()),
            Ok(_) => Err(RedisError::new(RedisErrorCode::Protocol, true)),
            Err(error) => Err(self.failure(&self.control, error).await),
        }
    }

    /// Append without silently recreating a missing stream. Both the primary
    /// and at least one replica must have fsynced this connection's writes.
    /// WAITAOF timeout is an uncertain outcome, never permission to call upstream.
    pub async fn append(&self, payload: &[u8]) -> Result<String, RedisError> {
        let sender = self
            .writer
            .get_or_init(|| writer::start(self.config.clone(), self.key.clone()));
        writer::append(
            sender,
            payload,
            self.config
                .connection_timeout
                .saturating_add(self.config.operation_timeout)
                .saturating_add(Duration::from_millis(100)),
        )
        .await
    }

    /// Nonblocking polling avoids a blocked reader holding unrelated operations.
    pub async fn read(
        &self,
        consumer: &str,
        count: usize,
    ) -> Result<Vec<BillingMessage>, RedisError> {
        validate_consumer(consumer, count)?;
        let mut conn = self.connection(&self.reader).await?;
        let result = redis::cmd("XREADGROUP")
            .arg("GROUP")
            .arg(BILLING_GROUP)
            .arg(consumer)
            .arg("COUNT")
            .arg(count.min(MAX_READ))
            .arg("STREAMS")
            .arg(&self.key)
            .arg(">")
            .query_async::<redis::Value>(&mut conn)
            .await;
        match result {
            Ok(value) => decode::read(value, &self.key),
            Err(error) => Err(self.failure(&self.reader, error).await),
        }
    }

    /// Resume using the returned cursor. A deleted PEL reference must be reported
    /// as a data-integrity incident, including when this reply contains no messages.
    pub async fn claim(
        &self,
        consumer: &str,
        cursor: &str,
        count: usize,
    ) -> Result<BillingClaim, RedisError> {
        validate_consumer(consumer, count)?;
        if !decode::valid_id(cursor) {
            return Err(RedisError::new(RedisErrorCode::InvalidKey, false));
        }
        let mut conn = self.connection(&self.reader).await?;
        let result = redis::cmd("XAUTOCLAIM")
            .arg(&self.key)
            .arg(BILLING_GROUP)
            .arg(consumer)
            .arg(self.claim_idle.as_millis().min(u64::MAX as u128) as u64)
            .arg(cursor)
            .arg("COUNT")
            .arg(count.min(MAX_READ))
            .query_async::<redis::Value>(&mut conn)
            .await;
        match result {
            Ok(value) => decode::claim(value),
            Err(error) => Err(self.failure(&self.reader, error).await),
        }
    }

    /// Call only after the PG transaction has committed a receipt or quarantine.
    /// This operation deliberately retains the stream entry for recovery retention.
    pub async fn ack(&self, id: &str) -> Result<(), RedisError> {
        if !decode::valid_id(id) {
            return Err(RedisError::new(RedisErrorCode::InvalidKey, false));
        }
        let mut conn = self.connection(&self.control).await?;
        let result: redis::RedisResult<i64> = redis::cmd("XACK")
            .arg(&self.key)
            .arg(BILLING_GROUP)
            .arg(id)
            .query_async(&mut conn)
            .await;
        match result {
            // A retry after a lost ACK response legitimately returns zero.
            Ok(0 | 1) => Ok(()),
            Ok(_) => Err(RedisError::new(RedisErrorCode::Protocol, true)),
            Err(error) => Err(self.failure(&self.control, error).await),
        }
    }

    /// Finish an observed-only shadow event after its PG disposition commits.
    /// Shadow events are never financial recovery evidence. The script checks
    /// both command permissions before ACK and deletes only a pending message.
    /// Live accounting events must use `ack` and their recovery-retention policy.
    pub async fn finish_shadow(&self, id: &str) -> Result<(), RedisError> {
        if !decode::valid_id(id) {
            return Err(RedisError::new(RedisErrorCode::InvalidKey, false));
        }
        let mut conn = self.connection(&self.control).await?;
        let result: redis::RedisResult<(i64, i64)> = redis::cmd("EVAL")
            .arg(include_str!("billing/finish_shadow.lua"))
            .arg(1)
            .arg(&self.key)
            .arg(BILLING_GROUP)
            .arg(id)
            .query_async(&mut conn)
            .await;
        match result {
            // Already finished IDs and unread entries are idempotent no-ops.
            Ok((0, 0) | (1, 1)) => Ok(()),
            Ok(_) => Err(RedisError::new(RedisErrorCode::Protocol, true)),
            Err(error) => Err(self.failure(&self.control, error).await),
        }
    }

    async fn connection(&self, slot: &ConnectionSlot) -> Result<MultiplexedConnection, RedisError> {
        let mut stored = slot.lock().await;
        if let Some(conn) = stored.as_ref() {
            return Ok(conn.clone());
        }
        let conn = open(&self.config).await?;
        *stored = Some(conn.clone());
        Ok(conn)
    }

    async fn failure(&self, slot: &ConnectionSlot, error: redis::RedisError) -> RedisError {
        slot.lock().await.take();
        super::connection::sdk_error(&error, true)
    }
}

async fn open(config: &RedisConfig) -> Result<MultiplexedConnection, RedisError> {
    let client = config.client().await?;
    let settings = redis::AsyncConnectionConfig::new()
        .set_connection_timeout(Some(config.connection_timeout))
        .set_response_timeout(Some(
            config
                .operation_timeout
                .saturating_add(Duration::from_millis(100)),
        ))
        .set_pipeline_buffer_size(config.max_in_flight)
        .set_concurrency_limit(config.max_in_flight);
    client
        .get_multiplexed_async_connection_with_config(&settings)
        .await
        .map_err(|error| super::connection::sdk_error(&error, false))
}

fn validate_consumer(consumer: &str, count: usize) -> Result<(), RedisError> {
    if consumer.is_empty() || consumer.chars().any(char::is_control) || count == 0 {
        Err(RedisError::new(RedisErrorCode::InvalidKey, false))
    } else {
        Ok(())
    }
}
