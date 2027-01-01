//! Enterprise writes reuse the Application coordinator and the workspace PG journal.
use super::EnterpriseConfig;
use hiroute_application::control::ApplicationMutationPort;
use hiroute_application::{
    ProtectedInputPort, TransactionCoordinator, TransactionError, TransactionRuntime,
    VerifiedPrincipal,
};
use hiroute_application_api::{ApplyRequestV1, PreviewRequestV1, PreviewResultV1, PrincipalKind};
use hiroute_domain::*;
use std::sync::Arc;

mod control;
mod publication;
mod secrets;
mod unavailable;
pub(crate) use publication::EnterprisePublication;

pub(crate) struct EnterpriseMutation {
    config: Arc<EnterpriseConfig>,
    admission: TransactionRuntime,
    provider: Option<Arc<super::provider::EnterpriseProvider>>,
}
impl EnterpriseMutation {
    pub(crate) fn new(
        config: Arc<EnterpriseConfig>,
        provider: Option<Arc<super::provider::EnterpriseProvider>>,
    ) -> Self {
        Self {
            config,
            admission: TransactionRuntime::default(),
            provider,
        }
    }
    fn coordinator(&self) -> TransactionCoordinator<'_, Self, Self, Self, Self, Self> {
        TransactionCoordinator::new(self, self, self, self, self, &self.admission)
    }
    pub(crate) fn reconcile_startup_and_open(&self) -> Result<(), String> {
        self.config.publication.reconcile(&self.config.repository)?;
        self.coordinator()
            .reconcile_startup_and_open()
            .map_err(|e| e.to_string())?;
        self.config.publication.reconcile(&self.config.repository)?;
        self.config
            .publication
            .validate_committed(&self.config.repository)
            .map_err(|error| error.to_string())
    }
}
impl ApplicationMutationPort for EnterpriseMutation {
    fn preview_change(
        &self,
        request: PreviewRequestV1,
    ) -> Result<PreviewResultV1, TransactionError> {
        self.coordinator()
            .preview(self.config.repository.workspace(), request)
    }
    fn apply_change(
        &self,
        kind: PrincipalKind,
        request: ApplyRequestV1,
    ) -> Result<OperationV1, TransactionError> {
        let principal = VerifiedPrincipal::from_protected_launcher(kind)?;
        let accepted =
            self.coordinator()
                .accept(self.config.repository.workspace(), &principal, request)?;
        self.coordinator().run_accepted(accepted)
    }
    fn apply_local_change(&self, request: ApplyRequestV1) -> Result<OperationV1, TransactionError> {
        let accepted = self.coordinator().accept(
            self.config.repository.workspace(),
            &VerifiedPrincipal::for_local_control(),
            request,
        )?;
        self.coordinator().run_accepted(accepted)
    }
    fn apply_prepared_change(
        &self,
        kind: PrincipalKind,
        prepared: hiroute_application::PreparedTransactionV1,
    ) -> Result<OperationV1, TransactionError> {
        let principal = VerifiedPrincipal::from_protected_launcher(kind)?;
        let accepted = self.coordinator().accept_prepared(
            self.config.repository.workspace(),
            &principal,
            prepared,
        )?;
        self.coordinator().run_accepted(accepted)
    }
    fn apply_local_prepared_change(
        &self,
        prepared: hiroute_application::PreparedTransactionV1,
    ) -> Result<OperationV1, TransactionError> {
        let accepted = self.coordinator().accept_prepared(
            self.config.repository.workspace(),
            &VerifiedPrincipal::for_local_control(),
            prepared,
        )?;
        self.coordinator().run_accepted(accepted)
    }
}
fn unavailable() -> PortError {
    PortError::new(PortErrorCode::Unavailable, "management.effect.unavailable")
}
fn invalid() -> PortError {
    PortError::new(PortErrorCode::InvalidData, "management.publication.binding")
}
