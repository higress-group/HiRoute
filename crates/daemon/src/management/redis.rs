use hiroute_gateway::shared_redis::{RedisConfig, SharedRedis};
use serde::Deserialize;
use std::{path::PathBuf, sync::Arc, time::Duration};

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagementRedisDeployment {
    pub url: String,
    pub username: String,
    pub password_file: PathBuf,
    pub ca_file: PathBuf,
    pub prefix: String,
    pub connection_timeout_ms: u64,
    pub operation_timeout_ms: u64,
    pub max_in_flight: usize,
}

impl ManagementRedisDeployment {
    pub(super) fn config(&self, purpose: &str) -> Result<RedisConfig, String> {
        if !self.password_file.is_absolute() || !self.ca_file.is_absolute() {
            return Err(format!(
                "management {purpose} Redis secret paths must be absolute"
            ));
        }
        let mut config = RedisConfig::new(
            self.url.clone(),
            self.username.clone(),
            self.password_file.clone(),
            self.ca_file.clone(),
            self.prefix.clone(),
        );
        config.connection_timeout = Duration::from_millis(self.connection_timeout_ms);
        config.operation_timeout = Duration::from_millis(self.operation_timeout_ms);
        config.max_in_flight = self.max_in_flight;
        Ok(config)
    }

    pub(super) fn connect(&self, purpose: &str) -> Result<(Arc<SharedRedis>, Duration), String> {
        let config = self.config(purpose)?;
        let call_budget = config
            .connection_timeout
            .checked_add(config.operation_timeout)
            .ok_or_else(|| format!("management {purpose} Redis deadline invalid"))?;
        let redis = SharedRedis::new(config)
            .map_err(|_| format!("management {purpose} Redis configuration invalid"))?;
        Ok((redis, call_budget))
    }
}
