//! Saved-service diagnostics reuse trusted management records without publishing a Gateway bundle.
use super::GatewaySyncPolicy;
use hiroute_application::control::{ClassifierDiagnosticPort, ControlReadError};
use hiroute_application_api::{
    ClassifierDecisionTestRequestV1, ClassifierDecisionTestResultV1, DecisionServiceTestResultV2,
    DecisionServiceTestResultV3,
};
use hiroute_diagnostics::runtime::DiagnosticsPort;
use hiroute_domain::{
    CanonicalDigest, ComplexityClassifierModeV1, DecisionServiceRecord, NativeNetworkErrorV1,
    NativeProxyEnvironmentV1,
};
use hiroute_gateway::server::composition::{ProductionPorts, RuntimePublicationFeed};
use hiroute_gateway::server::publication::PublishedGatewayPublication;
use hiroute_management_storage::{
    repository::PgControlRepository,
    snapshot::{PgGatewaySnapshots, SnapshotProtectionKey},
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

mod credentials;
#[cfg(test)]
mod tests;

#[derive(Clone)]
pub struct ManagementProbeConfig {
    protection: SnapshotProtectionKey,
    policy: GatewaySyncPolicy,
}
impl ManagementProbeConfig {
    pub(crate) fn provider_protection(&self) -> SnapshotProtectionKey {
        self.protection.clone()
    }
    pub fn new(protection: SnapshotProtectionKey, policy: GatewaySyncPolicy) -> Self {
        Self { protection, policy }
    }
    pub(crate) fn open(
        self,
        repository: PgControlRepository,
        root: &Path,
        diagnostics: DiagnosticsPort,
    ) -> Result<Arc<dyn ClassifierDiagnosticPort>, String> {
        self.policy.validate().map_err(|error| error.to_string())?;
        let store = PgGatewaySnapshots::open(repository, self.protection)
            .map_err(|error| error.to_string())?;
        Ok(Arc::new(ManagementProbe {
            store,
            credential_ttl_ms: self.policy.credential_ttl_ms,
            replay_root: root.join("management-probe-replay"),
            diagnostics,
            environment: capture_environment(),
        }))
    }
}
struct ManagementProbe {
    store: PgGatewaySnapshots,
    credential_ttl_ms: u64,
    replay_root: PathBuf,
    diagnostics: DiagnosticsPort,
    environment: Result<NativeProxyEnvironmentV1, NativeNetworkErrorV1>,
}
impl ManagementProbe {
    fn prepare(
        &self,
        service: &DecisionServiceRecord,
        expected: Option<&CanonicalDigest>,
    ) -> Result<Arc<dyn ClassifierDiagnosticPort>, ControlReadError> {
        let repository = self.store.control_repository();
        let digest = current_digest(repository, service.id(), service.revision())?
            .ok_or(ControlReadError::Denied)?;
        if CanonicalDigest::of(service).map_err(|_| ControlReadError::Corrupt)? != digest
            || expected.is_some_and(|expected| expected != &digest)
        {
            return Err(ControlReadError::SnapshotChanged);
        }
        let credentials = credentials::SavedCredentials::prepare(
            self.store.clone(),
            service.clone(),
            self.credential_ttl_ms,
        )?;
        let mut ports = ProductionPorts::with_publication_feed(Arc::new(NoPublication));
        ports.runtime_state =
            Arc::new(hiroute_gateway::ports::InMemoryRuntimeStateStore::default());
        ports.native_network = credentials.network(self.environment.clone())?;
        ports.credentials = Arc::new(credentials);
        // Recheck the saved version immediately before dispatch. Neither this
        // factory nor its runtime can publish configuration or start a listener.
        let repository = repository.clone();
        Ok(crate::classifier_diagnostic::classifier_diagnostic(
            ports,
            self.replay_root.clone(),
            self.diagnostics.clone(),
            move |id, revision| current_digest(&repository, id, revision),
        ))
    }
}
impl ClassifierDiagnosticPort for ManagementProbe {
    fn test_decision_service_v2(
        &self,
        service: &DecisionServiceRecord,
        digest: &CanonicalDigest,
    ) -> Result<DecisionServiceTestResultV2, ControlReadError> {
        self.prepare(service, Some(digest))?
            .test_decision_service_v2(service, digest)
    }
    fn test_decision_service_v3(
        &self,
        service: &DecisionServiceRecord,
        digest: &CanonicalDigest,
    ) -> Result<DecisionServiceTestResultV3, ControlReadError> {
        self.prepare(service, Some(digest))?
            .test_decision_service_v3(service, digest)
    }
    fn test_classifier_decision(
        &self,
        request: &ClassifierDecisionTestRequestV1,
    ) -> Result<ClassifierDecisionTestResultV1, ControlReadError> {
        let record = match &request.classifier {
            ComplexityClassifierModeV1::DecisionService { service } => {
                DecisionServiceRecord::V1((**service).clone())
            }
            ComplexityClassifierModeV1::DecisionServiceV2 { service } => {
                DecisionServiceRecord::V2((**service).clone())
            }
            ComplexityClassifierModeV1::DecisionServiceV3 { service } => {
                DecisionServiceRecord::V3((**service).clone())
            }
            ComplexityClassifierModeV1::LocalRules => return Err(ControlReadError::Denied),
        };
        self.prepare(&record, None)?
            .test_classifier_decision(request)
    }
}
fn current_digest(
    repository: &PgControlRepository,
    id: &str,
    revision: u64,
) -> Result<Option<CanonicalDigest>, ControlReadError> {
    repository
        .saved_decision_service(id, revision)
        .map_err(read_error)?
        .map(|record| CanonicalDigest::of(&record).map_err(|_| ControlReadError::Corrupt))
        .transpose()
}

struct NoPublication;
impl RuntimePublicationFeed for NoPublication {
    fn pin(&self) -> Option<Arc<PublishedGatewayPublication>> {
        None
    }
}

fn capture_environment() -> Result<NativeProxyEnvironmentV1, NativeNetworkErrorV1> {
    let environment = hiroute_host_runtime::ServiceProxyEnvironment::capture(std::env::vars_os())
        .map_err(|_| NativeNetworkErrorV1::InvalidEnvironment)?;
    NativeProxyEnvironmentV1::from_variables(
        format!("enterprise-management/{}", std::process::id()),
        environment.variables().map(|(key, value)| {
            (
                key.to_string_lossy().into_owned(),
                value.to_string_lossy().into_owned(),
            )
        }),
    )
}
fn read_error(error: hiroute_domain::PortError) -> ControlReadError {
    use hiroute_domain::PortErrorCode;
    match error.code {
        PortErrorCode::Conflict => ControlReadError::SnapshotChanged,
        PortErrorCode::NotFound => ControlReadError::NotFound,
        PortErrorCode::PermissionDenied => ControlReadError::Denied,
        PortErrorCode::Corrupt | PortErrorCode::InvalidData => ControlReadError::Corrupt,
        _ => ControlReadError::Unavailable,
    }
}
