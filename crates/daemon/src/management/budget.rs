//! Shared management connection for balance reads and retirement, never issuance.
use super::ManagementRedisDeployment;
use hiroute_gateway::{quota_balance::RedisQuotaBalanceReader, shared_redis::SharedRedis};
use std::{sync::Arc, time::Duration};
use tokio::runtime::Handle;

pub(crate) struct ManagementBudgetReader {
    pub(crate) reader: RedisQuotaBalanceReader,
    pub(super) redis: Arc<SharedRedis>,
    pub(crate) target: String,
    pub(crate) prefix: String,
    pub(crate) call_budget: Duration,
    runtime: Handle,
}

impl ManagementBudgetReader {
    pub(crate) fn open(
        deployment: ManagementRedisDeployment,
        runtime: &Handle,
    ) -> Result<Self, String> {
        let (redis, call_budget) = deployment.connect("budget")?;
        Ok(Self {
            reader: RedisQuotaBalanceReader::new(redis.clone()),
            redis,
            target: deployment.url,
            prefix: deployment.prefix,
            call_budget,
            runtime: runtime.clone(),
        })
    }

    pub(crate) fn runtime(&self) -> &Handle {
        &self.runtime
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn deployment() -> ManagementRedisDeployment {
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
        assert!(deployment().connect("budget").is_ok());
        let mut config = deployment();
        config.password_file = "relative-password".into();
        assert!(config.connect("budget").is_err());
        let mut config = deployment();
        config.url = "redis://localhost:6379/0".into();
        assert!(config.connect("budget").is_err());
        let mut config = deployment();
        config.max_in_flight = 0;
        assert!(config.connect("budget").is_err());
        let mut config = deployment();
        config.operation_timeout_ms = 0;
        assert!(config.connect("budget").is_err());
    }
    #[tokio::test]
    async fn reader_uses_the_shared_runtime_from_a_control_blocking_thread() {
        // In-process Client dispatch uses spawn_blocking; socket dispatch uses a
        // plain control thread. Runtime ownership may outlive either caller.
        let reader = ManagementBudgetReader::open(deployment(), &Handle::current()).unwrap();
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
