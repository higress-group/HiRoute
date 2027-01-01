//! Management Redis uses its own narrowly scoped ACL and the existing T33 script.
use super::ManagementRedisDeployment;
use hiroute_gateway::shared_state::SessionGovernance;
use std::{sync::Arc, time::Duration};

pub(crate) struct SharedDeletion {
    pub(crate) governance: Arc<SessionGovernance>,
    pub(crate) call_budget: Duration,
}

impl SharedDeletion {
    pub(crate) fn open(config: ManagementRedisDeployment) -> Result<Self, String> {
        let (redis, call_budget) = config.connect("deletion")?;
        Ok(Self {
            governance: Arc::new(SessionGovernance::new(redis)),
            call_budget,
        })
    }
}
