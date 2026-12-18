use crate::PgError;
use serde::Deserialize;
use std::{fmt, io::Read, path::PathBuf, time::Duration};
use zeroize::Zeroizing;

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PgConfig {
    pub host: String,
    pub port: u16,
    pub database: String,
    pub username: String,
    pub schema: String,
    pub password_file: PathBuf,
    pub ca_file: PathBuf,
    #[serde(default = "default_pool")]
    pub pool_max_size: usize,
    #[serde(default = "default_acquire")]
    pub acquire_timeout_ms: u64,
    #[serde(default = "default_connect")]
    pub connect_timeout_ms: u64,
    #[serde(default = "default_statement")]
    pub statement_timeout_ms: u64,
}

fn default_pool() -> usize {
    8
}
fn default_acquire() -> u64 {
    1_000
}
fn default_connect() -> u64 {
    2_000
}
fn default_statement() -> u64 {
    10_000
}

impl fmt::Debug for PgConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PgConfig")
            .field("pool_max_size", &self.pool_max_size)
            .field("acquire_timeout_ms", &self.acquire_timeout_ms)
            .field("connect_timeout_ms", &self.connect_timeout_ms)
            .finish_non_exhaustive()
    }
}

impl PgConfig {
    pub fn validate(&self) -> Result<(), PgError> {
        if self.port == 0
            || self.host.is_empty()
            || self.host.contains(['/', '@', '?', '#', '\\'])
            || self.host.chars().any(char::is_whitespace)
            || self.host.chars().any(char::is_control)
            || rustls::pki_types::ServerName::try_from(self.host.as_str()).is_err()
            || !identifier(&self.database)
            || !identifier(&self.username)
            || !identifier(&self.schema)
            || matches!(
                self.schema.as_str(),
                "public" | "pg_catalog" | "information_schema"
            )
            || self.schema.starts_with("pg_")
            || !self.password_file.is_absolute()
            || !self.ca_file.is_absolute()
            || self.pool_max_size == 0
            || self.pool_max_size > tokio::sync::Semaphore::MAX_PERMITS
            || self.acquire_timeout_ms == 0
            || self.connect_timeout_ms == 0
            || self.statement_timeout_ms == 0
            || self.statement_timeout_ms > i32::MAX as u64
        {
            return Err(PgError::Configuration);
        }
        for millis in [self.acquire_timeout_ms, self.connect_timeout_ms] {
            if std::time::Instant::now()
                .checked_add(Duration::from_millis(millis))
                .is_none()
            {
                return Err(PgError::Configuration);
            }
        }
        Ok(())
    }

    pub(crate) async fn material(&self) -> Result<(Zeroizing<Vec<u8>>, Vec<u8>), PgError> {
        let mut password = read_mounted_file(self.password_file.clone(), 64 * 1024)
            .await
            .map_err(|_| PgError::Secret)?;
        let length = password.len();
        if password.ends_with(b"\r\n") {
            password.truncate(length - 2);
        } else if password.ends_with(b"\n") {
            password.truncate(length - 1);
        }
        if password.is_empty()
            || password.contains(&0)
            || password.contains(&b'\n')
            || password.contains(&b'\r')
            || std::str::from_utf8(&password).is_err()
        {
            return Err(PgError::Secret);
        }
        let ca = read_mounted_file(self.ca_file.clone(), 4 * 1024 * 1024)
            .await
            .map_err(|_| PgError::Tls)?;
        Ok((password, ca.to_vec()))
    }
}

pub(crate) fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 63
        && value.as_bytes()[0].is_ascii_lowercase()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

async fn read_mounted_file(path: PathBuf, maximum: usize) -> Result<Zeroizing<Vec<u8>>, ()> {
    tokio::task::spawn_blocking(move || {
        // Mounted Secrets use atomically replaced symlinks. Resolve this borrowed
        // input without adopting/chmodding it, then hold a regular no-follow file.
        let canonical = std::fs::canonicalize(path).map_err(|_| ())?;
        let file = hiroute_platform::private_fs::open_regular_file(&canonical).map_err(|_| ())?;
        let mut bytes = Zeroizing::new(Vec::with_capacity(maximum + 1));
        file.take((maximum + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|_| ())?;
        if bytes.len() > maximum {
            return Err(());
        }
        Ok(bytes)
    })
    .await
    .map_err(|_| ())?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn mounted_file_reads_are_zeroizing_and_bounded() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("secret");
        std::fs::write(&path, b"test-secret").unwrap();
        let bytes: Zeroizing<Vec<u8>> = read_mounted_file(path.clone(), 11).await.unwrap();
        assert_eq!(bytes.as_slice(), b"test-secret");
        assert!(read_mounted_file(path.clone(), 10).await.is_err());
        std::fs::remove_file(&path).unwrap();
        assert!(read_mounted_file(path, 11).await.is_err());
    }

    #[tokio::test]
    async fn material_preserves_password_validation_and_ca_errors() {
        let directory = tempfile::tempdir().unwrap();
        let config: PgConfig = serde_json::from_value(serde_json::json!({
            "host": "localhost", "port": 5432, "database": "test", "username": "test",
            "schema": "test", "password_file": directory.path().join("password"),
            "ca_file": directory.path().join("ca.pem")
        }))
        .unwrap();
        std::fs::write(&config.ca_file, b"test-ca").unwrap();
        for password in [
            b"test-password".as_slice(),
            b"test-password\n",
            b"test-password\r\n",
        ] {
            std::fs::write(&config.password_file, password).unwrap();
            let (password, ca) = config.material().await.unwrap();
            assert_eq!(password.as_slice(), b"test-password");
            assert_eq!(ca, b"test-ca");
        }
        for invalid in [b"".as_slice(), b"\xff", b"a\0b", b"a\nb", b"a\rb"] {
            std::fs::write(&config.password_file, invalid).unwrap();
            assert!(matches!(config.material().await, Err(PgError::Secret)));
        }
        std::fs::write(&config.password_file, b"test-password").unwrap();
        std::fs::remove_file(&config.ca_file).unwrap();
        assert!(matches!(config.material().await, Err(PgError::Tls)));
    }
}
