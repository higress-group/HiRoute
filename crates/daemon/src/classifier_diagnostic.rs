//! Process-owned decision tests. Both roles use the same synthetic request, credential
//! admission, transport and response parser as the production classifier.
use std::{path::PathBuf, sync::Arc, time::Instant};

use hiroute_application::control::{ClassifierDiagnosticPort, ControlReadError};
use hiroute_application_api::{
    CLASSIFIER_DECISION_TEST_RESULT_SCHEMA_V1, ClassifierDecisionTestOutcomeV1,
    ClassifierDecisionTestRequestV1, ClassifierDecisionTestResultV1, DecisionServiceTestResultV2,
    DecisionServiceTestResultV3, HistoricalApplicabilityTestRequestV1,
    HistoricalApplicabilityTestResultV1,
};
use hiroute_diagnostics::{
    event::{DecisionProbeEnd, DecisionProbeSource, DiagnosticEvent, NativeIdentifier},
    runtime::DiagnosticsPort,
};
use hiroute_domain::{
    CanonicalDigest, ComplexityClassifierModeV1 as Mode, DecisionConnectionV1,
    DecisionConnectionV2, DecisionServiceRecord, DecisionServiceV1,
};
use hiroute_gateway::server::{
    composition::{ProductionPorts, PublicationPlannerInputAuthority},
    core_runtime::{
        ClassifierDiagnosticError, ClassifierDiagnosticOutcome, ClassifierNetworkDiagnostic,
        ProductionGatewayRuntime,
        observation::{GatewayObservation, GatewayObservationSinks, OtelContentPolicy},
    },
};

mod decision_network;
mod historical;

type TestableDigest =
    dyn Fn(&str, u64) -> Result<Option<CanonicalDigest>, ControlReadError> + Send + Sync;

enum Owner {
    RoleAll,
    Management(Box<TestableDigest>),
}

/// Construct the enterprise adapter in the management process. The workspace-bound
/// resolver returns the digest of the *current testable* saved connection at (id, revision),
/// or None when revoked, disabled or unknown. It must also enforce provider eligibility.
/// The enterprise ports own credential leases, cooldown/admission and source network policy.
/// No Gateway listener, control socket or external proxy service is started by this adapter.
pub fn classifier_diagnostic(
    ports: ProductionPorts,
    replay_root: PathBuf,
    diagnostics: DiagnosticsPort,
    resolve: impl Fn(&str, u64) -> Result<Option<CanonicalDigest>, ControlReadError>
    + Send
    + Sync
    + 'static,
) -> Arc<dyn ClassifierDiagnosticPort> {
    let observation = GatewayObservation::with_sinks_and_policy(
        false,
        0,
        GatewayObservationSinks::discard(),
        OtelContentPolicy::Disabled,
    )
    .with_diagnostics(diagnostics.clone());
    let runtime = ProductionGatewayRuntime::compose_with_replay_root(
        ports,
        Arc::new(PublicationPlannerInputAuthority),
        Arc::new(observation),
        Some(replay_root),
    );
    Arc::new(ProcessClassifierDiagnostic {
        runtime: Arc::new(runtime),
        diagnostics,
        owner: Owner::Management(Box::new(resolve)),
    })
}

pub(crate) struct ProcessClassifierDiagnostic {
    runtime: Arc<ProductionGatewayRuntime>,
    diagnostics: DiagnosticsPort,
    owner: Owner,
}

struct ProbeResult {
    result: Result<ClassifierDiagnosticOutcome, ClassifierDiagnosticError>,
    admitted: Option<CanonicalDigest>,
    network: Option<ClassifierNetworkDiagnostic>,
    duration_millis: u64,
}

impl ProcessClassifierDiagnostic {
    pub(crate) fn role_all(
        runtime: Arc<ProductionGatewayRuntime>,
        diagnostics: DiagnosticsPort,
    ) -> Self {
        Self {
            runtime,
            diagnostics,
            owner: Owner::RoleAll,
        }
    }

    fn probe(
        &self,
        service: &DecisionServiceRecord,
        expected: Option<&CanonicalDigest>,
    ) -> Result<ProbeResult, ControlReadError> {
        let source = match &self.owner {
            Owner::RoleAll => DecisionProbeSource::RoleAll,
            Owner::Management(resolve) => {
                let saved =
                    resolve(service.id(), service.revision())?.ok_or(ControlReadError::Denied)?;
                let actual = CanonicalDigest::of(service).map_err(|_| ControlReadError::Corrupt)?;
                if actual != saved || expected.is_some_and(|digest| digest != &actual) {
                    return Err(ControlReadError::SnapshotChanged);
                }
                DecisionProbeSource::Management
            }
        };
        let mode = match service {
            DecisionServiceRecord::V1(service) => Mode::DecisionService {
                service: Box::new(service.clone()),
            },
            DecisionServiceRecord::V2(service) => Mode::DecisionServiceV2 {
                service: Box::new(service.clone()),
            },
            DecisionServiceRecord::V3(service) => Mode::DecisionServiceV3 {
                service: Box::new(service.clone()),
            },
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| ControlReadError::Unavailable)?;
        let started = Instant::now();
        let span = self.diagnostics.handle().context();
        let (result, admitted, network) =
            runtime.block_on(self.runtime.test_classifier_probe(&mode, &span));
        let duration_millis = started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
        let native = match service {
            DecisionServiceRecord::V1(DecisionServiceV1 {
                connection:
                    DecisionConnectionV1::SystemOne {
                        provider, model, ..
                    },
                ..
            }) => Some((provider, model)),
            _ => match service.versioned_connection() {
                Some(DecisionConnectionV2::Native {
                    provider, model, ..
                }) => Some((provider, model)),
                _ => None,
            },
        };
        span.emit(DiagnosticEvent::DecisionProbeEnd(DecisionProbeEnd {
            source,
            service_token: span
                .handle()
                .decision_service_token(service.id(), service.revision()),
            provider: native.and_then(|(provider, _)| NativeIdentifier::new(provider)),
            model: native.and_then(|(_, model)| NativeIdentifier::new(model)),
            passed: result.is_ok(),
            elapsed_ms: duration_millis,
        }));
        Ok(ProbeResult {
            result,
            admitted,
            network,
            duration_millis,
        })
    }
}

impl ClassifierDiagnosticPort for ProcessClassifierDiagnostic {
    fn test_decision_service_v2(
        &self,
        service: &DecisionServiceRecord,
        digest: &CanonicalDigest,
    ) -> Result<DecisionServiceTestResultV2, ControlReadError> {
        self.test_decision_service_v3(service, digest)
            .map(|result| result.check)
    }

    fn test_decision_service_v3(
        &self,
        service: &DecisionServiceRecord,
        digest: &CanonicalDigest,
    ) -> Result<DecisionServiceTestResultV3, ControlReadError> {
        let probe = self.probe(service, Some(digest))?;
        Ok(decision_network::project(
            probe.result.err(),
            probe.admitted,
            probe.network,
            digest,
            probe.duration_millis,
        ))
    }

    fn test_classifier_decision(
        &self,
        request: &ClassifierDecisionTestRequestV1,
    ) -> Result<ClassifierDecisionTestResultV1, ControlReadError> {
        let record = match &request.classifier {
            Mode::DecisionService { service } => {
                Some(DecisionServiceRecord::V1((**service).clone()))
            }
            Mode::DecisionServiceV2 { service } => {
                Some(DecisionServiceRecord::V2((**service).clone()))
            }
            Mode::DecisionServiceV3 { service } => {
                Some(DecisionServiceRecord::V3((**service).clone()))
            }
            Mode::LocalRules => None,
        };
        let result = match record {
            Some(record) => self.probe(&record, None)?.result,
            None => Err(ClassifierDiagnosticError::InvalidConfig),
        };
        Ok(match result {
            Ok(outcome) => ClassifierDecisionTestResultV1 {
                schema: CLASSIFIER_DECISION_TEST_RESULT_SCHEMA_V1.into(),
                outcome: ClassifierDecisionTestOutcomeV1::Passed,
                branch_id: Some(outcome.branch_id),
                duration_millis: Some(outcome.duration_millis),
                failure_code: None,
            },
            Err(error) => ClassifierDecisionTestResultV1 {
                schema: CLASSIFIER_DECISION_TEST_RESULT_SCHEMA_V1.into(),
                outcome: ClassifierDecisionTestOutcomeV1::Failed,
                branch_id: None,
                duration_millis: None,
                failure_code: Some(error.code().into()),
            },
        })
    }

    fn test_classifier_c(
        &self,
        request: &HistoricalApplicabilityTestRequestV1,
        service: &DecisionServiceV1,
    ) -> Result<HistoricalApplicabilityTestResultV1, ControlReadError> {
        match self.owner {
            Owner::RoleAll => historical::test(&self.runtime, request, service),
            Owner::Management(_) => Err(ControlReadError::Unavailable),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
