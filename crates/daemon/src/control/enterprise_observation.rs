//! Enterprise observation uses the existing Application query business entry.
//! A deployment can inject its PostgreSQL query and legacy value-scope adapters.
//! Until those adapters are supplied, queries report their explicit unavailable state.
use std::sync::Arc;
mod deletion_worker;
mod postgres;
pub(crate) use postgres::Maintenance;

use hiroute_application::control::{ControlReadError, ValuePlanScopeV1, ValueScopePort};
use hiroute_domain::{
    AgentPlanId, ContentMode, ObservationQueryError, ObservationQueryPort, ObservationStatusV1,
    ReceiptId, RoutingReceiptV1, SessionDetailV1, SessionId, SessionListQueryV1, SessionListV1,
    ValueQueryV1, ValueViewV1, WorkspaceId,
};

pub struct EnterpriseObservationPorts {
    pub query: Arc<dyn ObservationQueryPort>,
    pub value_scope: Arc<dyn ValueScopePort>,
    postgres: Option<postgres::Keys>,
    shared_deletion: Option<crate::management::deletion::SharedDeletion>,
}

type ResolvedObservation = (
    EnterpriseObservationPorts,
    Option<Arc<hiroute_management_storage::observation_query::PgObservationStore>>,
    Option<hiroute_management_storage::snapshot::SnapshotProtectionKey>,
);

impl EnterpriseObservationPorts {
    pub fn new(query: Arc<dyn ObservationQueryPort>, value_scope: Arc<dyn ValueScopePort>) -> Self {
        Self {
            query,
            value_scope,
            postgres: None,
            shared_deletion: None,
        }
    }

    pub fn unavailable() -> Self {
        let unavailable = Arc::new(UnavailableObservation);
        Self::new(unavailable.clone(), unavailable)
    }

    /// Explicit management secrets; the accounting epoch is resolved from T07.
    pub fn postgres(
        protection_key: hiroute_management_storage::snapshot::SnapshotProtectionKey,
        cursor_key: &std::path::Path,
    ) -> Result<Self, String> {
        let mut ports = Self::unavailable();
        ports.postgres = Some(postgres::Keys::read(protection_key, cursor_key)?);
        Ok(ports)
    }

    pub fn with_shared_session_deletion(
        mut self,
        config: crate::management::ManagementRedisDeployment,
    ) -> Result<Self, String> {
        if self.postgres.is_none() {
            return Err(
                "shared deletion requires the management PostgreSQL observation store".into(),
            );
        }
        self.shared_deletion = Some(crate::management::deletion::SharedDeletion::open(config)?);
        Ok(self)
    }
    pub(crate) fn take_shared_deletion(
        &mut self,
    ) -> Option<crate::management::deletion::SharedDeletion> {
        self.shared_deletion.take()
    }

    pub(crate) fn resolve(
        mut self,
        repository: &hiroute_management_storage::repository::PgControlRepository,
    ) -> Result<ResolvedObservation, String> {
        let Some(keys) = self.postgres.take() else {
            return Ok((self, None, None));
        };
        let protection = keys.protection_key();
        let store = Arc::new(keys.open(repository)?);
        self.query = store.clone();
        Ok((self, Some(store), Some(protection)))
    }
}

struct UnavailableObservation;

impl ValueScopePort for UnavailableObservation {
    fn value_plan_ids(
        &self,
        _: &WorkspaceId,
        _: &ValuePlanScopeV1,
    ) -> Result<Vec<AgentPlanId>, ControlReadError> {
        Err(ControlReadError::Unavailable)
    }
}

impl ObservationQueryPort for UnavailableObservation {
    fn list_sessions(
        &self,
        _: &WorkspaceId,
        _: &SessionListQueryV1,
    ) -> Result<SessionListV1, ObservationQueryError> {
        Err(ObservationQueryError::Unavailable)
    }

    fn get_session(
        &self,
        _: &WorkspaceId,
        _: &SessionId,
        _: ContentMode,
    ) -> Result<SessionDetailV1, ObservationQueryError> {
        Err(ObservationQueryError::Unavailable)
    }

    fn get_receipt(
        &self,
        _: &WorkspaceId,
        _: &ReceiptId,
    ) -> Result<RoutingReceiptV1, ObservationQueryError> {
        Err(ObservationQueryError::Unavailable)
    }

    fn get_value(
        &self,
        _: &WorkspaceId,
        _: &ValueQueryV1,
    ) -> Result<ValueViewV1, ObservationQueryError> {
        Err(ObservationQueryError::Unavailable)
    }

    fn get_status(&self, _: &WorkspaceId) -> Result<ObservationStatusV1, ObservationQueryError> {
        Err(ObservationQueryError::Unavailable)
    }
}
