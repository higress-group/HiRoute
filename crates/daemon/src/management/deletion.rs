//! Management Redis uses its own narrowly scoped ACL and the existing T33 script.
use hiroute_gateway::{
    shared_redis::{RedisConfig, SharedRedis},
    shared_state::SessionGovernance,
};
use serde::Deserialize;
use std::{path::PathBuf, sync::Arc, time::Duration};

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagementDeletionRedisDeployment {
    pub url: String,
    pub username: String,
    pub password_file: PathBuf,
    pub ca_file: PathBuf,
    pub prefix: String,
    pub connection_timeout_ms: u64,
    pub operation_timeout_ms: u64,
    pub max_in_flight: usize,
}

pub(crate) struct SharedDeletion {
    pub(crate) governance: Arc<SessionGovernance>,
    pub(crate) call_budget: Duration,
}
impl ManagementDeletionRedisDeployment {
    pub(crate) fn open(self) -> Result<SharedDeletion, String> {
        if !self.password_file.is_absolute() || !self.ca_file.is_absolute() {
            return Err("management deletion Redis secret paths must be absolute".into());
        }
        let mut config = RedisConfig::new(
            self.url,
            self.username,
            self.password_file,
            self.ca_file,
            self.prefix,
        );
        config.connection_timeout = Duration::from_millis(self.connection_timeout_ms);
        config.operation_timeout = Duration::from_millis(self.operation_timeout_ms);
        config.max_in_flight = self.max_in_flight;
        let call_budget = config
            .connection_timeout
            .checked_add(config.operation_timeout)
            .ok_or("management deletion Redis deadline invalid")?;
        let redis = SharedRedis::new(config)
            .map_err(|_| "management deletion Redis configuration invalid")?;
        Ok(SharedDeletion {
            governance: Arc::new(SessionGovernance::new(redis)),
            call_budget,
        })
    }
}
