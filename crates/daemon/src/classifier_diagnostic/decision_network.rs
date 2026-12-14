//! One production diagnostic and its admitted network/credential projections.
use hiroute_application_api::{
    DecisionFailureCodeV2 as Failure, DecisionServiceTestResultSchemaV2,
    DecisionServiceTestResultSchemaV3, DecisionServiceTestResultV2, DecisionServiceTestResultV3,
    DecisionTestOutcomeV2, NativeNetworkCheckEvidenceV1, NativeNetworkFailurePhaseV1 as Phase,
    NativeNetworkFailureV1,
};
use hiroute_domain::CanonicalDigest;
use hiroute_gateway::server::core_runtime::{
    ClassifierDiagnosticError as Error, ClassifierNetworkDiagnostic,
};

pub(super) fn project(
    failure: Option<Error>,
    admitted: Option<CanonicalDigest>,
    network: Option<ClassifierNetworkDiagnostic>,
    configuration_digest: &CanonicalDigest,
    duration_millis: u64,
) -> DecisionServiceTestResultV3 {
    let decision_failure = failure.and_then(|error| match error {
        Error::Http(detail) => Some(detail),
        Error::ContextLimit => Some(error.detail()),
        _ => None,
    });
    let failure_code = match failure {
        None => None,
        Some(Error::SourceDisabled) => Some(Failure::DecisionSourceDisabled),
        Some(Error::NoUsableCredentials) => Some(Failure::DecisionNoUsableCredentials),
        Some(Error::InvalidConfig | Error::Integrity) => {
            Some(Failure::DecisionInvalidConfiguration)
        }
        Some(Error::Timeout | Error::Cancelled) => Some(Failure::DecisionTimeout),
        Some(Error::Http(detail)) => {
            use hiroute_domain::DecisionFailureKindV1 as Kind;
            Some(match detail.kind {
                Kind::AuthenticationRejected => Failure::DecisionAuthenticationRejected,
                Kind::RateLimited => Failure::DecisionRateLimited,
                Kind::EndpointRejected | Kind::InputRejected | Kind::ContextLimit => {
                    Failure::DecisionInputRejected
                }
                Kind::InvalidOutput => Failure::DecisionMalformedOutput,
                Kind::BudgetExhausted => Failure::DecisionNoUsableCredentials,
                _ => Failure::DecisionTransportUnavailable,
            })
        }
        Some(Error::RejectedInput | Error::ContextLimit) => Some(Failure::DecisionInputRejected),
        Some(Error::InvalidOutput) => Some(Failure::DecisionMalformedOutput),
        Some(Error::Unavailable | Error::Resource) => Some(Failure::DecisionTransportUnavailable),
    };
    let (network, failure) = evidence(network);
    DecisionServiceTestResultV3 {
        schema: DecisionServiceTestResultSchemaV3::V3,
        check: DecisionServiceTestResultV2 {
            schema: DecisionServiceTestResultSchemaV2::V2,
            outcome: if failure_code.is_some() {
                DecisionTestOutcomeV2::Failed
            } else {
                DecisionTestOutcomeV2::Passed
            },
            failure_code,
            duration_millis: Some(duration_millis),
            tested_configuration_digest: configuration_digest.clone(),
            tested_credential_state_revision: admitted,
        },
        network,
        failure,
        decision_failure,
    }
}

fn evidence(
    diagnostic: Option<ClassifierNetworkDiagnostic>,
) -> (
    Option<NativeNetworkCheckEvidenceV1>,
    Option<NativeNetworkFailureV1>,
) {
    let Some(diagnostic) = diagnostic else {
        return (None, None);
    };
    let evidence = diagnostic
        .snapshot
        .source(&diagnostic.source_id)
        .ok()
        .and_then(|record| {
            hiroute_integrations::native_network_route_view_at_revision(
                &diagnostic.snapshot,
                &record.policy,
                &diagnostic.endpoint,
                record.network_revision,
            )
            .ok()
            .map(|route| NativeNetworkCheckEvidenceV1 {
                policy: record.policy.clone(),
                expected_network_revision: record.network_revision,
                route,
            })
        });
    let phase = diagnostic
        .failure
        .or_else(|| {
            evidence
                .as_ref()
                .and_then(|evidence| evidence.route.failure.as_ref().map(|failure| failure.phase))
        })
        .or_else(|| evidence.is_none().then_some(Phase::RouteUnavailable));
    let failure = phase.map(|phase| NativeNetworkFailureV1 {
        phase,
        code: "NATIVE_DECISION_NETWORK_FAILED".into(),
        retryable: !matches!(phase, Phase::ProxyAuth | Phase::UpstreamAuth),
    });
    (evidence, failure)
}
