use hiroute_domain::{
    AgentPlanId, CHANGE_SPEC_SCHEMA_V1, CanonicalDigest, ChangeSpecV1, ContentMode,
    ModelSwitchFilter, RevisionSetV1, SchemaVersion, SessionId, SessionSummaryV1, ValueGroupByV1,
    ValueViewV1,
};
use serde::{Deserialize, Serialize};

use crate::commands::CoverageState;

pub const LOCAL_CONTROL_SCHEMA_V2: SchemaVersion = SchemaVersion::new(2, 0);
pub const MACHINE_ENVELOPE_SCHEMA_V2: SchemaVersion = SchemaVersion::new(2, 0);
/// Product release used by the same-release Local Control handshake, independent
/// of the package versions of client transport and implementation libraries.
pub const LOCAL_CONTROL_RELEASE_VERSION: &str = env!("CARGO_PKG_VERSION");
/// Maximum newline-delimited JSON frame size, including the trailing newline.
pub const LOCAL_CONTROL_MAX_FRAME_BYTES: usize = 10 * 1024 * 1024;

#[derive(schemars::JsonSchema, Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PrincipalKind {
    InteractiveUser,
    Desktop,
    Skill,
    SealedCollaboration,
}

impl PrincipalKind {
    pub fn is_collaboration(self) -> bool {
        matches!(self, Self::Skill | Self::SealedCollaboration)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PrincipalV1 {
    pub kind: PrincipalKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_connection_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
}

impl PrincipalV1 {
    pub fn interactive_user() -> Self {
        Self {
            kind: PrincipalKind::InteractiveUser,
            agent_connection_id: None,
            capabilities: Vec::new(),
        }
    }

    /// Authority established solely by an owner-authenticated local transport.
    ///
    /// A same-UID peer is intentionally represented by the least-privileged principal. Client
    /// names are diagnostics, not identity assertions. Interactive/Desktop authority is carried
    /// only by a protected, operation-bound grant delivered on an inherited descriptor.
    pub fn ambient_local_peer() -> Self {
        Self {
            kind: PrincipalKind::Skill,
            agent_connection_id: None,
            capabilities: vec!["same-os-user:query-preview".to_owned()],
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ClientHelloV1 {
    pub api_version: SchemaVersion,
    pub machine_schema_version: SchemaVersion,
    pub client_name: String,
    pub client_version: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ServerHelloV1 {
    pub api_version: SchemaVersion,
    pub machine_schema_version: SchemaVersion,
    pub daemon_version: String,
    pub release_version: String,
    pub capabilities: Vec<String>,
}

pub fn negotiate_hello(client: &ClientHelloV1) -> Result<ServerHelloV1, ErrorV1> {
    if client.api_version != LOCAL_CONTROL_SCHEMA_V2 {
        return Err(ErrorV1::new(ErrorCode::SchemaIncompatible));
    }
    if client.machine_schema_version != MACHINE_ENVELOPE_SCHEMA_V2 {
        return Err(ErrorV1::new(ErrorCode::MachineSchemaIncompatible));
    }
    if client.client_name.is_empty()
        || client.client_name.len() > 128
        || client.client_version != LOCAL_CONTROL_RELEASE_VERSION
    {
        return Err(ErrorV1::new(ErrorCode::InvalidArguments));
    }
    Ok(ServerHelloV1 {
        api_version: LOCAL_CONTROL_SCHEMA_V2,
        machine_schema_version: MACHINE_ENVELOPE_SCHEMA_V2,
        daemon_version: LOCAL_CONTROL_RELEASE_VERSION.to_owned(),
        release_version: LOCAL_CONTROL_RELEASE_VERSION.to_owned(),
        capabilities: vec![
            "local-control-v2".to_owned(),
            "client-access-v1".to_owned(),
            "protected-client-grant-v2".to_owned(),
            "planned-command-registry-v1".to_owned(),
            "compute-discovery-points-v2".to_owned(),
        ],
    })
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProtectedClientGrantV2 {
    pub principal_kind: PrincipalKind,
    pub capability: String,
}

/// Hardened Local Control v2 request. The optional grant is supplied only by a protected launcher
/// descriptor. Claiming a principal kind without a matching scoped token grants no authority.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LocalControlWireRequestV2 {
    pub schema_version: SchemaVersion,
    pub request_id: String,
    pub operation_id: String,
    pub payload: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protected_grant: Option<ProtectedClientGrantV2>,
}

/// Transport-authenticated request consumed by the one Application service.
#[derive(Clone, Debug, PartialEq)]
pub struct LocalControlRequestV2 {
    pub schema_version: SchemaVersion,
    pub request_id: String,
    pub principal: PrincipalV1,
    pub operation_id: String,
    pub payload: serde_json::Value,
    pub protected_grant: Option<ProtectedClientGrantV2>,
}

impl LocalControlWireRequestV2 {
    pub fn authenticate_ambient(self) -> LocalControlRequestV2 {
        LocalControlRequestV2 {
            schema_version: self.schema_version,
            request_id: self.request_id,
            principal: PrincipalV1::ambient_local_peer(),
            operation_id: self.operation_id,
            payload: self.payload,
            protected_grant: self.protected_grant,
        }
    }
}

pub const SETUP_REQUEST_SCHEMA_V1: &str = "hiroute.setup-request/v1";

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutingModeV1 {
    #[default]
    SmartSaving,
    FreeFirst,
    Custom,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FreePoolModeV1 {
    #[default]
    AutomaticAllAvailable,
    Manual,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FallbackPolicyV1 {
    FreeOnly,
    #[default]
    PrimaryFallback,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SetupSelectionV1 {
    #[default]
    Automatic,
    Enabled,
    Disabled,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SetupRequestV1 {
    pub schema: String,
    #[serde(default)]
    pub agent_ids: Vec<String>,
    #[serde(default)]
    pub routing_mode: RoutingModeV1,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing_purpose: Option<String>,
    #[serde(default)]
    pub free_pool_mode: FreePoolModeV1,
    #[serde(default)]
    pub fallback_policy: FallbackPolicyV1,
    #[serde(default)]
    pub native_subagent_routing: SetupSelectionV1,
    #[serde(default)]
    pub codex_catalog: SetupSelectionV1,
}

impl Default for SetupRequestV1 {
    fn default() -> Self {
        Self {
            schema: SETUP_REQUEST_SCHEMA_V1.to_owned(),
            agent_ids: Vec::new(),
            routing_mode: RoutingModeV1::default(),
            routing_purpose: None,
            free_pool_mode: FreePoolModeV1::default(),
            fallback_policy: FallbackPolicyV1::default(),
            native_subagent_routing: SetupSelectionV1::default(),
            codex_catalog: SetupSelectionV1::default(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SetupApplyRequestV1 {
    pub spec: SetupRequestV1,
    pub accept_digest: CanonicalDigest,
    pub expected_revision: u64,
    pub idempotency_key: String,
}

#[derive(schemars::JsonSchema, Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AgentCheckRequestV1 {
    pub agent_id: String,
    pub scope: AgentCheckScopeV1,
    pub suite: AgentCheckSuiteV1,
    #[serde(default)]
    pub allow_model_call: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<AgentModelCheckTargetV2>,
}

#[derive(schemars::JsonSchema, Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AgentModelCheckTargetV2 {
    pub context_id: String,
    pub surface: crate::AgentModelSurfaceV2,
    pub expected_applied_revision: hiroute_domain::GatewayPublicationRevision,
    pub client_model_ids: Vec<String>,
}

impl AgentCheckRequestV1 {
    pub fn valid_target(&self) -> bool {
        match (self.scope, &self.target) {
            (AgentCheckScopeV1::Live, Some(target)) => {
                !target.context_id.is_empty()
                    && target.expected_applied_revision.get() > 0
                    && !target.client_model_ids.is_empty()
                    && target
                        .client_model_ids
                        .iter()
                        .all(|name| hiroute_domain::valid_client_model_name(name))
                    && target
                        .client_model_ids
                        .iter()
                        .collect::<std::collections::BTreeSet<_>>()
                        .len()
                        == target.client_model_ids.len()
            }
            (AgentCheckScopeV1::Live, None) => false,
            (_, None) => !self.allow_model_call,
            (_, Some(_)) => false,
        }
    }
}

#[derive(schemars::JsonSchema, Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentCheckScopeV1 {
    Configuration,
    /// Explicit local authentication challenge; no upstream model call.
    NativeAuthentication,
    /// Explicit isolated Skill loading and read-only trusted CLI challenge.
    Collaboration,
    Live,
}

#[derive(schemars::JsonSchema, Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentCheckSuiteV1 {
    Quick,
    Tool,
    Conformance,
}

#[derive(schemars::JsonSchema, Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SessionLookupV1 {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<SessionContentModeV1>,
}

#[derive(
    schemars::JsonSchema, Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize,
)]
pub enum SessionContentModeV1 {
    #[default]
    #[serde(rename = "none")]
    None,
    #[serde(rename = "messages")]
    Messages,
    #[serde(rename = "messages-and-tools")]
    MessagesAndTools,
}

impl From<SessionContentModeV1> for ContentMode {
    fn from(value: SessionContentModeV1) -> Self {
        match value {
            SessionContentModeV1::None => Self::None,
            SessionContentModeV1::Messages => Self::Messages,
            SessionContentModeV1::MessagesAndTools => Self::MessagesAndTools,
        }
    }
}

#[derive(schemars::JsonSchema, Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SessionListRequestV1 {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    #[serde(default)]
    pub model_switch: ModelSwitchFilter,
    #[serde(default)]
    pub include_unlinked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

#[derive(schemars::JsonSchema, Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SessionListPageV1 {
    pub sessions: Vec<SessionSummaryV1>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(
    schemars::JsonSchema, Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ValuePeriodV1 {
    Today,
    #[default]
    SevenDays,
    ThirtyDays,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ValueRequestV1 {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_plan_id: Option<AgentPlanId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub period: Option<ValuePeriodV1>,
    #[serde(default = "default_value_group_by")]
    pub group_by: ValueGroupByV1,
    #[serde(default = "default_currency")]
    pub currency: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<SessionId>,
}

fn default_value_group_by() -> ValueGroupByV1 {
    ValueGroupByV1::None
}

fn default_currency() -> String {
    "USD".to_owned()
}

impl Default for ValueRequestV1 {
    fn default() -> Self {
        Self {
            agent_plan_id: None,
            from_ms: None,
            to_ms: None,
            period: None,
            group_by: default_value_group_by(),
            currency: default_currency(),
            session_id: None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ValueScopeViewV1 {
    pub from_ms: i64,
    pub to_ms: i64,
    pub currency: String,
    pub group_by: ValueGroupByV1,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_plan_id: Option<AgentPlanId>,
    pub plans: Vec<ValueViewV1>,
}

#[derive(schemars::JsonSchema, Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OperationLookupV1 {
    pub operation_id: String,
    #[serde(default)]
    pub after_sequence: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OperationCancelRequestV1 {
    pub operation_id: String,
    pub idempotency_key: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SystemStatusV1 {
    pub schema: String,
    pub daemon: String,
    pub local_control: String,
    pub control_store: String,
    pub observation_store: String,
    pub discovery: String,
    pub gateway: String,
    pub setup_revision: u64,
    pub recoverable_operations: usize,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SetupPreviewV1 {
    pub schema: String,
    pub applicable: bool,
    pub change_digest: CanonicalDigest,
    pub expected_revision: u64,
    pub normalized_spec: SetupRequestV1,
    pub discovered_agents: Vec<String>,
    pub blockers: Vec<String>,
    pub effects: Vec<String>,
}

#[derive(schemars::JsonSchema, Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PreviewRequestV1 {
    pub schema_version: SchemaVersion,
    pub spec: ChangeSpecV1,
}

impl PreviewRequestV1 {
    pub fn new(spec: ChangeSpecV1) -> Self {
        Self {
            schema_version: CHANGE_SPEC_SCHEMA_V1,
            spec,
        }
    }
}

#[derive(schemars::JsonSchema, Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PreviewResultV1 {
    pub normalized_spec: ChangeSpecV1,
    pub change_digest: CanonicalDigest,
    pub expected_revisions: RevisionSetV1,
    #[serde(default)]
    pub effects: Vec<EffectPreviewV1>,
    #[serde(default)]
    pub blockers: Vec<BlockerV1>,
}

#[derive(schemars::JsonSchema, Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct EffectPreviewV1 {
    pub effect_id: String,
    pub channel: String,
    pub action: String,
    pub target: String,
}

#[derive(schemars::JsonSchema, Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct BlockerV1 {
    pub code: String,
    pub details_schema: String,
}

#[derive(schemars::JsonSchema, Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ApplyRequestV1 {
    pub schema_version: SchemaVersion,
    /// Apply always resubmits the complete structured spec; a preview handle is forbidden.
    pub spec: ChangeSpecV1,
    pub accept_digest: CanonicalDigest,
    pub expected_revisions: RevisionSetV1,
    pub idempotency_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub apply_capability: Option<String>,
}

#[derive(schemars::JsonSchema, Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ApplyResultV1 {
    pub operation_id: String,
    pub accepted_digest: CanonicalDigest,
    pub state: String,
}

#[derive(schemars::JsonSchema, Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MachineStatus {
    Succeeded,
    Accepted,
    UsageError,
    Conflict,
    Denied,
    NotFound,
    Unavailable,
    ActionRequired,
    NeedsAttention,
    InternalError,
}

impl MachineStatus {
    pub const fn exit_code(self) -> u8 {
        match self {
            Self::Succeeded | Self::Accepted => 0,
            Self::InternalError => 1,
            Self::UsageError => 2,
            Self::Conflict => 3,
            Self::Denied => 4,
            Self::NotFound => 5,
            Self::Unavailable => 6,
            Self::ActionRequired => 7,
            Self::NeedsAttention => 8,
        }
    }
}

#[derive(schemars::JsonSchema, Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    UnknownCommand,
    InvalidArguments,
    SchemaIncompatible,
    MachineSchemaIncompatible,
    FeatureNotEnabled,
    NotImplemented,
    RevisionConflict,
    ControlWaitCapacityExceeded,
    WorkerCapacityExceeded,
    WorkerExecutionFailed,
    ChangePreviewStale,
    IdempotencyKeyReused,
    AgentAuthPrecedenceConflict,
    QoderModelBudgetConflict,
    CapabilityDenied,
    CapabilityUnavailable,
    ResourceNotFound,
    SnapshotUnavailable,
    DaemonUnavailable,
    GatewayUnavailable,
    ObservationUnavailable,
    ScopeTooLarge,
    NoSupportedAgent,
    ActionRequired,
    OperationNeedsAttention,
    Internal,
}

#[derive(schemars::JsonSchema, Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCategory {
    Usage,
    Conflict,
    Authorization,
    NotFound,
    Unavailable,
    ActionRequired,
    Recovery,
    Internal,
}

impl ErrorCode {
    pub const fn status(self) -> MachineStatus {
        match self {
            Self::UnknownCommand
            | Self::InvalidArguments
            | Self::SchemaIncompatible
            | Self::MachineSchemaIncompatible => MachineStatus::UsageError,
            Self::FeatureNotEnabled
            | Self::NotImplemented
            | Self::RevisionConflict
            | Self::ChangePreviewStale
            | Self::IdempotencyKeyReused => MachineStatus::Conflict,
            Self::NoSupportedAgent
            | Self::AgentAuthPrecedenceConflict
            | Self::QoderModelBudgetConflict => MachineStatus::Conflict,
            Self::CapabilityDenied => MachineStatus::Denied,
            Self::ResourceNotFound => MachineStatus::NotFound,
            Self::CapabilityUnavailable
            | Self::DaemonUnavailable
            | Self::GatewayUnavailable
            | Self::ScopeTooLarge
            | Self::ObservationUnavailable
            | Self::SnapshotUnavailable
            | Self::ControlWaitCapacityExceeded
            | Self::WorkerCapacityExceeded => MachineStatus::Unavailable,
            Self::ActionRequired => MachineStatus::ActionRequired,
            Self::OperationNeedsAttention => MachineStatus::NeedsAttention,
            Self::Internal | Self::WorkerExecutionFailed => MachineStatus::InternalError,
        }
    }

    pub const fn message_key(self) -> &'static str {
        match self {
            Self::UnknownCommand => "cli.error.unknown_command",
            Self::InvalidArguments => "cli.error.invalid_arguments",
            Self::SchemaIncompatible => "control.error.schema_incompatible",
            Self::MachineSchemaIncompatible => "control.error.machine_schema_incompatible",
            Self::FeatureNotEnabled => "application.error.feature_not_enabled",
            Self::NotImplemented => "application.error.not_implemented",
            Self::RevisionConflict => "application.error.revision_conflict",
            Self::ControlWaitCapacityExceeded => "control.error.wait_capacity_exceeded",
            Self::WorkerCapacityExceeded => "worker.error.capacity_exceeded",
            Self::WorkerExecutionFailed => "worker.error.execution_failed",
            Self::ChangePreviewStale => "application.error.change_preview_stale",
            Self::IdempotencyKeyReused => "application.error.idempotency_key_reused",
            Self::AgentAuthPrecedenceConflict => "agent.error.auth_precedence_conflict",
            Self::QoderModelBudgetConflict => "agent.error.qoder_model_budget_conflict",
            Self::CapabilityUnavailable => "control.error.capability_unavailable",
            Self::CapabilityDenied => "control.error.capability_denied",
            Self::ResourceNotFound => "application.error.resource_not_found",
            Self::SnapshotUnavailable => "catalog.error.snapshot_unavailable",
            Self::DaemonUnavailable => "control.error.daemon_unavailable",
            Self::GatewayUnavailable => "application.error.gateway_unavailable",
            Self::ObservationUnavailable => "application.error.observation_unavailable",
            Self::ScopeTooLarge => "application.error.scope_too_large",
            Self::NoSupportedAgent => "application.error.no_supported_agent",
            Self::ActionRequired => "application.error.action_required",
            Self::OperationNeedsAttention => "application.error.operation_needs_attention",
            Self::Internal => "internal.error.unclassified",
        }
    }

    pub const fn category(self) -> ErrorCategory {
        match self.status() {
            MachineStatus::UsageError => ErrorCategory::Usage,
            MachineStatus::Conflict => ErrorCategory::Conflict,
            MachineStatus::Denied => ErrorCategory::Authorization,
            MachineStatus::NotFound => ErrorCategory::NotFound,
            MachineStatus::Unavailable => ErrorCategory::Unavailable,
            MachineStatus::ActionRequired => ErrorCategory::ActionRequired,
            MachineStatus::NeedsAttention => ErrorCategory::Recovery,
            MachineStatus::Succeeded | MachineStatus::Accepted | MachineStatus::InternalError => {
                ErrorCategory::Internal
            }
        }
    }
}

#[derive(schemars::JsonSchema, Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ErrorV1 {
    pub code: ErrorCode,
    pub category: ErrorCategory,
    pub message_key: String,
    pub retryable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    pub details_schema: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_budget_conflict: Option<Box<hiroute_domain::AgentModelBudgetConflictV1>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation_read: Option<crate::ObservationReadFailureV1>,
}

impl ErrorV1 {
    pub fn new(code: ErrorCode) -> Self {
        let retryable = matches!(
            code,
            ErrorCode::DaemonUnavailable
                | ErrorCode::ControlWaitCapacityExceeded
                | ErrorCode::ScopeTooLarge
        );
        Self {
            code,
            category: code.category(),
            message_key: code.message_key().to_owned(),
            retryable,
            operation_id: None,
            details_schema: "hiroute.error-details/none-v1".to_owned(),
            model_budget_conflict: None,
            observation_read: None,
        }
    }
}

#[derive(schemars::JsonSchema, Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WarningV1 {
    pub code: String,
    pub details_schema: String,
}

#[derive(schemars::JsonSchema, Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct NextActionV1 {
    pub command_id: String,
    pub input: serde_json::Value,
    pub reason_code: String,
}

#[derive(schemars::JsonSchema, Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct OperationReferenceV1 {
    pub operation_id: String,
    pub state: String,
    pub sequence: u64,
    pub cancellable: bool,
}

/// Enriched machine envelope negotiated only with machine-schema v2 clients.
#[derive(schemars::JsonSchema, Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct MachineEnvelopeV2<T> {
    pub schema_version: SchemaVersion,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub status: MachineStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation: Option<OperationReferenceV1>,
    #[serde(default)]
    pub warnings: Vec<WarningV1>,
    #[serde(default)]
    pub next_actions: Vec<NextActionV1>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorV1>,
}

impl<T> MachineEnvelopeV2<T> {
    pub fn succeeded(data: T, request_id: Option<String>) -> Self {
        Self {
            schema_version: MACHINE_ENVELOPE_SCHEMA_V2,
            request_id,
            status: MachineStatus::Succeeded,
            data: Some(data),
            operation: None,
            warnings: Vec::new(),
            next_actions: Vec::new(),
            error: None,
        }
    }

    pub fn accepted(data: T, request_id: Option<String>) -> Self {
        Self {
            status: MachineStatus::Accepted,
            ..Self::succeeded(data, request_id)
        }
    }

    /// Project only typed data while preserving the authoritative status, operation, warnings,
    /// actions, and error metadata from the producer.
    pub fn map_data<U>(self, project: impl FnOnce(T) -> U) -> MachineEnvelopeV2<U> {
        MachineEnvelopeV2 {
            schema_version: self.schema_version,
            request_id: self.request_id,
            status: self.status,
            data: self.data.map(project),
            operation: self.operation,
            warnings: self.warnings,
            next_actions: self.next_actions,
            error: self.error,
        }
    }
}

impl MachineEnvelopeV2<serde_json::Value> {
    pub fn failed(error: ErrorV1, request_id: Option<String>) -> Self {
        Self {
            schema_version: MACHINE_ENVELOPE_SCHEMA_V2,
            request_id,
            status: error.code.status(),
            data: None,
            operation: None,
            warnings: Vec::new(),
            next_actions: Vec::new(),
            error: Some(error),
        }
    }

    pub fn failed_with_data(
        error: ErrorV1,
        data: serde_json::Value,
        request_id: Option<String>,
    ) -> Self {
        Self {
            data: Some(data),
            ..Self::failed(error, request_id)
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct MachineErrorV1 {
    pub code: ErrorCode,
    pub message_key: String,
    pub retryable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    pub details_schema: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct MachineNextActionV1 {
    pub command_id: String,
    pub input: serde_json::Value,
}

pub(crate) fn command_request_schema(command_id: &str) -> &'static str {
    match command_id {
        "console.open" => "hiroute.console-launch-request/v1",
        "console.token.create" => "hiroute.console-token-create/v1",
        "console.token.revoke" => "hiroute.console-token-revoke/v1",
        "worker.plans" => "hiroute.worker-plans-request/v1",
        "worker.dependencies.discover" => "hiroute.worker-dependencies-discover-request/v1",
        "worker.dependencies.select" => "hiroute.worker-dependencies-select-request/v1",
        "worker.list" => "hiroute.worker-list-request/v1",
        "worker.exec" => "hiroute.worker-exec-request/v1",
        "worker.status" => "hiroute.worker-status-request/v1",
        "worker.wait" => "hiroute.worker-wait-request/v1",
        "worker.result" => "hiroute.worker-result-request/v1",
        "worker.read" => "hiroute.worker-read-request/v1",
        "worker.cleanup.confirm" => "hiroute.worker-residual-confirm-request/v1",
        "worker.cancel" => "hiroute.worker-cancel-request/v1",
        "worker.continue" => "hiroute.worker-continue-request/v1",
        "tasks.list" => "hiroute.delegation-list-request/v1",
        "tasks.show" => "hiroute.delegation-get-request/v1",
        "tasks.start" => "hiroute.delegation-start-request/v1",
        "tasks.wait" => "hiroute.delegation-wait-request/v1",
        "tasks.result" => "hiroute.delegation-result-request/v1",
        "tasks.cancel" => "hiroute.delegation-cancel-request/v1",
        "tasks.continue" => "hiroute.delegation-continue-request/v1",
        "routing.options" => "hiroute.plan-editor-options-request/v1",
        "routing.list" => "hiroute.agent-plan-catalog-query/v2",
        "routing.preview" => "hiroute.agent-plan-preview-request/union",
        "routing.apply" => "hiroute.agent-plan-apply-request/union",
        "decision.services.apply" | "decision.connections.apply" => {
            "hiroute.change-preview-or-apply-request/v1"
        }
        "decision.services.test" => "hiroute.classifier-decision-test/v1",
        "decision.context.preview" => "hiroute.decision-context-preview-request/v1",
        "decision.connections.test" | "decision.network.test" => {
            "hiroute.decision-service-test-request/v2"
        }
        "work-plans.list" => "hiroute.work-plan-list-request/v1",
        "routing.show" => "hiroute.agent-plan-lookup/v1",
        "operations.find" => "hiroute.operation-idempotency-lookup/v1",
        "agent.launch" => "hiroute.agent-launch-descriptor-request/v1",
        "setup.preview" => "hiroute.setup-request/v1",
        "setup.apply" => "hiroute.setup-apply-request/v1",
        "setup.status" | "operations.get" | "operations.watch" => "hiroute.operation-lookup/v1",
        "operations.cancel" => "hiroute.operation-cancel-request/v1",
        "agents.connect.preview" | "agents.restore.preview" => {
            "hiroute.agent-connection-preview-request/union"
        }
        "agents.connect.apply" | "agents.restore.apply" => {
            "hiroute.agent-connection-apply-request/union"
        }
        "agents.connect.status" => "hiroute.agent-connection-status-request/union",
        "agents.previous-routing.preview" => "hiroute.agent-previous-routing-query/v1",
        "agents.check" => "hiroute.agent-check-request/v1",
        "agents.scan" => "hiroute.agent-scan-request/v1",
        "compute.list" | "compute.show" => "hiroute.compute-management-query/v2",
        "compute.budgets.get" => "hiroute.compute-key-budgets-query/v1",
        "compute.budgets.preview" => "hiroute.compute-key-budget-save-request/v1",
        "compute.connection.preview" => "hiroute.compute-connection-preview-request/union",
        "compute.connection.prepare" => "hiroute.prepare-discovered-model-connection-request/v1",
        "compute.connection.options" => "hiroute.compute-connection-options-request/v1",
        "compute.scan" => "hiroute.compute-scan-request/union",
        "compute.connection.apply" => "hiroute.compute-connection-apply-request/v1",
        "compute.connection.authorize" => "hiroute.compute-connection-authorization-request/v1",
        "compute.connection.login" => "hiroute.subscription-login-request/v1",
        "compute.connection.test-network" => "hiroute.compute-connection-test-request/v2",
        "compute.connection.test" => "hiroute.compute-connection-test-request/v1",
        "models.feed.settings.apply" => "hiroute.model-feed-settings/v1",
        "models.feed.remove.apply" => "hiroute.model-feed-remove/v1",
        "models.show" => "hiroute.model-catalog-query/v1",
        "sessions.list" => "hiroute.session-list-query/v1",
        "sessions.show" => "hiroute.session-lookup/v1",
        "sessions.receipt" => "hiroute.session-receipt-request/union",
        "sessions.status" => "hiroute.session-store-status-query/union",
        "value.show" => "hiroute.observation.query/v2",
        "observation.plan-quality.samples"
        | "sessions.timeline"
        | "observation.plan-trust"
        | "observation.plan-trust.replay"
        | "observation.plan-trust.suggestions" => "hiroute.observation.query/v2",
        _ => "hiroute.empty-request/v1",
    }
}

pub(crate) fn command_response_schema(command_id: &str) -> &'static str {
    match command_id {
        "agents.previous-routing.preview" => "hiroute.agent-previous-routing-preview/v1",
        "console.open" => "hiroute.console-launch/v1",
        "console.token.create" | "console.token.list" | "console.token.revoke" => {
            "hiroute.console-token-result/v1"
        }
        "worker.executors" => "hiroute.worker-executor-availability-list/v1",
        "worker.plans" => "hiroute.work-plan-list/v1",
        "worker.dependencies.discover" | "worker.dependencies.select" => {
            "hiroute.worker-dependencies-view/v1"
        }
        "worker.list" => "hiroute.delegation-list/v1",
        "worker.exec"
        | "worker.status"
        | "worker.wait"
        | "worker.result"
        | "worker.continue"
        | "worker.cancel"
        | "worker.cleanup.confirm" => "hiroute.worker-command-data/v1",
        "worker.read" => "hiroute.worker-read-data/v1",
        "tasks.list" => "hiroute.delegation-list/v1",
        "tasks.show" => "hiroute.delegation-get/v1",
        "tasks.start" => "hiroute.delegation-accepted/v1",
        "tasks.wait" => "hiroute.delegation-wait/v1",
        "tasks.result" => "hiroute.delegation-result/v1",
        "tasks.cancel" => "hiroute.delegation-cancel/v1",
        "tasks.continue" => "hiroute.delegation-accepted/v1",
        "work-plans.list" => "hiroute.work-plan-list/v1",
        "system.client-status" => "hiroute.client-service-status/v1",
        "routing.options" => "hiroute.plan-editor-options/v1",
        "routing.list" => "hiroute.agent-plan-catalog/v2",
        "routing.show" => "hiroute.agent-plan-status/v2",
        "routing.preview" => "hiroute.agent-plan-preview/union",
        "routing.apply" => "hiroute.operation-view/v1",
        "decision.services.list" => "hiroute.decision-services/v1",
        "decision.sources.list" => "hiroute.decision-connection-sources/v1",
        "decision.connections.list" => "hiroute.decision-services/v3",
        "decision.context.preview" => "hiroute.resolved-decision-context/v1",
        "decision.services.apply" | "decision.connections.apply" => {
            "hiroute.change-preview-or-operation/v1"
        }
        "decision.services.test" => "hiroute.classifier-decision-test-result/v1",
        "decision.connections.test" => "hiroute.decision-service-test-result/v2",
        "decision.network.test" => "hiroute.decision-service-test-result/v3",
        "operations.find" => "hiroute.operation-idempotency-result/v1",
        "agent.launch" => "hiroute.managed-claude-launch-descriptor/v2",
        "system.status" => "hiroute.system-status/v1",
        "setup.preview" => "hiroute.change-preview/v1",
        "setup.apply" => "hiroute.setup-apply-result/v1",
        "setup.status" => "hiroute.setup-status/v1",
        "operations.get" | "operations.cancel" => "hiroute.operation-view/v1",
        "operations.watch" => "hiroute.operation-event/v1",
        "agents.scan" | "agents.list" => "hiroute.agent-discovery-list/v1",
        "agents.connect.preview" | "agents.restore.preview" => {
            "hiroute.agent-connection-preview/union"
        }
        "agents.connect.apply" | "agents.restore.apply" => "hiroute.operation-view/v1",
        "agents.connect.status" => "hiroute.agent-connection-status/union",
        "agents.check" => "hiroute.agent-check/v1",
        "compute.scan" => "hiroute.compute-scan-result/union",
        "compute.list" | "compute.show" => "hiroute.compute-management-snapshot/v2",
        "compute.connection.options" => "hiroute.compute-connection-options/v1",
        "compute.connection.prepare" => "hiroute.compute-candidate-view/v2",
        "compute.connection.preview" => "hiroute.compute-connection-preview/union",
        "compute.connection.apply" => "hiroute.operation-view/v1",
        "compute.connection.authorize" => "hiroute.compute-subscription-check-result/v2",
        "compute.connection.login" => "hiroute.subscription-login-result/v1",
        "compute.connection.test-network" => "hiroute.model-connection-check/v2",
        "compute.connection.test" => "hiroute.model-connection-check/union",
        "models.feed.status"
        | "models.feed.refresh"
        | "models.feed.settings.apply"
        | "models.feed.remove.apply" => "hiroute.model-feed-status/v2",
        "models.feed.remove.preview" => "hiroute.model-feed-removal-preview/v2",
        "models.availability" => "hiroute.model-availability/v2",
        "models.show" => "hiroute.model-catalog-view/v1",
        "sessions.list" => "hiroute.session-list/v1",
        "sessions.show" => "hiroute.session-detail/v1",
        "sessions.receipt" => "hiroute.session-receipt/union",
        "sessions.status" => "hiroute.session-store-status/union",
        "value.show" => "hiroute.observation.value-report/v2",
        "observation.plan-quality.samples" => "hiroute.plan-quality-samples-page/v1",
        "sessions.timeline" => "hiroute.routing-timeline/v1",
        "observation.plan-trust" => "hiroute.plan-trust/v1",
        "observation.plan-trust.suggestions" => "hiroute.plan-trust-suggestions/v1",
        "observation.plan-trust.replay" => "hiroute.plan-trust-replay/v1",
        _ => "hiroute.command-result/v1",
    }
}

pub(crate) fn command_model_call(command_id: &str) -> &'static str {
    if matches!(
        command_id,
        "tasks.start" | "tasks.continue" | "worker.exec" | "worker.continue"
    ) {
        "caller_selected_worker_via_managed_loopback_gateway"
    } else if command_id == "agent.launch" {
        "caller_controlled_via_managed_loopback_gateway"
    } else if command_id == "agents.check" {
        "explicit_live_scope_only"
    } else if matches!(
        command_id,
        "compute.connection.test"
            | "compute.connection.test-network"
            | "decision.services.test"
            | "decision.connections.test"
            | "decision.network.test"
    ) {
        "explicit_probe_may_call_model"
    } else {
        "never"
    }
}

pub(crate) fn command_stdin_channels(command_id: &str) -> &'static [&'static str] {
    match command_id {
        "worker.exec" | "worker.continue" => &["prompt_stdin", "file"],
        "worker.dependencies.select" => &["request_stdin", "request_file"],
        value if value.starts_with("worker.") => &[],
        "work-plans.list" => &["request_stdin", "request_file", "capability_fd"],
        value if value.starts_with("tasks.") => &["request_stdin", "request_file", "capability_fd"],
        "setup.preview" => &["spec_stdin"],
        "setup.apply" => &["spec_fd", "capability_fd"],
        "operations.find"
        | "routing.list"
        | "prices.effective"
        | "prices.override.preview"
        | "prices.override.apply"
        | "compute.credential.add"
        | "compute.budgets.get"
        | "compute.budgets.preview"
        | "models.show"
        | "compute.scan"
        | "agents.scan"
        | "compute.connection.prepare"
        | "compute.connection.options"
        | "models.feed.settings.apply"
        | "models.feed.remove.apply"
        | "compute.connection.preview"
        | "compute.connection.apply"
        | "compute.connection.authorize"
        | "compute.connection.login"
        | "compute.connection.test"
        | "compute.connection.test-network"
        | "decision.services.test"
        | "decision.connections.test"
        | "decision.network.test"
        | "routing.options"
        | "routing.preview"
        | "routing.apply"
        | "decision.services.apply"
        | "decision.connections.apply"
        | "agents.connect.preview"
        | "agents.connect.apply"
        | "agents.restore.preview"
        | "agents.restore.apply"
        | "agents.previous-routing.preview" => &["request_stdin", "request_file"],
        "sessions.list"
        | "sessions.show"
        | "sessions.receipt"
        | "sessions.status"
        | "value.show"
        | "observation.plan-quality.samples"
        | "sessions.timeline"
        | "observation.plan-trust"
        | "observation.plan-trust.replay"
        | "observation.plan-trust.suggestions" => {
            &["request_stdin", "request_file", "capability_fd"]
        }
        "agents.check" | "operations.cancel" => &["capability_fd"],
        _ => &[],
    }
}

pub(crate) fn command_preview_apply_pair(command_id: &str) -> Option<&'static str> {
    match command_id {
        "setup.preview" => Some("setup.apply"),
        "setup.apply" => Some("setup.preview"),
        "compute.connection.preview" => Some("compute.connection.apply"),
        "compute.connection.apply" => Some("compute.connection.preview"),
        "routing.preview" => Some("routing.apply"),
        "routing.apply" => Some("routing.preview"),
        "agents.connect.preview" => Some("agents.connect.apply"),
        "agents.connect.apply" => Some("agents.connect.preview"),
        "agents.restore.preview" => Some("agents.restore.apply"),
        "agents.restore.apply" => Some("agents.restore.preview"),
        _ => None,
    }
}

pub(crate) fn command_idempotency(command_id: &str) -> &'static str {
    match command_id {
        "setup.apply"
        | "operations.cancel"
        | "compute.connection.apply"
        | "routing.apply"
        | "decision.services.apply"
        | "decision.connections.apply"
        | "agents.connect.apply"
        | "agents.restore.apply"
        | "tasks.start"
        | "tasks.cancel"
        | "tasks.continue"
        | "worker.exec"
        | "worker.continue"
        | "worker.cancel"
        | "worker.cleanup.confirm" => "required",
        "worker.dependencies.select" => "deterministic_request_replay",
        _ => "not_applicable",
    }
}

pub(crate) fn staged_coverage(command_id: &str, positive: bool) -> Option<CoverageState> {
    match command_id {
        "setup.preview" | "setup.apply" | "setup.status" | "operations.watch"
        | "operations.cancel" => Some(if positive {
            CoverageState::Planned
        } else {
            CoverageState::Executable
        }),
        _ => None,
    }
}

pub(crate) fn command_usage(command_id: &str, joined_path: &str) -> String {
    match command_id {
        "decision.services.apply" => return "hiroute decision services apply (--id ID [--name NAME] [--provider bailian-token-plan|bailian-workspace|openrouter|typesafe|compatible|custom] [--endpoint URL] [--model MODEL] [--timeout-ms MS] [--candidate REF [--header NAME] | --no-auth] | --request-file PATH | --request-stdin) [--apply-file PATH] [--idempotency-key KEY]".into(),
        "decision.connections.apply" => return "hiroute decision connections apply (--id ID [--name NAME] [--provider ID] [--endpoint URL] [--model MODEL] [--wire-protocol system_one|openai_decisions] [--source ID | --candidate REF [--header NAME] | --no-auth] [--timeout-ms MS] [--context-window-tokens N | --context-window-auto] [--context-question-tokens N] [--typesafe-long-context auto|off] | --id ID --delete | --request-file PATH | --request-stdin) [--apply-file PATH] [--idempotency-key KEY]".into(),
        "decision.services.test" => return "hiroute decision services test (--service ID@REVISION | --request-file PATH | --request-stdin)".into(),
        "decision.connections.test" => return "hiroute decision connections test (--service ID@REVISION | --request-file PATH | --request-stdin)".into(),
        "routing.preview" => return "hiroute routing preview (--name NAME --purpose PURPOSE --mode fixed_model --model BINDING | --name NAME --purpose PURPOSE --mode smart_saving --economy BINDING --primary BINDING --decision local_rules | --plan ID <changes> | --request-file PATH | --request-stdin) [--apply-file PATH] [--idempotency-key KEY]".into(),
        "compute.connection.preview" => return "hiroute compute connection preview (--candidate REF --candidate-revision REV (--all-selectable | --model-ref REF...) | --request-file PATH | --request-stdin) [--apply-file PATH] [--idempotency-key KEY]".into(),
        "agents.connect.preview" => return "hiroute agents connect preview (--context ID [--hermes-root PATH] [--plan ID <native choices>] [--management enable|keep] [--collaboration explicit|delegate_by_default|keep] | --request-file PATH | --request-stdin) [--apply-file PATH] [--idempotency-key KEY]".into(),
        "agents.restore.preview" => return "hiroute agents restore preview (--context ID --facet model|management_skill|collaboration [--hermes-root PATH] [--restore-native-model ID] [--restore-managed-changes] | --request-file PATH | --request-stdin) [--apply-file PATH] [--idempotency-key KEY]".into(),
        _ => {}
    }

    let usage: String = match command_id {
        "worker.executors" => "hiroute worker executors [--output <json|text|quiet>]".into(),
        "worker.dependencies.discover" => "hiroute worker dependencies discover [--harness <codex_cli|claude_code|qoder_cli|pi|deepseek_harness|opencode>] [--output <json|text|quiet>]".into(),
        "worker.dependencies.select" => "hiroute worker dependencies select --request-stdin [--output <json|text|quiet>]".into(),
        "worker.plans" => "hiroute worker plans [--output <json|text|quiet>]".into(),
        "worker.list" => "hiroute worker list [--title <TITLE>] [--cursor <OPAQUE>] [--limit <1..200>] [--output <json|text|quiet>]".into(),
        "worker.exec" => "hiroute worker exec --plan <ID> --cwd <PATH> [--title <TITLE>] [--run-timeout <1..86400>] [--no-wait | --wait-timeout <1..30>] [--submission-key <KEY>] (-- <TEXT> | --file <PATH> | < stdin)".into(),
        "worker.status" => "hiroute worker status (--run <ID> | --task <ID> [--run <ID>] | --submission <KEY> --operation <start|continue>)".into(),
        "worker.wait" => "hiroute worker wait --run <ID> [--after-revision <N>] [--wait-timeout <SECONDS>]".into(),
        "worker.result" => "hiroute worker result --run <ID> [--offset <N>] [--max-bytes <N>]".into(),
        "worker.read" => "hiroute worker read --run <ID> [--cursor <OPAQUE>] [--max-bytes <1..32768>]".into(),
        "worker.cleanup.confirm" => "hiroute worker cleanup confirm --run <ID> --expected-revision <REVISION> --handled [--idempotency-key <KEY>]".into(),
        "worker.cancel" => "hiroute worker cancel --run <ID> [--reason <REFERENCE>] [--idempotency-key <KEY>]".into(),
        "worker.continue" => "hiroute worker continue --task <ID> --expected-latest-run <ID> [--cwd <PATH>] [--run-timeout <1..86400>] [--no-wait | --wait-timeout <1..30>] [--submission-key <KEY>] (-- <TEXT> | --file <PATH> | < stdin)".into(),
        "tasks.list" => "hiroute tasks list --request-stdin (--agent <codex|claude-code> | --capability-fd <FD>) --json".into(),
        "tasks.show" => "hiroute tasks show (--task <ID> [--run <ID>] | --submission-key <KEY> --operation <start|continue>) --request-stdin (--agent <codex|claude-code> | --capability-fd <FD>) --json".into(),
        "tasks.start" => "hiroute tasks start --request-stdin (--agent <codex|claude-code> | --capability-fd <FD>) --json".into(),
        "tasks.wait" => "hiroute tasks wait --run <ID> --request-stdin (--agent <codex|claude-code> | --capability-fd <FD>) --json".into(),
        "tasks.result" => "hiroute tasks result --run <ID> --request-stdin (--agent <codex|claude-code> | --capability-fd <FD>) --json".into(),
        "tasks.cancel" => "hiroute tasks cancel --run <ID> --request-stdin (--agent <codex|claude-code> | --capability-fd <FD>) --json".into(),
        "tasks.continue" => "hiroute tasks continue --request-stdin (--agent <codex|claude-code> | --capability-fd <FD>) --json".into(),
        "work-plans.list" => "hiroute work-plans list --request-stdin (--agent <codex|claude-code> | --capability-fd <FD>) --json".to_owned(),
        "agent.launch" => "hiroute agent launch --agent claude-code --context <CONTEXT_ID> -- <CLAUDE_SESSION_ARGS...>".to_owned(),
        "schema.show" => "hiroute schema show --command-id <stable-command-id> [--include-schema] --non-interactive --output json".to_owned(),
        "operations.find" => "hiroute operations find --request-stdin --output json".to_owned(),
        "models.show" | "prices.effective" | "prices.override.preview" | "prices.override.apply" | "compute.credential.add" | "compute.budgets.get" | "compute.budgets.preview" => format!("hiroute {joined_path} --request-stdin --output json"),
        "compute.connection.options" => "hiroute compute connection options [--request-file <PATH> | --request-stdin] --output json".to_owned(),
        "compute.list" => "hiroute compute list --output json".to_owned(),
        "compute.show" => "hiroute compute show <SOURCE_ID> --output json".to_owned(),
        "compute.connection.preview" | "compute.connection.apply" | "compute.connection.authorize" | "compute.connection.login" | "compute.connection.test" => {
            format!("hiroute {joined_path} --request-stdin --output json")
        }
        "routing.options" | "routing.preview" | "routing.apply" | "decision.services.apply" | "decision.services.test" => {
            format!("hiroute {joined_path} --request-stdin --output json")
        }
        "routing.list" => "hiroute routing list [--request-stdin] --output json".to_owned(),
        "decision.services.list" => "hiroute decision services list --output json".to_owned(),
        "routing.show" => "hiroute routing show <PLAN_ID> --output json".to_owned(),
        "compute.scan" | "compute.connection.prepare" | "agents.connect.preview" | "agents.connect.apply" | "agents.restore.preview" | "agents.restore.apply" => {
            format!("hiroute {joined_path} --request-stdin --output json")
        }
        "agents.connect.status" => "hiroute agents connect status <CONNECTION_OR_CONTEXT_ID> | --effective --context <ID> --plan <ID> [--session-id <ID>] [--observed-request-id <ID>] | --request-file <PATH> --output json".to_owned(),
        "sessions.list" | "value.show" | "observation.plan-quality.samples" | "observation.plan-trust" | "observation.plan-trust.replay" | "observation.plan-trust.suggestions" => {
            format!("hiroute {joined_path} ([OPTIONS] | --request-stdin) [--capability-fd <FD>] --non-interactive --output json")
        }
        "sessions.timeline" => "hiroute sessions timeline <SESSION_ID> [--follow] [--after-watermark <WATERMARK>] [--limit <1..200>] --output json".to_owned(),
        "sessions.show" => "hiroute sessions show (<SESSION_ID> [--content <none|messages|messages-and-tools>] | --request-stdin) [--capability-fd <FD>] --non-interactive --output json".to_owned(),
        "agents.scan" => "hiroute agents scan [--request-stdin | --request-file <PATH>] --non-interactive --output json".to_owned(),
        "sessions.status" => "hiroute sessions status [--tier1-loss | --tier2-coverage | --request-stdin] [--capability-fd <FD>] --non-interactive --output json".to_owned(),
        "system.status" | "agents.list" => {
            format!("hiroute {joined_path} [OPTIONS] --non-interactive --output json")
        }
        "setup.preview" => "hiroute setup preview [HUMAN OPTIONS] | --spec-stdin".to_owned(),
        "setup.apply" => "hiroute setup apply --spec-fd <FD> --accept-digest <SHA256> --expected-revision <REVISION> --idempotency-key <KEY>".to_owned(),
        "setup.status" => "hiroute setup status <OPERATION_ID>".to_owned(),
        "operations.get" | "operations.watch" | "operations.cancel" => {
            format!("hiroute {joined_path} <OPERATION_ID> [OPTIONS]")
        }
        "agents.check" => "hiroute agents check <AGENT_ID> --scope <configuration|native-authentication|collaboration|live> --suite <quick|tool|conformance> [--target <JSON>] [--allow-model-call]; live requires an explicit context/surface/revision/model target and protected consent; local checks use same-UID trust and make no upstream model call".to_owned(),
        "sessions.receipt" => "hiroute sessions receipt (<RECEIPT_ID> | --request-stdin) [--capability-fd <FD>] --output json".to_owned(),
        _ => format!("hiroute {joined_path} [typed options] --non-interactive --output json"),
    };
    usage.replace(
        "--request-stdin",
        "(--request-stdin | --request-file <PATH>)",
    )
}

pub(crate) fn command_arguments(command_id: &str) -> String {
    let arguments: String = match command_id {
        "worker.executors" => "No Agent, Plan, allowlist, capability FD, or request body is accepted. The query checks configured entry metadata and executability, not program contents or compatibility. Ready allows a launch attempt; it does not prove optional capabilities, install, configure, authorize, or admit a run.".into(),
        "worker.dependencies.discover" => "Optionally restrict discovery to one Harness. The query checks the selected path, PATH, common locations, npm globals and npx cache without installing or selecting anything.".into(),
        "worker.dependencies.select" => "Same-UID local management only. --request-stdin reads one strict JSON object with harness (codex_cli, claude_code, qoder_cli, pi, deepseek_harness, or opencode), absolute cli_path, and expected_selection_revision copied from the matching selection_revisions entry returned by worker dependencies discover --output json. codex_cli and claude_code require absolute adapter_path and accept optional absolute node_path. pi requires absolute node_path and forbids adapter_path. qoder_cli, deepseek_harness and opencode accept only cli_path and forbid adapter_path and node_path. All paths and the revision are validated again before an atomic selection update; the command never installs software or accepts an Apply capability.".into(),
        "worker.plans" => "Lists every currently published and delegation-enabled Worker Plan in this daemon instance; no main-Agent selector or allowlist participates.".into(),
        "worker.list" => "Pages the daemon instance's durable tasks newest-first. --title is normalized exact matching; the signed opaque cursor is bound to that filter. Default 50, maximum 200, and no total count.".into(),
        "worker.exec" => "Plan, cwd, and exactly one text source are required. Worker runs use approve-all without per-tool approval. cwd is scheduling context, not directory authorization. Submits directly to the daemon without a local receipt. Choose a unique --submission-key before sending; after uncertain delivery, query or retry with that original key and the identical request.".into(),
        "worker.status" => "Select exactly a run, a task (and optional historical run), or an original submission key plus start|continue. The daemon instance is the task namespace; no caller, Agent, grant, permit, or workspace-root identity is accepted.".into(),
        "worker.read" => "Reads a bounded best-effort public assistant-message progress window. It is not a complete log or completion proof; cursors are opaque, signed and run-bound.".into(),
        "worker.wait" => "Without --after-revision, wait until succeeded, failed, cancelled or unknown. Include result text on success when available within the budget. --wait-timeout SECONDS sets a total budget of 1 to 30 seconds, including result retrieval. Omission means no total limit. With --after-revision, return on the next revision or terminal state, with the existing 30-second default. Stopping or timing out the wait leaves the run active. Daemon/transport failures end the command. Use worker status for an immediate query.".into(),
        "worker.result" => "Reads the actual persisted result, optionally by UTF-8 byte page. Query success can honestly report a failed, cancelled, active, incomplete, or unavailable run.".into(),
        "worker.cleanup.confirm" => "Use only after the user handles remaining processes/resources. Requires the observed revision and explicit --handled; known-live or stale runs are rejected. Exact retries reuse the idempotency key. Only the local occupied slot is released; task result and file changes remain.".into(),
        "worker.cancel" => "Cancellation is idempotent for one exact run. Omitting the idempotency key creates one; only the owned Worker scope is stopped.".into(),
        "worker.continue" => "Task and expected latest run are mandatory. cwd is optional but, when present, must canonicalize to the persisted task root. Worker runs use approve-all without per-tool approval; Continue never falls back to a new task, newest Plan, or session/new.".into(),
        "tasks.list" => "Required identity: --agent or --capability-fd. stdin carries the typed caller plus optional cursor/limit; default 50, maximum 200. Only tasks visible to the current verified collaboration grant are returned.".into(),
        "tasks.show" => "Required identity: --agent or --capability-fd. Select exactly one task (and optional historical run) or the original submission key plus start|continue. A missing key is not permission to retry with a replacement key.".into(),
        "tasks.start" => "Required identity: --agent reads the private sealed installation, or --capability-fd supplies an inherited collaboration pipe; never both. stdin schema: hiroute.delegation-start-request/v1. Start returns accepted promptly. Retry the identical request with the original idempotency key; never replace the key after uncertain delivery. A result query does not cancel, and Continue is a separate operation, not a new Start.".into(),
        "tasks.wait" => "Required identity: --agent or --capability-fd. --run must match typed stdin. after_revision and wait_ms provide a bounded observation (default 20 seconds, maximum 30); timeout or stopping the client never cancels the run.".into(),
        "tasks.result" => "Required identity: --agent or --capability-fd. --run must match the typed run_id in stdin; caller selectors never grant access. stdin schema: hiroute.delegation-result-request/v1 (caller, run_id, optional offset/max_bytes). Reads actual persisted text, at most 1 MiB; next_offset advances UTF-8 byte pagination. An unfinished run remains active; querying or stopping polling does not cancel it.".into(),
        "tasks.cancel" => "Required identity: --agent or --capability-fd. --run and typed run_id must match; idempotency_key is mandatory. The response reports cancelling or the already-known terminal state; only owned-scope stop evidence can report cancelled/cleanup complete.".into(),
        "tasks.continue" => "Required identity: --agent or --capability-fd. stdin names task_id, expected_latest_run_id, a current permit, execution bounds, new instruction, and idempotency_key. Continue uses the retained exact Plan and verified native session with a new run/token; it never falls back to Start, the latest Plan, or session/new.".into(),
        "work-plans.list" => "Required identity: --agent reads the private sealed collaboration installation, or --capability-fd supplies an inherited collaboration pipe; never both. stdin JSON contains workspace_id, context_id, and grant_id as non-secret selectors. The latest allowlist, published Worker metadata, and behavior-verified installation availability are read on every query.".to_owned(),
        "agent.launch" => "--agent claude-code and --context <CONTEXT_ID> are required, followed by the exact -- delimiter. Session arguments after -- are passed as native OsString values. The last --settings object or file supplies the managed overlay, matching native repeated-option precedence (unrelated fields survive; routing, authentication, and provider entries stay managed). --model, --setting-sources, and --fallback-model pass through unchanged. Cloud-provider, authentication, and routing override arguments are rejected before Local Control access or spawn.".to_owned(),
        "schema.list" => "Global --output json and --request-id options only.".to_owned(),
        "schema.show" => "Required: --command-id <stable-command-id>. --include-schema returns complete bundled request/response definitions and examples for management commands; omission retains the descriptor. Global --output json and --request-id options are supported.".to_owned(),
        "compute.budgets.get" => "Use {} for the first page of allowances. Set source_id for a single source, or omit it and pass data.next_cursor as cursor to continue an unfiltered listing. See schema show --command-id compute.budgets.get --include-schema.".to_owned(),
        "compute.budgets.preview" => "Include the current source change and key_budget_edits. See schema show --command-id compute.budgets.preview --include-schema for the key-budget-preview.json template. Review the result before applying it with compute connection apply.".to_owned(),
        "setup.apply" => "The setup document is read from --spec-fd. Digest, expected revision, and idempotency key are mandatory. Mutation authority is accepted only from the protected inherited capability channel.".to_owned(),
        "agents.check" => "Configuration, native-authentication and collaboration are bounded local checks admitted by the owner-only same-UID transport and make no upstream model call. Live requires --target JSON containing context_id, surface, expected_applied_revision and client_model_ids, --allow-model-call and a separately delivered one-shot capability bound to that target. Targets are forbidden on local checks; provider, credential, prompt and URL overrides are forbidden.".to_owned(),
        "compute.connection.preview" => "--request-stdin accepts exactly one registered v1 projection, compute-management v2 save/edit, or subscription-check v2 preview request. The optional edit action is rename (display_name), append_models (checked candidate; preserves existing models), remove_models (saved source; selected refs are removals), or delete (saved source; no selected refs). Omitting edit retains released save semantics. Referenced models, including disabled routes and retained versions, cannot be deleted. Preview has no durable side effect and returns the exact digest and revisions required by Apply.".to_owned(),
        "compute.connection.apply" => "--request-stdin accepts only the exact preview spec, digest, revisions, and a non-empty idempotency key. Same-UID Local Control reproduces the plan; replay uses the original key and changed payloads are rejected.".to_owned(),
        "compute.connection.test-network" => "The strict wrapper is {kind, request} for native, registered or saved. request contains the corresponding V2 request: its inner request preserves the released V1 shape and network_edit supplies policy plus expected_network_revision; saved may use null to select current source policy. New drafts use revision 0. Inspect check, network and failure separately. No directory or inference model means no provider call and no connectivity claim. Use the generated schema for full fields; credentials remain protected candidates.".to_owned(),
        "compute.connection.test" => "The top-level JSON wrapper is {kind, request}. Choose registered for a catalog option such as OpenRouter, with expected_catalog copied from compute connection options; native contains request.draft for a custom API. discovered and saved retain their own strict nested requests. schema show --command-id compute.connection.test --include-schema provides complete native/registered templates and prerequisite guidance. Credentials are referenced only through a protected-input candidate; plaintext credential fields are rejected. The explicit probe may contact the configured provider and may consume quota when an inference model is selected.".to_owned(),
        "compute.connection.login" => "--request-stdin accepts list/start with provider codex or claude; status/cancel/forget with an exact login_ref; callback with login_ref and input_candidate. Register callback text first with protected-input register --candidate <callback_input_candidate.candidate_ref> --secret-fd <FD>. OAuth codes, tokens, callback URLs and credential paths are rejected in ordinary request JSON. Start returns a browser URL; successful login still requires subscription check, model selection and save.".to_owned(),
        "compute.connection.authorize" => "--request-stdin reads one exact subscription result operation or releases one exact validation. Starting authorization still uses connection Preview/Apply, including revision, digest, and idempotency checks.".to_owned(),
        "decision.services.list" => "No request body or secret material. Returns the latest saved version of each service; published plans retain their exact immutable version.".to_owned(),
        "decision.services.apply" => "--request-stdin accepts a ChangeSpec preview request first, then the exact ApplyRequest with accept_digest, expected_revisions and idempotency_key. spec.desired_state contains id, expected_revision, service (null to delete), and optional protected input_slot. Replacing a credential requires a new reference. A referenced service cannot be deleted.".to_owned(),
        "decision.services.test" => "Connectivity retains hiroute.classifier-decision-test/v1 with classifier and the original outcome result. A separate hiroute.historical-applicability-test/v1 request carries service_id, service_revision, actual frozen protocol and standard|max_branches shape, and returns capability state plus exact evidence identity. Each explicit test sends one synthetic request and may consume quota. Save/publication never test and no real session history is read; connectivity does not establish applicability support.".to_owned(),
        "routing.preview" | "routing.apply" => "--request-stdin accepts only the existing strict draft, content, or lifecycle schema. Apply must reproduce Preview and carry its exact revisions, digest, and idempotency key; publication remains one recoverable Operation.".to_owned(),
        "agents.connect.preview" | "agents.connect.apply" | "agents.restore.preview" | "agents.restore.apply" => "--request-stdin accepts only the strict v1 connection or v2 managed-settings request. Model, management_skill and collaboration each support independent keep/configure/restore, including both Skills in one request. Omitted facets keep their state. Apply uses local OS socket access and is revision-checked and idempotent; it and writes only owned Agent fields; restore refuses concurrent ownership drift.".to_owned(),
        "sessions.list" => "Human options retain the v1 query. Fact-only listing is available to the same-UID Local Control peer; --query searches retained text and therefore still requires a separately delivered protected capability. --request-stdin accepts only a strict v2 sessions intent.".to_owned(),
        "sessions.timeline" => "Required SESSION_ID; optional --after-watermark and --limit 1..200 (default 50). --follow streams one NDJSON change event per new or updated agent turn every two seconds, until interrupted. JSON requests may explicitly set include_presentation:true to include evidence-backed group state, execution attribution and per-request model identities. Omitted or false preserves the legacy output; watermarks are scoped to the selected presentation mode, session and page size. No configuration is changed.".to_owned(),
        "observation.plan-trust.suggestions" => "No options. Returns suggestions and unavailable arrays for active published Plans. Per-Plan failures carry plan_id and scope_too_large, unavailable or stale while healthy suggestions remain usable. Suggested branches contain counts, cohort, protection_count, identity_stabilities and only the suggested-threshold replay; full report rows are omitted. A whole-query failure remains retryable, never an empty success. No configuration is changed.".to_owned(),
        "agents.previous-routing.preview" => "Accepts --request-stdin or --request-file with {agent,presets?}. Claude presets: opus, sonnet, haiku; Codex: default; additional-model Agents: models. Returns a draft for the ordinary settings Preview/Apply. Missing history never implies native routing.".to_owned(),
        "observation.plan-trust" | "observation.plan-trust.replay" => "Required --plan-id; optional --branch-id, --revision active|all|N, --from-ms, --to-ms, --group-by model|executor. Replay requires --thresholds-millis with 1–8 comma-separated values from 0 to 1000. A complete population above 50,000 stages or a query deadline returns retryable scope_too_large; reduce the scope where possible. Suggestions use the full retained active revision, with a post-announcement upward cohort. No settings change automatically.".to_owned(),
        "observation.plan-quality.samples" => "Provide at least --plan-id or --session-id. Use --competence below-floor|meets-floor to compare the latest reliable score with the floor saved for that stage, or --unrated for missing/partial scores. Score bounds remain strict open bounds. Detail filters do not alter full-scope summaries. The existing v2 query may opt in with include_routing_observations:true for retained applicability statistics. Omitted/false preserves released strict fields, authorization and cursor bindings. Counts and rates state retained coverage and actual applicability-request denominators. Facts are same-UID reads; protected evidence content is never returned.".to_owned(),
        "value.show" => "Human options use the current v2 value_report intent; defaults are the last seven days and separate totals for every currency. --group-by day returns UTC day buckets from the same snapshot. --request-stdin accepts strict v2 value, home_value or value_report intents. Same-UID reads retain known/unknown usage, amounts and coverage; missing values are never filled with zero.".to_owned(),
        "sessions.status" => "Without options, read fact and content completeness. --tier1-loss reads the current management epoch's durable Tier 1 loss alerts. For continuation, pass {view: tier1_loss_alerts, after: <data.next>} through a JSON request source until data.next is absent. Exact counts measure missing stream sequences. possible_tail carries no count or sequence upper bound. Keep producer identity, PVC, raw declarations and durable watermarks for reconciliation. --tier2-coverage reads Tier 2 accounted-prefix coverage metadata for the current management workspace and accounting epoch, without bodies. Its default stream limit is 100; JSON {view: tier2_coverage, limit: 200} accepts limits 1..200 and no workspace, epoch, time or cursor override. Unknown gaps or an uncertain tail keep the coverage ratio unknown. truncated or gaps_truncated denotes a bounded report, not complete workspace coverage. Status views and JSON request sources cannot be mixed. Sequence and coverage counts cannot establish supplier usage or fees.".to_owned(),
        "sessions.show" => "Human options retain the v1 lookup and content defaults to none. Same-UID facts/timeline reads need no extra token; messages, tool content, catalog, ancestry, content pages, and search still require an exact protected capability.".to_owned(),
        "sessions.receipt" => "A positional RECEIPT_ID retains the released v1 RoutingReceipt lookup. JSON input accepts hiroute.observation.query/v2 with view facts, the exact logical request_id from the session timeline, limit and optional cursor. include_routing_observations:true adds bounded routing evidence; omission preserves released strict fields and cursor binding. Facts use same-UID Local Control; an explicitly supplied protected grant is still validated.".to_owned(),
        "setup.status" | "operations.get" | "operations.watch" | "operations.cancel" => "An exact typed resource ID is required; arbitrary storage keys and SQL are forbidden.".to_owned(),
        _ => "Only the typed options declared by the generated request schema are accepted; arbitrary patches, URLs, shell, or plaintext Secret argv are forbidden.".to_owned(),
    };
    if command_stdin_channels(command_id).contains(&"request_stdin") {
        format!(
            "JSON input: choose exactly one of --request-stdin or --request-file <PATH>. Both read one bounded UTF-8 JSON request with the same strict typed parser; unknown fields, duplicate members, trailing JSON, repeated/mixed sources and human-option mixtures are rejected before Local Control. A file must be regular; relative paths resolve from the current directory (prefix option-shaped filenames with ./). Existing command byte limits and separate protected-input/capability channels remain unchanged. {arguments}"
        )
    } else {
        arguments
    }
}
