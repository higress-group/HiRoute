use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use redis::IntoConnectionInfo;
use thiserror::Error;
use zeroize::Zeroizing;

use super::{RedisError, RedisErrorCode};

#[derive(Clone)]
pub struct RedisConfig {
    pub endpoint: String,
    pub username: String,
    pub password_file: PathBuf,
    pub ca_file: PathBuf,
    pub prefix: String,
    /// Optional AES-256-GCM key file for shared history payloads.
    pub content_key_file: Option<PathBuf>,
    pub max_in_flight: usize,
    pub connection_timeout: Duration,
    pub operation_timeout: Duration,
    pub probe_interval: Duration,
}

impl fmt::Debug for RedisConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RedisConfig")
            .field("max_in_flight", &self.max_in_flight)
            .field("connection_timeout", &self.connection_timeout)
            .field("operation_timeout", &self.operation_timeout)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum RedisConfigError {
    #[error(
        "Redis requires a credential-free rediss URL with a valid host, port and optional database"
    )]
    Endpoint,
    #[error("Redis requires an ACL username, password file and CA file")]
    Credentials,
    #[error("Redis requires a nonempty literal key prefix ending in a colon")]
    Prefix,
    #[error("Redis concurrency and timeout values must be positive and representable")]
    Limits,
    #[error(
        "Redis content encryption requires a readable file containing a 256-bit hexadecimal key"
    )]
    ContentKey,
}

impl RedisConfig {
    pub fn new(
        endpoint: String,
        username: String,
        password_file: PathBuf,
        ca_file: PathBuf,
        prefix: String,
    ) -> Self {
        Self {
            endpoint,
            username,
            password_file,
            ca_file,
            prefix,
            content_key_file: None,
            max_in_flight: 32,
            connection_timeout: Duration::from_secs(2),
            operation_timeout: Duration::from_millis(200),
            probe_interval: Duration::from_secs(1),
        }
    }

    pub(super) fn validate(&self) -> Result<(), RedisConfigError> {
        let uri: http::Uri = self
            .endpoint
            .parse()
            .map_err(|_| RedisConfigError::Endpoint)?;
        let authority = uri.authority().ok_or(RedisConfigError::Endpoint)?;
        if !uri
            .scheme_str()
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("rediss"))
            || authority.host().is_empty()
            || authority.as_str().contains('@')
            || self.endpoint.contains('#')
            || uri.query().is_some()
            || authority.port_u16() == Some(0)
            || (!matches!(uri.path(), "" | "/")
                && !uri
                    .path()
                    .strip_prefix('/')
                    .is_some_and(|db| !db.is_empty() && db.bytes().all(|b| b.is_ascii_digit())))
            || self.endpoint.as_str().into_connection_info().is_err()
        {
            return Err(RedisConfigError::Endpoint);
        }
        if self.username.is_empty()
            || self.username.chars().any(char::is_control)
            || self.password_file.as_os_str().is_empty()
            || self.ca_file.as_os_str().is_empty()
        {
            return Err(RedisConfigError::Credentials);
        }
        if self.prefix.is_empty()
            || !self.prefix.ends_with(':')
            || self.prefix.chars().any(char::is_control)
            || self.prefix.contains(['*', '?', '[', ']'])
        {
            return Err(RedisConfigError::Prefix);
        }
        if self.max_in_flight == 0
            || self.max_in_flight > tokio::sync::Semaphore::MAX_PERMITS
            || self.connection_timeout.is_zero()
            || self.operation_timeout.is_zero()
            || self.probe_interval.is_zero()
            || std::time::Instant::now()
                .checked_add(self.connection_timeout)
                .and_then(|v| v.checked_add(self.operation_timeout))
                .is_none()
        {
            return Err(RedisConfigError::Limits);
        }
        Ok(())
    }

    pub(super) async fn client(&self) -> Result<redis::Client, RedisError> {
        let unavailable = || RedisError::new(RedisErrorCode::Configuration, false);
        let password = Zeroizing::new(
            tokio::fs::read(&self.password_file)
                .await
                .map_err(|_| unavailable())?,
        );
        let password = std::str::from_utf8(&password).map_err(|_| unavailable())?;
        let password = password
            .strip_suffix("\r\n")
            .or_else(|| password.strip_suffix('\n'))
            .unwrap_or(password);
        if password.is_empty() || password.contains(['\r', '\n', '\0']) {
            return Err(unavailable());
        }
        let roots = tokio::fs::read(&self.ca_file)
            .await
            .map_err(|_| unavailable())?;
        let info = self
            .endpoint
            .as_str()
            .into_connection_info()
            .map_err(|_| unavailable())?;
        let settings = info
            .redis_settings()
            .clone()
            .set_username(&self.username)
            .set_password(password)
            .set_protocol(redis::ProtocolVersion::RESP3)
            .set_skip_set_lib_name();
        redis::Client::build_with_tls(
            info.set_redis_settings(settings),
            redis::TlsCertificates {
                client_tls: None,
                root_cert: Some(roots),
            },
        )
        .map_err(|_| RedisError::new(RedisErrorCode::Tls, false))
    }
}
