//! Safe diagnostics for the decision service's real transport path.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use hiroute_diagnostics::{
    context::DiagnosticContext,
    correlation::CorrelationDomain,
    event::{
        DecisionExchangeFailure, DecisionExchangePhase as Phase, DiagnosticEvent, UpstreamWire,
        UpstreamWirePhase, WireHttpProtocol, WireProviderError, WireRequestKind,
    },
    identity::CorrelationToken,
};
use hiroute_gateway_core::runtime::attempt::{AttemptError, ProxyFailurePhase};
use hiroute_gateway_core::transport::HttpProtocol;
use http::{HeaderMap, StatusCode};

use super::{
    CLASSIFIER_DIAGNOSTIC_LATEST_USER, CallFailure, ClassificationError, ClassifierDiagnosticError,
    DecisionFailureV1, FailureKind,
};
use crate::server::core_runtime::model_ir::{
    CanonicalMessage, ContentPart, MODEL_REQUEST_IR_SCHEMA, MessageRole, ModelRequestIRV1,
    RequestedReasoningControl, ToolChoice,
};
use crate::server::core_runtime::observation::wire_diagnostic;
use crate::server::request_plan::IngressProtocol;

static NEXT_CALL: AtomicU64 = AtomicU64::new(1);

pub(super) struct CallDiagnostic {
    context: DiagnosticContext,
    final_event: UpstreamWire,
    service_token: Option<CorrelationToken>,
    phase: Phase,
    started: Instant,
    finished: bool,
}

// One probe can try several admitted credentials. Each exchange keeps its own
// request token and child span; concurrent probes of one revision stay distinguishable.
tokio::task_local! { static PROBE: DiagnosticContext; }

impl super::ProductionGatewayRuntime {
    pub async fn test_classifier_probe(
        &self,
        mode: &hiroute_domain::ComplexityClassifierModeV1,
        context: &DiagnosticContext,
    ) -> (
        Result<super::ClassifierDiagnosticOutcome, ClassifierDiagnosticError>,
        Option<hiroute_domain::CanonicalDigest>,
        Option<super::ClassifierNetworkDiagnostic>,
    ) {
        PROBE
            .scope(
                context.clone(),
                self.test_classifier_decision_with_network(mode),
            )
            .await
    }
}

impl CallDiagnostic {
    pub(super) fn new(
        context: DiagnosticContext,
        service: Option<&hiroute_domain::DecisionServiceRevisionV1>,
    ) -> Self {
        let context = PROBE.try_with(DiagnosticContext::child).unwrap_or(context);
        let mut final_event = wire_diagnostic::response(&HeaderMap::new(), 0, &context);
        final_event.http_status = None;
        final_event.request_kind = Some(WireRequestKind::DecisionService);
        final_event.request_token = context.token(
            CorrelationDomain::Decision,
            &NEXT_CALL.fetch_add(1, Ordering::Relaxed).to_string(),
        );
        final_event.phase = UpstreamWirePhase::Failure;
        final_event.provider_error = Some(WireProviderError::Unknown);
        let service_token = service.and_then(|service| {
            context
                .handle()
                .decision_service_token(&service.id, service.revision)
        });
        Self {
            context,
            final_event,
            service_token,
            phase: Phase::RequestPreparation,
            started: Instant::now(),
            finished: false,
        }
    }

    pub(super) fn phase(&mut self, phase: Phase) {
        self.phase = phase;
    }

    pub(super) fn inactive(&mut self, error: &ClassificationError) {
        match error {
            ClassificationError::Deadline => self.phase(Phase::Deadline),
            ClassificationError::Cancelled => self.phase(Phase::Cancelled),
            _ => {}
        }
    }

    pub(super) fn attempt_failed(&mut self, error: &AttemptError) {
        self.phase = match error {
            AttemptError::Proxy(ProxyFailurePhase::Connect) => Phase::ProxyConnect,
            AttemptError::Proxy(ProxyFailurePhase::Tls) => Phase::ProxyTls,
            AttemptError::Proxy(ProxyFailurePhase::Authentication) => Phase::ProxyAuthentication,
            AttemptError::Proxy(ProxyFailurePhase::Negotiation) => Phase::ProxyNegotiation,
            AttemptError::Proxy(ProxyFailurePhase::UpstreamTls) => Phase::UpstreamTls,
            AttemptError::ConnectFailed => Phase::Connect,
            AttemptError::ConnectTimeout => Phase::ConnectTimeout,
            AttemptError::RequestWriteTimeout => Phase::RequestWriteTimeout,
            AttemptError::FirstByteTimeout => Phase::FirstByteTimeout,
            AttemptError::StreamIdleTimeout => Phase::ResponseIdleTimeout,
            AttemptError::DeadlineExceeded => Phase::Deadline,
            AttemptError::Cancelled => Phase::Cancelled,
            AttemptError::Transport(_) if self.final_event.http_protocol.is_none() => {
                Phase::Connect
            }
            _ => Phase::Transport,
        };
        self.failure(match self.phase {
            Phase::ConnectTimeout
            | Phase::RequestWriteTimeout
            | Phase::FirstByteTimeout
            | Phase::ResponseIdleTimeout
            | Phase::Deadline => CallFailure::Timeout,
            _ => CallFailure::Unavailable,
        });
    }

    pub(super) fn prepared(&mut self, headers: &HeaderMap, template: &[u8]) {
        if self.context.handle().level().is_none() {
            return;
        }
        let mut event = wire_diagnostic::request(headers, template);
        event.request_token = self.final_event.request_token;
        event.request_kind = Some(WireRequestKind::DecisionService);
        self.final_event.native_model = event.native_model.clone();
        self.final_event.request_reasoning = event.request_reasoning.clone();
        self.context.emit(DiagnosticEvent::UpstreamWire(event));
    }

    pub(super) fn protocol(&mut self, protocol: Option<HttpProtocol>) {
        self.final_event.http_protocol = protocol.map(|protocol| match protocol {
            HttpProtocol::Http1 => WireHttpProtocol::Http1,
            HttpProtocol::Http2 => WireHttpProtocol::Http2,
        });
    }

    pub(super) fn response(&mut self, headers: &HeaderMap, status: StatusCode) {
        let mut event = wire_diagnostic::response(headers, status.as_u16(), &self.context);
        event.request_kind = Some(WireRequestKind::DecisionService);
        event.request_token = self.final_event.request_token;
        event.http_protocol = self.final_event.http_protocol;
        self.final_event.http_status = event.http_status;
        self.final_event.upstream_request_token = event.upstream_request_token;
        self.final_event.provider_error = event.provider_error.or(Some(WireProviderError::Unknown));
        self.context.emit(DiagnosticEvent::UpstreamWire(event));
    }

    pub(super) fn failure(&mut self, failure: CallFailure) {
        self.final_event.provider_error = Some(match failure.diagnostic().detail().kind {
            FailureKind::Timeout => WireProviderError::Timeout,
            FailureKind::InputRejected | FailureKind::ContextLimit => {
                WireProviderError::InputRejected
            }
            FailureKind::AuthenticationRejected => WireProviderError::AuthenticationRejected,
            FailureKind::RateLimited => WireProviderError::RateLimited,
            FailureKind::EndpointRejected => WireProviderError::EndpointRejected,
            FailureKind::InvalidOutput => WireProviderError::InvalidOutput,
            _ => WireProviderError::UpstreamUnavailable,
        });
    }

    pub(super) fn finish(&mut self, failure: Option<CallFailure>) {
        match failure {
            Some(failure) => self.failure(failure),
            None => {
                self.final_event.phase = UpstreamWirePhase::Completed;
                self.final_event.provider_error = None;
            }
        }
        self.emit_terminal();
        self.finished = true;
    }

    fn emit_terminal(&self) {
        self.context
            .emit(DiagnosticEvent::UpstreamWire(self.final_event.clone()));
        if self.final_event.phase == UpstreamWirePhase::Failure {
            self.context.emit(DiagnosticEvent::DecisionExchangeFailure(
                DecisionExchangeFailure {
                    request_token: self.final_event.request_token,
                    service_token: self.service_token,
                    phase: self.phase,
                    elapsed_ms: self.started.elapsed().as_millis() as u64,
                },
            ));
        }
    }
}

impl Drop for CallDiagnostic {
    fn drop(&mut self) {
        if !self.finished {
            self.emit_terminal();
        }
    }
}

pub(super) fn classifier_response_failure(status: StatusCode, body: &[u8]) -> CallFailure {
    if matches!(
        status,
        StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY
    ) && let Ok(value) = serde_json::from_slice::<serde_json::Value>(body)
    {
        let error = value.get("error").unwrap_or(&value);
        if matches!(
            error.get("code").and_then(serde_json::Value::as_str),
            Some("context_length_exceeded" | "context_window_exceeded")
        ) {
            return http_failure(status, FailureKind::ContextLimit);
        }
        if status == StatusCode::BAD_REQUEST
            && error.get("message").and_then(serde_json::Value::as_str)
                == Some("Workspace endpoint is invalid.")
        {
            return http_failure(status, FailureKind::EndpointRejected);
        }
    }
    classifier_status_failure(status)
}

pub(super) fn classifier_status_failure(status: StatusCode) -> CallFailure {
    let kind = match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => FailureKind::AuthenticationRejected,
        StatusCode::TOO_MANY_REQUESTS => FailureKind::RateLimited,
        StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED => FailureKind::EndpointRejected,
        status if status.is_server_error() => FailureKind::UpstreamError,
        status if status.is_client_error() => FailureKind::InputRejected,
        _ => FailureKind::InvalidOutput,
    };
    http_failure(status, kind)
}

fn http_failure(status: StatusCode, kind: FailureKind) -> CallFailure {
    CallFailure::Http(DecisionFailureV1 {
        kind,
        http_status: Some(status.as_u16()),
    })
}

pub(super) fn diagnostic_request() -> ModelRequestIRV1 {
    ModelRequestIRV1 {
        native_body: None,
        native_only: false,
        native_only_for_chat_sampling: false,
        responses_client_tool_search: false,
        native_history: None,
        schema_version: MODEL_REQUEST_IR_SCHEMA.into(),
        ingress_protocol: IngressProtocol::Responses,
        responses_options: None,
        responses_item_ids: Default::default(),
        responses_item_statuses: Default::default(),
        served_model_id: "hiroute-classifier-diagnostic".into(),
        stream: false,
        instructions: Vec::new(),
        messages: vec![CanonicalMessage {
            role: MessageRole::User,
            content: vec![ContentPart::Text {
                text: CLASSIFIER_DIAGNOSTIC_LATEST_USER.into(),
            }],
            name: None,
        }],
        tools: Vec::new(),
        tool_namespaces: Vec::new(),
        responses_tool_order: Vec::new(),
        web_search: None,
        responses_search_history: Default::default(),
        responses_annotations: Default::default(),
        responses_message_phases: Default::default(),
        responses_internal_chat_message_metadata: Default::default(),
        responses_reasoning_history: Default::default(),
        tool_choice: ToolChoice::None,
        parallel_tool_calls: false,
        requested_reasoning: RequestedReasoningControl::absent(),
        requested_max_output_tokens: None,
        provider_state: Vec::new(),
    }
}

impl CallFailure {
    pub(super) fn diagnostic(self) -> ClassifierDiagnosticError {
        match self {
            Self::Timeout => ClassifierDiagnosticError::Timeout,
            Self::Unavailable => ClassifierDiagnosticError::Unavailable,
            Self::SourceDisabled => ClassifierDiagnosticError::SourceDisabled,
            Self::NoUsableCredentials => ClassifierDiagnosticError::NoUsableCredentials,
            Self::RejectedInput => ClassifierDiagnosticError::RejectedInput,
            Self::BudgetRejected(rejection)
                if rejection.reason == hiroute_domain::DecisionContextNoFitV1::MandatoryCore =>
            {
                ClassifierDiagnosticError::ContextLimit
            }
            Self::BudgetRejected(_) => ClassifierDiagnosticError::RejectedInput,
            Self::InvalidOutput => ClassifierDiagnosticError::InvalidOutput,
            Self::Http(failure) => ClassifierDiagnosticError::Http(failure),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn info_decision_failures_keep_closed_authentication_and_endpoint_causes() {
        let root = std::env::temp_dir().join(format!(
            "hiroute-info-decision-{}-{}",
            std::process::id(),
            crate::server::core_runtime::observation::unix_nanos()
        ));
        let runtime = hiroute_diagnostics::runtime::DiagnosticRuntime::start(
            hiroute_diagnostics::runtime::RuntimeConfig {
                root: root.clone(),
                role: hiroute_diagnostics::event::ProcessRole::Daemon,
                component: hiroute_diagnostics::record::Component::Gateway,
                parent_session_id: None,
                level_override: Some(hiroute_diagnostics::DiagnosticLevel::Info),
            },
        );
        for (status, failure) in [
            (
                StatusCode::UNAUTHORIZED,
                classifier_status_failure(StatusCode::UNAUTHORIZED),
            ),
            (
                StatusCode::NOT_FOUND,
                classifier_status_failure(StatusCode::NOT_FOUND),
            ),
        ] {
            let mut diagnostic = CallDiagnostic::new(runtime.port().handle().context(), None);
            diagnostic.prepared(
                &HeaderMap::new(),
                br#"{"model":"decision-model-preview","input":"private-decision-prompt"}"#,
            );
            diagnostic.protocol(Some(HttpProtocol::Http2));
            diagnostic.response(&HeaderMap::new(), status);
            diagnostic.phase(Phase::HttpRejected);
            diagnostic.finish(Some(failure));
        }
        {
            let mut diagnostic = CallDiagnostic::new(runtime.port().handle().context(), None);
            diagnostic.attempt_failed(&AttemptError::FirstByteTimeout);
        }
        runtime.shutdown();
        let log = std::fs::read_to_string(root.join("daemon/current.jsonl")).unwrap();
        for expected in [
            "authentication_rejected",
            "endpoint_rejected",
            "decision-model-preview",
            "http2",
            "decision_service",
            "decision_exchange_failure",
            "http_rejected",
            "first_byte_timeout",
        ] {
            assert!(log.contains(expected), "{expected}: {log}");
        }
        assert!(!log.contains("private-decision-prompt"), "{log}");
        assert!(!log.contains("\"phase\":\"request\""), "{log}");
        std::fs::remove_dir_all(root).unwrap();
    }
}
