//! The authenticated management Console owns this workspace policy surface.
use super::{auth::SessionIdentity, contexts::Context, http::auth_failure, server::Server};
use crate::control::{
    ControlConnectionBudgets, InProcessControl, LocalControlDaemon,
    enterprise::EnterpriseWorkspaceRegistry,
    runtime::enterprise_config::provider::EnterpriseProvider,
};
use hiroute_control_protocol::upstream_capture::UpstreamCaptureLimits;
use hiroute_domain::{
    ObservationQueryError, ObservationReaderContext, PortError, PortErrorCode, WorkspaceId,
};
use hiroute_management_storage::{
    observation_query::PgObservationStore, repository::PgControlRepository,
    workspace_directory::WorkspaceStatus,
};
use hiroute_product_session::HostAuthority;
use http::StatusCode;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock, RwLock},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio_util::sync::CancellationToken;

pub(super) struct ContentCapture {
    pub(super) test_gateway_origins: RwLock<BTreeMap<WorkspaceId, String>>,
    pub(super) model_provider: Option<Arc<EnterpriseProvider>>,
    pub(super) repository: PgControlRepository,
    pub(super) upstream_captures: OnceLock<Arc<PgObservationStore>>,
    pub(super) registry: Option<Arc<EnterpriseWorkspaceRegistry>>,
    base_daemon: Option<LocalControlDaemon>,
    budgets: Option<ControlConnectionBudgets>,
    managed_listener: OnceLock<CancellationToken>,
}

fn load_env_test_gateway_origins(default_workspace: &WorkspaceId) -> BTreeMap<WorkspaceId, String> {
    let mut origins = BTreeMap::new();
    if let Ok(raw) = std::env::var("HIROUTE_MANAGEMENT_TEST_GATEWAY_ORIGINS")
        && let Ok(parsed) = serde_json::from_str::<BTreeMap<String, String>>(&raw)
    {
        for (workspace, origin) in parsed {
            let trimmed = origin.trim();
            if !trimmed.is_empty()
                && let Ok(ws) = WorkspaceId::parse(workspace)
            {
                origins.insert(ws, trimmed.to_owned());
            }
        }
    }
    if let Ok(origin) = std::env::var("HIROUTE_MANAGEMENT_TEST_GATEWAY_ORIGIN") {
        let trimmed = origin.trim();
        if !trimmed.is_empty() {
            origins
                .entry(default_workspace.clone())
                .or_insert_with(|| trimmed.to_owned());
        }
    }
    origins
}

impl ContentCapture {
    pub(super) fn new(
        runtime: &crate::control::enterprise::EnterpriseRuntime,
        base_daemon: Option<LocalControlDaemon>,
        budgets: Option<ControlConnectionBudgets>,
    ) -> Self {
        let repository = runtime.repository();
        let origins = load_env_test_gateway_origins(repository.workspace());
        Self {
            test_gateway_origins: RwLock::new(origins),
            model_provider: runtime.model_provider(),
            repository,
            upstream_captures: OnceLock::new(),
            registry: Some(runtime.registry()),
            base_daemon,
            budgets,
            managed_listener: OnceLock::new(),
        }
    }

    #[cfg(test)]
    pub(super) fn from_repository(repository: PgControlRepository) -> Self {
        Self {
            repository,
            model_provider: None,
            test_gateway_origins: RwLock::new(BTreeMap::new()),
            upstream_captures: OnceLock::new(),
            registry: None,
            base_daemon: None,
            budgets: None,
            managed_listener: OnceLock::new(),
        }
    }

    pub(super) fn default_workspace(&self) -> WorkspaceId {
        self.repository.workspace().clone()
    }

    pub(super) fn merge_test_gateway_origins(&self, origins: &BTreeMap<String, String>) {
        let Ok(mut map) = self.test_gateway_origins.write() else {
            return;
        };
        for (workspace, origin) in origins {
            let trimmed = origin.trim();
            if !trimmed.is_empty()
                && let Ok(ws) = WorkspaceId::parse(workspace.clone())
            {
                map.entry(ws).or_insert_with(|| trimmed.to_owned());
            }
        }
    }

    #[cfg(all(test, unix))]
    pub(super) fn set_test_gateway_origin_for(&self, workspace: WorkspaceId, origin: String) {
        if let Ok(mut map) = self.test_gateway_origins.write() {
            map.insert(workspace, origin);
        }
    }

    pub(super) fn test_gateway_origin_for(&self, workspace: &WorkspaceId) -> Option<String> {
        self.test_gateway_origins
            .read()
            .ok()
            .and_then(|map| map.get(workspace).cloned())
    }

    pub(super) fn test_gateway_origins_snapshot(&self) -> BTreeMap<WorkspaceId, String> {
        self.test_gateway_origins
            .read()
            .map(|map| map.clone())
            .unwrap_or_default()
    }

    pub(super) fn verify_workspace_access(
        &self,
        workspace: &WorkspaceId,
        require_active: bool,
    ) -> Result<(), Failure> {
        let Some(registry) = &self.registry else {
            return if workspace == self.repository.workspace() {
                Ok(())
            } else {
                Err((StatusCode::NOT_FOUND, "WORKSPACE_NOT_FOUND"))
            };
        };
        match registry.directory().get_workspace(workspace) {
            Ok(Some(record)) => {
                if require_active && record.status == WorkspaceStatus::Archived {
                    return Err((StatusCode::FORBIDDEN, "WORKSPACE_ARCHIVED"));
                }
                Ok(())
            }
            Ok(None) => {
                if workspace == registry.default_workspace() {
                    Ok(())
                } else {
                    Err((StatusCode::NOT_FOUND, "WORKSPACE_NOT_FOUND"))
                }
            }
            Err(_) => {
                if workspace == registry.default_workspace() {
                    Ok(())
                } else {
                    Err((StatusCode::SERVICE_UNAVAILABLE, "WORKSPACE_UNAVAILABLE"))
                }
            }
        }
    }

    pub(super) fn workspace_repository(
        &self,
        workspace: &WorkspaceId,
    ) -> Result<PgControlRepository, Failure> {
        if workspace == self.repository.workspace() {
            return Ok(self.repository.clone());
        }
        let registry = self
            .registry
            .as_ref()
            .ok_or((StatusCode::NOT_FOUND, "WORKSPACE_NOT_FOUND"))?;
        let ctx = registry
            .workspace_context(workspace)
            .map_err(|_| UNAVAILABLE)?;
        Ok(ctx.repository.clone())
    }

    pub(super) fn workspace_provider(
        &self,
        workspace: &WorkspaceId,
    ) -> Result<Option<Arc<EnterpriseProvider>>, Failure> {
        if workspace == self.repository.workspace() {
            return Ok(self.model_provider.clone());
        }
        let registry = self
            .registry
            .as_ref()
            .ok_or((StatusCode::NOT_FOUND, "WORKSPACE_NOT_FOUND"))?;
        let ctx = registry
            .workspace_context(workspace)
            .map_err(|_| UNAVAILABLE)?;
        Ok(ctx.provider.clone())
    }

    pub(super) fn workspace_observation_store(
        &self,
        workspace: &WorkspaceId,
    ) -> Result<Option<Arc<PgObservationStore>>, Failure> {
        if workspace == self.repository.workspace() {
            return Ok(self.upstream_captures.get().cloned());
        }
        let registry = self
            .registry
            .as_ref()
            .ok_or((StatusCode::NOT_FOUND, "WORKSPACE_NOT_FOUND"))?;
        let ctx = registry
            .workspace_context(workspace)
            .map_err(|_| UNAVAILABLE)?;
        Ok(ctx.observation_store.clone())
    }

    pub(super) fn workspace_control_target(
        &self,
        workspace: &WorkspaceId,
    ) -> Result<(hiroute_client_core::Client, Arc<dyn HostAuthority>), Failure> {
        let registry = self
            .registry
            .as_ref()
            .ok_or((StatusCode::NOT_FOUND, "WORKSPACE_NOT_FOUND"))?;
        let daemon = self.base_daemon.as_ref().ok_or(UNAVAILABLE)?;
        let budgets = self.budgets.as_ref().ok_or(UNAVAILABLE)?;
        let ctx = registry
            .workspace_context(workspace)
            .map_err(|_| UNAVAILABLE)?;
        let client = hiroute_client_core::Client::in_process(
            "console",
            Arc::new(InProcessControl {
                daemon: daemon.with_application(ctx.application.clone()),
                budgets: budgets.clone(),
            }),
        );
        Ok((client, ctx.authority.clone()))
    }

    pub(super) fn attach(&self, lifetime: CancellationToken) {
        let _ = self.managed_listener.set(lifetime);
    }

    pub(super) fn managed_available(&self) -> bool {
        self.managed_listener
            .get()
            .is_some_and(|lifetime| !lifetime.is_cancelled())
    }
}

pub(super) type Failure = (StatusCode, &'static str);
pub(super) const INVALID: Failure = (StatusCode::BAD_REQUEST, "REQUEST_INVALID");
const DENIED: Failure = (StatusCode::FORBIDDEN, "CONTENT_CAPTURE_DENIED");
const UNAVAILABLE: Failure = (
    StatusCode::SERVICE_UNAVAILABLE,
    "CONTENT_CAPTURE_UNAVAILABLE",
);
const UNMANAGED: Failure = (StatusCode::CONFLICT, "CONTENT_CAPTURE_UNMANAGED");

pub(super) fn parse_json_object<T: DeserializeOwned>(body: &[u8]) -> Result<T, Failure> {
    if body.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
        return Err(INVALID);
    }
    serde_json::from_slice(body).map_err(|_| INVALID)
}

pub(super) fn parse_canonical_revision(value: &str) -> Result<u64, Failure> {
    let revision: u64 = value.parse().map_err(|_| INVALID)?;
    if revision.to_string() != value {
        return Err(INVALID);
    }
    Ok(revision)
}

pub(super) fn verify_active_session(
    server: &Server,
    identity: &SessionIdentity,
    context: &Context,
    unavailable: Failure,
    audit: Option<(&str, &str)>,
) -> Result<(), Failure> {
    let mut auth = server.control.auth.lock().map_err(|_| unavailable)?;
    if !context.is_active() || !auth.session_active(&identity.id) {
        return Err(auth_failure(super::auth::AuthError::Required));
    }
    if let Some((context_id, action)) = audit {
        auth.audit_command(identity, context_id, action, None)
            .map_err(auth_failure)?;
    }
    Ok(())
}

pub(super) fn now_unix_ms(unavailable: Failure) -> Result<i64, Failure> {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| unavailable)?
        .as_millis();
    i64::try_from(millis).map_err(|_| unavailable)
}

pub(super) fn owner_reader_context(
    workspace: &WorkspaceId,
    identity: &SessionIdentity,
    unavailable: Failure,
    map_error: impl FnOnce(ObservationQueryError) -> Failure,
) -> Result<ObservationReaderContext, Failure> {
    ObservationReaderContext::local_user(
        workspace.clone(),
        identity.id.clone(),
        0,
        i64::try_from(identity.expires.saturating_mul(1000)).map_err(|_| unavailable)?,
        true,
        false,
    )
    .map_err(map_error)
}

#[derive(Clone, Copy)]
pub(super) enum Command {
    Read,
    Set,
    ReadUpstream,
    SetUpstream,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadInput {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetInput {
    expected_revision: String,
    enabled: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpstreamSetInput {
    expected_revision: String,
    enabled: bool,
    request_limit_kib: Option<u32>,
    response_limit_kib: Option<u32>,
}

impl UpstreamSetInput {
    fn change(self) -> Result<(u64, bool, Option<UpstreamCaptureLimits>), Failure> {
        let limits = match (self.request_limit_kib, self.response_limit_kib) {
            (None, None) => None,
            (Some(request), Some(response)) => {
                Some(UpstreamCaptureLimits::new(request, response).ok_or(INVALID)?)
            }
            _ => return Err(INVALID),
        };
        let base = SetInput {
            expected_revision: self.expected_revision,
            enabled: self.enabled,
        };
        Ok((base.revision()?, base.enabled, limits))
    }
}

impl SetInput {
    fn revision(&self) -> Result<u64, Failure> {
        parse_canonical_revision(&self.expected_revision)
    }
}

impl Command {
    pub(super) fn from_path(path: &str) -> Option<Self> {
        match path {
            "/workspace/content-capture/read" => Some(Self::Read),
            "/workspace/content-capture/set" => Some(Self::Set),
            "/workspace/upstream-capture/read" => Some(Self::ReadUpstream),
            "/workspace/upstream-capture/set" => Some(Self::SetUpstream),
            _ => None,
        }
    }

    pub(super) async fn execute(
        self,
        server: Arc<Server>,
        identity: SessionIdentity,
        context: Arc<Context>,
        context_id: &str,
        workspace: WorkspaceId,
        body: &[u8],
    ) -> Result<Value, Failure> {
        let change = match self {
            Self::Read | Self::ReadUpstream => {
                let _: ReadInput = parse_json_object(body)?;
                None
            }
            Self::Set => {
                let input: SetInput = parse_json_object(body)?;
                Some((input.revision()?, input.enabled, None))
            }
            Self::SetUpstream => Some(parse_json_object::<UpstreamSetInput>(body)?.change()?),
        };
        let upstream = matches!(self, Self::ReadUpstream | Self::SetUpstream);
        let context_id = context_id.to_owned();
        tokio::task::spawn_blocking(move || {
            // Role-all has no repository on this surface. Management owner
            // sessions are minted through the existing Console credential gate.
            let capture = server.content_capture.as_ref().ok_or(DENIED)?;
            let action = change.map(|(_, enabled, limits)| {
                if upstream && limits.is_some() {
                    "workspace_upstream_capture_policy_set"
                } else if upstream && enabled {
                    "workspace_upstream_capture_enable"
                } else if upstream {
                    "workspace_upstream_capture_disable"
                } else if enabled {
                    "workspace_content_capture_enable"
                } else {
                    "workspace_content_capture_disable"
                }
            });
            verify_active_session(
                &server,
                &identity,
                &context,
                UNAVAILABLE,
                action.map(|action| (context_id.as_str(), action)),
            )?;
            if server.stop.is_cancelled() {
                return Err(UNAVAILABLE);
            }
            let managed_available = capture.managed_available();
            if change.is_some() && !managed_available {
                return Err(UNMANAGED);
            }
            let repository = capture.workspace_repository(&workspace)?;
            if upstream {
                let policy = match change {
                    Some((revision, enabled, limits)) => repository
                        .set_upstream_capture_policy_with_limits(revision, enabled, limits),
                    None => repository.upstream_capture_policy(),
                }
                .map_err(policy_failure)?;
                return Ok(json!({
                    "enabled": policy.enabled,
                    "revision": policy.revision.to_string(),
                    "managed_available": managed_available,
                    "request_limit_kib": policy.limits.request_kib(),
                    "response_limit_kib": policy.limits.response_kib(),
                }));
            }
            let policy = match change {
                Some((revision, enabled, _)) => {
                    repository.set_content_capture_policy(revision, enabled)
                }
                None => repository.content_capture_policy(),
            }
            .map_err(policy_failure)?;
            Ok(json!({
                "enabled": policy.enabled,
                "revision": policy.revision.to_string(),
                "managed_available": managed_available,
            }))
        })
        .await
        .map_err(|_| UNAVAILABLE)?
    }
}

fn policy_failure(error: PortError) -> Failure {
    match error.code {
        PortErrorCode::Conflict => (StatusCode::CONFLICT, "CONTENT_CAPTURE_CONFLICT"),
        PortErrorCode::PermissionDenied => DENIED,
        _ => UNAVAILABLE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upstream_limits_require_a_valid_pair_and_keep_legacy_toggle_shape() {
        let parse = |value| {
            serde_json::from_value::<UpstreamSetInput>(value)
                .map_err(|_| INVALID)?
                .change()
        };
        assert_eq!(
            parse(json!({"expected_revision":"0","enabled":true})),
            Ok((0, true, None))
        );
        assert_eq!(
            parse(json!({
                "expected_revision":"9007199254740993","enabled":false,
                "request_limit_kib":512,"response_limit_kib":1024
            })),
            Ok((
                9007199254740993,
                false,
                UpstreamCaptureLimits::new(512, 1024)
            ))
        );
        for invalid in [
            json!({"request_limit_kib":512}),
            json!({"request_limit_kib":255,"response_limit_kib":1024}),
            json!({"request_limit_kib":512,"response_limit_kib":1025}),
            json!({"request_limit_kib":512.5,"response_limit_kib":1024}),
            json!({"request_limit_kib":512,"response_limit_kib":1024,"workspace":"arbitrary"}),
        ] {
            let mut body = json!({"expected_revision":"0","enabled":true});
            body.as_object_mut()
                .unwrap()
                .extend(invalid.as_object().unwrap().clone());
            assert_eq!(parse(body), Err(INVALID));
        }
    }

    #[test]
    fn expected_revision_is_a_canonical_lossless_u64_string() {
        for revision in [0, 1, u64::MAX] {
            let input = SetInput {
                expected_revision: revision.to_string(),
                enabled: false,
            };
            assert_eq!(input.revision(), Ok(revision));
        }
        for revision in ["", "01", "+1", "-1", "18446744073709551616"] {
            let input = SetInput {
                expected_revision: revision.to_owned(),
                enabled: false,
            };
            assert_eq!(input.revision(), Err(INVALID));
        }
        assert!(
            serde_json::from_value::<SetInput>(json!({
                "expected_revision": "0", "enabled": true, "workspace": "other"
            }))
            .is_err()
        );
    }
}
