//! Authenticated owner-only, one-shot inference. Destinations come from the workspace or operator.
use super::{auth::SessionIdentity, contexts::Context, http::auth_failure, server::Server};
use hiroute_domain::{
    AgentPlanId, GatewayAuthenticationSemanticsV1, GatewayHeaderSemanticsV1, PlanLifecycleV1,
    ProtectedSecret, UpstreamProtocol, WorkspaceId,
};
use hiroute_integrations::{
    ModelConnectionBaseKindV1, ModelConnectionProbeCredentialV1, ModelConnectionTargetInputV1,
    ModelTestError, ModelTestReply, normalize_model_connection_target, test_direct_model,
};
use http::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Input {
    Upstream {
        source_id: String,
        expected_source_revision: u64,
        binding_id: String,
        expected_model_revision: u64,
        message: String,
    },
    Gateway {
        agent_plan_id: String,
        head_revision: u64,
        model_alias: String,
        protocol: UpstreamProtocol,
        client_key: String,
        message: String,
    },
}

type Failure = (StatusCode, &'static str);
const INVALID: Failure = (StatusCode::BAD_REQUEST, "REQUEST_INVALID");
const UNAVAILABLE: Failure = (StatusCode::SERVICE_UNAVAILABLE, "MODEL_TEST_UNAVAILABLE");
const DENIED: Failure = (StatusCode::FORBIDDEN, "MODEL_TEST_DENIED");

pub(super) async fn run(
    server: Arc<Server>,
    identity: SessionIdentity,
    context: Arc<Context>,
    target_workspace: WorkspaceId,
    body: &[u8],
) -> Result<Value, Failure> {
    let input: Input = serde_json::from_slice(body).map_err(|_| INVALID)?;
    let message = match &input {
        Input::Upstream { message, .. } | Input::Gateway { message, .. } => message,
    };
    if message.trim().is_empty() {
        return Err(INVALID);
    }
    tokio::task::spawn_blocking(move || {
        let workspace = server.content_capture.as_ref().ok_or(DENIED)?;
        let verify = || {
            let mut auth = server.control.auth.lock().map_err(|_| UNAVAILABLE)?;
            if !context.is_active() || !auth.session_active(&identity.id) {
                return Err(auth_failure(super::auth::AuthError::Required));
            }
            if server.stop.is_cancelled() {
                return Err(UNAVAILABLE);
            }
            Ok(())
        };
        verify()?;
        let outcome = match input {
            Input::Upstream {
                source_id,
                expected_source_revision,
                binding_id,
                expected_model_revision,
                message,
            } => workspace
                .workspace_provider(&target_workspace)?
                .ok_or(UNAVAILABLE)?
                .test_saved_model(
                    source_id,
                    expected_source_revision,
                    &binding_id,
                    expected_model_revision,
                    &message,
                    || verify().is_ok(),
                ),
            Input::Gateway {
                agent_plan_id,
                head_revision,
                model_alias,
                protocol,
                client_key,
                message,
            } => {
                let key = ProtectedSecret::new(client_key.into_bytes()).map_err(|_| INVALID)?;
                let id = AgentPlanId::parse(&agent_plan_id).map_err(|_| INVALID)?;
                let repo = workspace.workspace_repository(&target_workspace)?;
                let head = repo
                    .plan_head(repo.workspace(), &id)
                    .map_err(|_| UNAVAILABLE)?;
                if head.is_some_and(|h| {
                    h.status == PlanLifecycleV1::Enabled
                        && h.head_revision == head_revision
                        && h.model_alias.as_str() == model_alias
                }) {
                    let origin = workspace
                        .test_gateway_origin_for(&target_workspace)
                        .ok_or(UNAVAILABLE)?;
                    verify()?;
                    gateway(&origin, protocol, &model_alias, &message, &key)
                } else {
                    Err(ModelTestError::Stale)
                }
            }
        };
        verify()?;
        match outcome {
            Ok(reply) => serde_json::to_value(reply).map_err(|_| UNAVAILABLE),
            Err(error) => Ok(json!({"error":error})),
        }
    })
    .await
    .map_err(|_| UNAVAILABLE)?
}

fn gateway(
    origin: &str,
    protocol: UpstreamProtocol,
    alias: &str,
    message: &str,
    key: &ProtectedSecret,
) -> Result<ModelTestReply, ModelTestError> {
    let authentication = GatewayAuthenticationSemanticsV1::Bearer;
    let required_headers = if protocol == UpstreamProtocol::Messages {
        vec![("anthropic-version".into(), "2023-06-01".into())]
    } else {
        vec![]
    };
    let target = normalize_model_connection_target(ModelConnectionTargetInputV1 {
        base_url: origin,
        base_kind: ModelConnectionBaseKindV1::ApiRoot,
        protocol,
        request_path_override: None,
        inventory_path_override: None,
        protocol_profile_id: "profile/management/gateway-test",
        protocol_profile_revision: 1,
        protocol_header_semantics: &GatewayHeaderSemanticsV1 {
            content_type: "application/json".into(),
            required_headers,
            forbidden_forward_headers: vec![],
        },
        authentication: &authentication,
    })
    .map_err(|_| ModelTestError::Unavailable)?;
    test_direct_model(
        &target,
        alias,
        message,
        Some(ModelConnectionProbeCredentialV1 {
            authentication: &authentication,
            secret: key,
        }),
    )
}
