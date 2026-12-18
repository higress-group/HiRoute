//! The closed diagnostic event vocabulary.
//!
//! Events are grouped by the execution path they describe. Every event payload is a Rust
//! enum/struct with an exhaustive field list: there is no generic map, `serde_json::Value`
//! or free-form message channel, so a call site cannot smuggle request bodies, prompts,
//! tool arguments, credentials, raw third-party output or panic payloads into a record.

mod common;
mod content;
mod control;
mod cpa;
mod cpa_control;
mod cpa_model_discovery;
mod decision;
mod model;
mod native_completion;
mod native_routing;
mod observation;
mod protected_channel;
mod request_failure;
mod request_projection;
mod request_timing;
mod startup;
mod system;
mod worker;

use serde::{Deserialize, Serialize};

use crate::level::DiagnosticLevel;

pub use common::*;
pub use content::*;
pub use control::*;
pub use cpa::*;
pub use cpa_control::*;
pub use cpa_model_discovery::*;
pub use decision::*;
pub use model::*;
pub use native_completion::*;
pub use native_routing::*;
pub use observation::*;
pub use protected_channel::*;
pub use request_failure::*;
pub use request_projection::*;
pub use request_timing::*;
pub use startup::*;
pub use system::*;
pub use worker::*;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticEvent {
    AgentReadTiming(crate::agent_read::AgentReadTiming),
    PublicationTiming(crate::publication::PublicationTiming),
    ProcessStart(ProcessStart),
    StartupEnd(StartupEnd),
    StageBegin(StageBegin),
    StageEnd(StageEnd),
    StageProgress(StageProgress),
    ReadyRead(ReadyIo),
    ReadyWrite(ReadyIo),
    ChildExit(ChildExit),
    PanicObserved(PanicObserved),
    LevelApplied(LevelApplied),
    DiagnosticsDegraded(DiagnosticsDegraded),
    DroppedSummary(DroppedSummary),
    WriterStats(WriterStats),
    CorrelationLink(CorrelationLink),
    ActionEnd(ActionEnd),
    Confirmation(ConfirmationEvent),
    Preview(PreviewEvent),
    Apply(ApplyEvent),
    ControlCallEnd(ControlCallEnd),
    ProductReadEnd(ProductReadEnd),
    DecisionConsoleEnd(DecisionConsoleEnd),
    DecisionTestEnd(DecisionTestEnd),
    DecisionProbeEnd(DecisionProbeEnd),
    DecisionExchangeFailure(DecisionExchangeFailure),
    ControlStage(ControlStage),
    ProtectedExchange(ProtectedExchange),
    RequestBegin(RequestBegin),
    RequestEnd(RequestEnd),
    RequestExecutionFailure(RequestExecutionFailure),
    AttemptPreparationFailure(RequestExecutionFailure),
    RequestTimingSummary(RequestTimingSummary),
    RouteSelected(RouteSelected),
    AttemptBegin(AttemptBegin),
    AttemptEnd(AttemptEnd),
    UpstreamWire(UpstreamWire),
    ReasoningCleanup(ReasoningCleanup),
    RequestProjection(RequestProjection),
    ResponseFailure(ResponseFailure),
    NativeCompletionUnknown(NativeCompletionUnknown),
    NativeReasoningSummaryDrift(NativeReasoningSummaryDrift),
    NativeRoutingEvidence(NativeRoutingEvidence),
    Fallback(Fallback),
    SemanticCommit(SemanticCommit),
    RequestCancel(RequestCancel),
    RequestTimeout(RequestTimeout),
    ModelStage(ModelStage),
    ContentCaptureEnd(ContentCaptureEnd),
    SpillBegin(SpillBegin),
    IntegrityFailure(IntegrityFailure),
    ObservationGap(ObservationGap),
    SinkNack(SinkNack),
    ProjectionRejected(ProjectionRejected),
    WriterHealth(WriterHealth),
    InstallCheckEnd(InstallCheckEnd),
    RunAdmission(RunAdmission),
    WorkerLifecycle(WorkerLifecycle),
    TaskLifecycle(TaskLifecycle),
    WorkerStage(WorkerStage),
    CpaLifecycle(CpaLifecycle),
    CredentialLease(CredentialLease),
    CpaStage(CpaStage),
    CpaControl(CpaControl),
    CpaModelDiscovery(CpaModelDiscovery),
}

impl DiagnosticEvent {
    /// Severity of this event. Failures are `error`/`warn` so that they survive an `info`
    /// threshold; routine stage detail is `debug`.
    pub fn level(&self) -> DiagnosticLevel {
        use DiagnosticLevel::{Debug, Error, Info, Warn};
        match self {
            DiagnosticEvent::ProcessStart(_) | DiagnosticEvent::ChildExit(_) => Info,
            DiagnosticEvent::StartupEnd(end) => match end.outcome {
                StartupOutcome::Success => Info,
                StartupOutcome::Failure { .. } => Error,
                StartupOutcome::Cancelled => Warn,
            },
            DiagnosticEvent::AgentReadTiming(_)
            | DiagnosticEvent::PublicationTiming(_)
            | DiagnosticEvent::StageBegin(_)
            | DiagnosticEvent::StageEnd(_)
            | DiagnosticEvent::StageProgress(_) => Debug,
            DiagnosticEvent::ReadyRead(io) | DiagnosticEvent::ReadyWrite(io) => {
                if io.ok {
                    Info
                } else {
                    Error
                }
            }
            DiagnosticEvent::PanicObserved(_) => Error,
            DiagnosticEvent::LevelApplied(_) => Info,
            DiagnosticEvent::DiagnosticsDegraded(_) => Warn,
            DiagnosticEvent::DroppedSummary(summary) => {
                if summary.dropped_events > 0 {
                    Warn
                } else {
                    Debug
                }
            }
            DiagnosticEvent::WriterStats(stats) => {
                if stats.write_failures > 0 || stats.lost_at_shutdown > 0 {
                    Warn
                } else {
                    Debug
                }
            }
            DiagnosticEvent::CorrelationLink(_) => Debug,
            DiagnosticEvent::ActionEnd(_) => Info,
            DiagnosticEvent::Confirmation(_)
            | DiagnosticEvent::Preview(_)
            | DiagnosticEvent::Apply(_) => Debug,
            DiagnosticEvent::ControlCallEnd(call) => {
                if call.error.is_some() {
                    Warn
                } else {
                    Info
                }
            }
            DiagnosticEvent::ControlStage(_) => Debug,
            DiagnosticEvent::ProductReadEnd(read) => {
                if read.error.is_some() {
                    Warn
                } else {
                    Debug
                }
            }
            DiagnosticEvent::DecisionConsoleEnd(end) => {
                if end.error.is_some() {
                    Warn
                } else {
                    Debug
                }
            }
            DiagnosticEvent::DecisionTestEnd(end) => {
                if end.failure.is_some() {
                    Warn
                } else {
                    Debug
                }
            }
            DiagnosticEvent::DecisionProbeEnd(end) => {
                if end.passed {
                    Info
                } else {
                    Warn
                }
            }
            DiagnosticEvent::DecisionExchangeFailure(_) => Warn,
            DiagnosticEvent::ProtectedExchange(exchange) => {
                if exchange.error.is_some() {
                    Warn
                } else {
                    Debug
                }
            }
            DiagnosticEvent::RequestBegin(_)
            | DiagnosticEvent::RequestTimingSummary(_)
            | DiagnosticEvent::RouteSelected(_)
            | DiagnosticEvent::AttemptBegin(_) => Info,
            DiagnosticEvent::RequestEnd(end) => match end.outcome {
                RequestOutcome::Completed => Info,
                _ => Warn,
            },
            DiagnosticEvent::RequestExecutionFailure(_)
            | DiagnosticEvent::AttemptPreparationFailure(_) => Warn,
            DiagnosticEvent::AttemptEnd(end) => match end.outcome {
                AttemptOutcome::Completed
                    if end.provider_result == Some(WireModelResult::Unknown) =>
                {
                    Warn
                }
                AttemptOutcome::Completed => Info,
                _ => Warn,
            },
            DiagnosticEvent::Fallback(_)
            | DiagnosticEvent::RequestCancel(_)
            | DiagnosticEvent::RequestTimeout(_) => Warn,
            DiagnosticEvent::SemanticCommit(_) => Info,
            DiagnosticEvent::ModelStage(_) => Debug,
            DiagnosticEvent::UpstreamWire(wire) => match wire.phase {
                UpstreamWirePhase::Failure => Warn,
                _ => Debug,
            },
            DiagnosticEvent::ReasoningCleanup(_) => Warn,
            DiagnosticEvent::RequestProjection(_) => Warn,
            DiagnosticEvent::ResponseFailure(_) => Warn,
            DiagnosticEvent::NativeCompletionUnknown(_) => Warn,
            DiagnosticEvent::NativeReasoningSummaryDrift(_) => Info,
            DiagnosticEvent::NativeRoutingEvidence(_) => Debug,
            DiagnosticEvent::ContentCaptureEnd(end) => match end.outcome {
                CaptureOutcome::Success => Info,
                CaptureOutcome::Abort => Warn,
            },
            DiagnosticEvent::SpillBegin(_) => Info,
            DiagnosticEvent::IntegrityFailure(_) => Error,
            DiagnosticEvent::ObservationGap(_)
            | DiagnosticEvent::SinkNack(_)
            | DiagnosticEvent::ProjectionRejected(_) => Warn,
            DiagnosticEvent::WriterHealth(_) => Debug,
            DiagnosticEvent::InstallCheckEnd(end) => match end.outcome {
                OutcomeKind::Completed => Info,
                _ => Warn,
            },
            DiagnosticEvent::RunAdmission(admission) => match admission.outcome {
                AdmissionOutcome::Admitted => Info,
                _ => Warn,
            },
            DiagnosticEvent::WorkerLifecycle(_)
            | DiagnosticEvent::TaskLifecycle(_)
            | DiagnosticEvent::CpaLifecycle(_)
            | DiagnosticEvent::CredentialLease(_) => Info,
            DiagnosticEvent::WorkerStage(_) | DiagnosticEvent::CpaStage(_) => Debug,
            DiagnosticEvent::CpaControl(control) => match control.outcome {
                CpaStageOutcome::Failed { .. } => Warn,
                _ => Debug,
            },
            DiagnosticEvent::CpaModelDiscovery(discovery) => match &discovery.observation {
                CpaDiscoveryObservation::Observed { attempt, .. }
                    if matches!(
                        attempt.outcome,
                        CpaDiscoveryOutcome::Failed | CpaDiscoveryOutcome::Discarded
                    ) || attempt.reason.is_some() =>
                {
                    Warn
                }
                CpaDiscoveryObservation::Unavailable {
                    reason:
                        CpaDiscoveryUnavailable::InvalidMetadata
                        | CpaDiscoveryUnavailable::ObservationLimit,
                } => Warn,
                _ => Debug,
            },
        }
    }

    /// Configuration evidence rather than a business record: the level this process applied
    /// is what makes every other record judgeable, so it is kept even when the level it
    /// reports filters records of its own severity. It is still one typed event on the same
    /// bounded queue, and its record keeps its `info` severity.
    pub fn bypasses_level_filter(&self) -> bool {
        matches!(self, DiagnosticEvent::LevelApplied(_))
    }

    /// Stable event name used in JSON and by tests.
    pub fn kind(&self) -> &'static str {
        match self {
            DiagnosticEvent::AgentReadTiming(_) => "agent_read_timing",
            DiagnosticEvent::PublicationTiming(_) => "publication_timing",
            DiagnosticEvent::ProcessStart(_) => "process_start",
            DiagnosticEvent::StartupEnd(_) => "startup_end",
            DiagnosticEvent::StageBegin(_) => "stage_begin",
            DiagnosticEvent::StageEnd(_) => "stage_end",
            DiagnosticEvent::StageProgress(_) => "stage_progress",
            DiagnosticEvent::ReadyRead(_) => "ready_read",
            DiagnosticEvent::ReadyWrite(_) => "ready_write",
            DiagnosticEvent::ChildExit(_) => "child_exit",
            DiagnosticEvent::PanicObserved(_) => "panic_observed",
            DiagnosticEvent::LevelApplied(_) => "level_applied",
            DiagnosticEvent::DiagnosticsDegraded(_) => "diagnostics_degraded",
            DiagnosticEvent::DroppedSummary(_) => "dropped_summary",
            DiagnosticEvent::WriterStats(_) => "writer_stats",
            DiagnosticEvent::CorrelationLink(_) => "correlation_link",
            DiagnosticEvent::ActionEnd(_) => "action_end",
            DiagnosticEvent::Confirmation(_) => "confirmation",
            DiagnosticEvent::Preview(_) => "preview",
            DiagnosticEvent::Apply(_) => "apply",
            DiagnosticEvent::ControlCallEnd(_) => "control_call_end",
            DiagnosticEvent::ProductReadEnd(_) => "product_read_end",
            DiagnosticEvent::DecisionConsoleEnd(_) => "decision_console_end",
            DiagnosticEvent::DecisionTestEnd(_) => "decision_test_end",
            DiagnosticEvent::DecisionProbeEnd(_) => "decision_probe_end",
            DiagnosticEvent::DecisionExchangeFailure(_) => "decision_exchange_failure",
            DiagnosticEvent::ControlStage(_) => "control_stage",
            DiagnosticEvent::ProtectedExchange(_) => "protected_exchange",
            DiagnosticEvent::RequestBegin(_) => "request_begin",
            DiagnosticEvent::RequestEnd(_) => "request_end",
            DiagnosticEvent::RequestExecutionFailure(_) => "request_execution_failure",
            DiagnosticEvent::AttemptPreparationFailure(_) => "attempt_preparation_failure",
            DiagnosticEvent::RequestTimingSummary(_) => "request_timing_summary",
            DiagnosticEvent::RouteSelected(_) => "route_selected",
            DiagnosticEvent::AttemptBegin(_) => "attempt_begin",
            DiagnosticEvent::AttemptEnd(_) => "attempt_end",
            DiagnosticEvent::UpstreamWire(_) => "upstream_wire",
            DiagnosticEvent::ReasoningCleanup(_) => "reasoning_cleanup",
            DiagnosticEvent::RequestProjection(_) => "request_projection",
            DiagnosticEvent::ResponseFailure(_) => "response_failure",
            DiagnosticEvent::NativeCompletionUnknown(_) => "native_completion_unknown",
            DiagnosticEvent::NativeReasoningSummaryDrift(_) => "native_reasoning_summary_drift",
            DiagnosticEvent::NativeRoutingEvidence(_) => "native_routing_evidence",
            DiagnosticEvent::Fallback(_) => "fallback",
            DiagnosticEvent::SemanticCommit(_) => "semantic_commit",
            DiagnosticEvent::RequestCancel(_) => "request_cancel",
            DiagnosticEvent::RequestTimeout(_) => "request_timeout",
            DiagnosticEvent::ModelStage(_) => "model_stage",
            DiagnosticEvent::ContentCaptureEnd(_) => "content_capture_end",
            DiagnosticEvent::SpillBegin(_) => "spill_begin",
            DiagnosticEvent::IntegrityFailure(_) => "integrity_failure",
            DiagnosticEvent::ObservationGap(_) => "observation_gap",
            DiagnosticEvent::SinkNack(_) => "sink_nack",
            DiagnosticEvent::ProjectionRejected(_) => "projection_rejected",
            DiagnosticEvent::WriterHealth(_) => "writer_health",
            DiagnosticEvent::InstallCheckEnd(_) => "install_check_end",
            DiagnosticEvent::RunAdmission(_) => "run_admission",
            DiagnosticEvent::WorkerLifecycle(_) => "worker_lifecycle",
            DiagnosticEvent::TaskLifecycle(_) => "task_lifecycle",
            DiagnosticEvent::WorkerStage(_) => "worker_stage",
            DiagnosticEvent::CpaLifecycle(_) => "cpa_lifecycle",
            DiagnosticEvent::CredentialLease(_) => "credential_lease",
            DiagnosticEvent::CpaStage(_) => "cpa_stage",
            DiagnosticEvent::CpaControl(_) => "cpa_control",
            DiagnosticEvent::CpaModelDiscovery(_) => "cpa_model_discovery",
        }
    }
}
