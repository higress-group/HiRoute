//! Separate management reader credentials never grant ledger initialization or renewal.
use hiroute_gateway::{
    quota_balance::RedisQuotaBalanceReader,
    shared_redis::{RedisConfig, SharedRedis},
};
use serde::Deserialize;
use std::{path::PathBuf, time::Duration};

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagementBudgetRedisDeployment {
    pub url: String,
    pub username: String,
    pub password_file: PathBuf,
    pub ca_file: PathBuf,
    pub prefix: String,
    pub connection_timeout_ms: u64,
    pub operation_timeout_ms: u64,
    pub max_in_flight: usize,
}

pub(crate) struct ManagementBudgetReader {
    pub(crate) reader: RedisQuotaBalanceReader,
    pub(crate) target: String,
    pub(crate) prefix: String,
    pub(crate) call_budget: Duration,
    runtime: Option<tokio::runtime::Runtime>,
}

impl ManagementBudgetRedisDeployment {
    pub(crate) fn open(self) -> Result<ManagementBudgetReader, String> {
        if !self.password_file.is_absolute() || !self.ca_file.is_absolute() {
            return Err("management budget Redis secret paths must be absolute".into());
        }
        let mut config = RedisConfig::new(
            self.url.clone(),
            self.username,
            self.password_file,
            self.ca_file,
            self.prefix.clone(),
        );
        config.connection_timeout = Duration::from_millis(self.connection_timeout_ms);
        config.operation_timeout = Duration::from_millis(self.operation_timeout_ms);
        config.max_in_flight = self.max_in_flight;
        let call_budget = config
            .connection_timeout
            .checked_add(config.operation_timeout)
            .ok_or("management budget Redis deadline invalid")?;
        let redis = SharedRedis::new(config)
            .map_err(|_| "management budget Redis configuration invalid")?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .thread_name("management-budget-read")
            .build()
            .map_err(|_| "management budget reader runtime unavailable")?;
        Ok(ManagementBudgetReader {
            reader: RedisQuotaBalanceReader::new(redis),
            target: self.url,
            prefix: self.prefix,
            call_budget,
            runtime: Some(runtime),
        })
    }
}

impl ManagementBudgetReader {
    pub(crate) fn runtime(&self) -> &tokio::runtime::Runtime {
        self.runtime
            .as_ref()
            .expect("reader runtime is present until drop")
    }
}
impl Drop for ManagementBudgetReader {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn deployment() -> ManagementBudgetRedisDeployment {
        serde_json::from_value(json!({
            "url":"rediss://localhost:6379/0", "username":"budget-reader",
            "password_file":"/mounted/reader-password", "ca_file":"/mounted/ca.pem",
            "prefix":"hiroute:", "connection_timeout_ms":2000,
            "operation_timeout_ms":200, "max_in_flight":4
        }))
        .unwrap()
    }

    #[test]
    fn budget_reader_configuration_requires_explicit_tls_acl_and_bounded_limits() {
        assert!(deployment().open().is_ok());
        let mut config = deployment();
        config.password_file = "relative-password".into();
        assert!(config.open().is_err());
        let mut config = deployment();
        config.url = "redis://localhost:6379/0".into();
        assert!(config.open().is_err());
        let mut config = deployment();
        config.max_in_flight = 0;
        assert!(config.open().is_err());
        let mut config = deployment();
        config.operation_timeout_ms = 0;
        assert!(config.open().is_err());
    }
    #[tokio::test]
    async fn reader_runtime_runs_on_control_blocking_threads_and_drops_in_async_context() {
        // In-process Client dispatch uses spawn_blocking; socket dispatch uses a
        // plain control thread. Runtime ownership may outlive either caller.
        let reader = deployment().open().unwrap();
        let reader = tokio::task::spawn_blocking(move || {
            let value = reader.runtime().block_on(async {
                tokio::time::sleep(Duration::from_millis(1)).await;
                7
            });
            assert_eq!(value, 7);
            reader
        })
        .await
        .unwrap();
        drop(reader);
    }
}
