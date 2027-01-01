use super::{
    auth::{AuthError, SessionIdentity, valid_context, with_auth},
    content_capture::Command as ContentCaptureCommand,
    server::Server,
};
use bytes::Bytes;
use hiroute_diagnostics::{
    error::EventErrorCode,
    event::{ControlOperation, DecisionConsoleEnd, DiagnosticEvent},
};
use hiroute_domain::WorkspaceId;
use hiroute_product_session::failure::DesktopFailure;
use http::{Method, Request, Response, StatusCode, header};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};
use zeroize::Zeroizing;
const PREFIX: &str = "/api/console/v1";
const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; object-src 'none'; base-uri 'none'; frame-src 'none'; frame-ancestors 'none'; form-action 'none'";
type Reply = Response<Full<Bytes>>;

async fn audit_command(
    server: &Server,
    identity: &SessionIdentity,
    context: &str,
    name: &'static str,
    operation: Option<&str>,
) -> Result<(), (StatusCode, &'static str)> {
    let identity = identity.clone();
    let context = context.to_owned();
    let operation = operation.map(str::to_owned);
    with_auth(&server.control.auth, move |auth| {
        auth.audit_command(&identity, &context, name, operation.as_deref())
    })
    .await
    .map_err(auth_failure)
}

fn retire_contexts(server: &Server) {
    for context in server.contexts.retire(&server.control.auth, false) {
        tokio::spawn(async move { context.close().await });
    }
}

pub(super) async fn handle(
    server: Arc<Server>,
    request: Request<Incoming>,
    peer: SocketAddr,
    local: SocketAddr,
) -> Result<Reply, Infallible> {
    let decision = (request.method() == Method::POST)
        .then(|| DecisionTrace::new(request.uri().path()))
        .flatten();
    // Each request gets the full confirmation window, even on an old keep-alive connection.
    let reply = match tokio::time::timeout(
        Duration::from_secs(100),
        checked(&server, request, peer, local, decision.as_ref()),
    )
    .await
    {
        Ok(Ok(reply)) => reply,
        Ok(Err((status, code))) => {
            if let Some(trace) = decision.as_ref().filter(|_| peer.ip().is_loopback()) {
                trace.end(&server, false, status, Some(console_error(status, code)));
            }
            failure(status, code)
        }
        Err(_) => {
            let status = StatusCode::REQUEST_TIMEOUT;
            if let Some(trace) = decision.as_ref().filter(|_| peer.ip().is_loopback()) {
                trace.end(&server, false, status, Some(EventErrorCode::Deadline));
            }
            failure(status, "CONSOLE_UNAVAILABLE")
        }
    };
    Ok(headers(reply))
}

struct DecisionTrace {
    operation: ControlOperation,
    started: Instant,
}

impl DecisionTrace {
    fn new(path: &str) -> Option<Self> {
        let operation = match path.strip_prefix(PREFIX)?.strip_prefix("/command/")? {
            "decision_services_v3" => ControlOperation::ListDecisionServices,
            "save_decision_service_v3" => ControlOperation::SaveDecisionService,
            "test_decision_service_v3" => ControlOperation::TestDecisionService,
            _ => return None,
        };
        Some(Self {
            operation,
            started: Instant::now(),
        })
    }

    fn end(
        &self,
        server: &Server,
        command_returned: bool,
        status: StatusCode,
        error: Option<EventErrorCode>,
    ) {
        server
            .diagnostics
            .try_emit(DiagnosticEvent::DecisionConsoleEnd(DecisionConsoleEnd {
                operation: self.operation,
                command_returned,
                http_status: status.as_u16(),
                error,
                elapsed_ms: self.started.elapsed().as_millis() as u64,
            }));
    }
}

fn console_error(status: StatusCode, code: &str) -> EventErrorCode {
    match status {
        StatusCode::FORBIDDEN => EventErrorCode::PeerRejected,
        StatusCode::UNAUTHORIZED => EventErrorCode::Authorization,
        StatusCode::PAYLOAD_TOO_LARGE => EventErrorCode::FrameTooLarge,
        StatusCode::REQUEST_TIMEOUT => EventErrorCode::Deadline,
        StatusCode::UNSUPPORTED_MEDIA_TYPE => EventErrorCode::FrameInvalid,
        StatusCode::SERVICE_UNAVAILABLE => EventErrorCode::Unavailable,
        _ => DesktopFailure::from(code).event_code(),
    }
}
async fn checked(
    server: &Arc<Server>,
    request: Request<Incoming>,
    peer: SocketAddr,
    local: SocketAddr,
    decision: Option<&DecisionTrace>,
) -> Result<Reply, (StatusCode, &'static str)> {
    let (advertised, proxies) = server.origins_on(local);
    let origin = super::origin::admitted_origin(request.headers(), local, advertised, proxies)
        .ok_or((StatusCode::FORBIDDEN, "CONSOLE_ORIGIN_DENIED"))?;
    let path = request.uri().path().to_owned();
    let method = request.method().clone();
    if !path.starts_with(PREFIX) {
        if method != Method::GET {
            return Err((StatusCode::NOT_FOUND, "COMMAND_UNKNOWN"));
        }
        if let Some(assets) = &server.assets {
            if let Some((mime, bytes)) = assets.get(&path) {
                return Ok(Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, mime)
                    .body(Full::new(bytes))
                    .expect("static response"));
            }
            return Err((StatusCode::NOT_FOUND, "COMMAND_UNKNOWN"));
        }
        return Ok(Response::builder().status(StatusCode::SERVICE_UNAVAILABLE).header(header::CONTENT_TYPE,"text/html; charset=utf-8").body(Full::new(Bytes::from_static(b"<!doctype html><html><head><meta charset=\"utf-8\"><title>HiRoute</title></head><body><h1>HiRoute</h1><p>CONSOLE_ASSETS_UNAVAILABLE</p><p>Install the complete HiRoute package to open the console.</p></body></html>"))).expect("static response"));
    }
    let endpoint = path
        .strip_prefix(PREFIX)
        .ok_or((StatusCode::NOT_FOUND, "COMMAND_UNKNOWN"))?;
    let public = method == Method::POST && matches!(endpoint, "/session/launch" | "/session/token");
    let identity = if public {
        None
    } else {
        let headers = request.headers().clone();
        Some(
            with_auth(&server.control.auth, move |auth| {
                auth.authenticate(&headers, peer.ip())
            })
            .await
            .map_err(auth_failure)?,
        )
    };
    if endpoint == "/session" {
        let identity = identity.ok_or(auth_failure(AuthError::Required))?;
        if method == Method::GET {
            return Ok(json_reply(
                StatusCode::OK,
                json!({"session":identity,"transport":if peer.ip().is_loopback(){"loopback"}else{"network_plaintext"},"assets_available":server.assets.is_some(),"capabilities":{"host":"console","platform":std::env::consts::OS,"updates":false,"cli_entry":false,"quit":false,"titlebar":false,"directory_reveal":"path","diagnostic_directory":server.layout.diagnostics_root(),"recovery_directory":server.layout.state_root,"clipboard":"browser","save_file":true,"open_external_url":true,"workstation_model_tools":server.local_service_controls}}),
            ));
        }
        if method == Method::DELETE {
            let headers = request.headers().clone();
            with_auth(&server.control.auth, move |auth| {
                auth.logout(&headers, peer.ip())
            })
            .await
            .map_err(auth_failure)?;
            let server = Arc::clone(server);
            tokio::task::spawn_blocking(move || retire_contexts(&server))
                .await
                .map_err(|_| auth_failure(AuthError::Unavailable))?;
            return Ok(json_reply(StatusCode::OK, Value::Null));
        }
        return Err((StatusCode::NOT_FOUND, "COMMAND_UNKNOWN"));
    }
    if method != Method::POST {
        return Err((StatusCode::NOT_FOUND, "COMMAND_UNKNOWN"));
    }
    if request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        != Some("application/json")
    {
        return Err((StatusCode::UNSUPPORTED_MEDIA_TYPE, "REQUEST_INVALID"));
    }
    let context_id = if public {
        None
    } else {
        let mut contexts = request.headers().get_all("x-hiroute-context").iter();
        let value = contexts
            .next()
            .and_then(|v| v.to_str().ok())
            .filter(|v| valid_context(v))
            .ok_or((StatusCode::BAD_REQUEST, "CLIENT_CONTEXT_INVALID"))?;
        if contexts.next().is_some() {
            return Err((StatusCode::BAD_REQUEST, "CLIENT_CONTEXT_INVALID"));
        }
        Some(value.to_owned())
    };
    let requested_workspace = if public {
        None
    } else {
        let mut headers = request.headers().get_all("x-hiroute-workspace").iter();
        match headers.next() {
            None => None,
            Some(first) => {
                if headers.next().is_some() {
                    return Err((StatusCode::BAD_REQUEST, "WORKSPACE_INVALID"));
                }
                let raw = first
                    .to_str()
                    .map_err(|_| (StatusCode::BAD_REQUEST, "WORKSPACE_INVALID"))?;
                let parsed = WorkspaceId::parse(raw.to_owned())
                    .map_err(|_| (StatusCode::BAD_REQUEST, "WORKSPACE_INVALID"))?;
                Some(parsed)
            }
        }
    };
    let limit = hiroute_application_api::LOCAL_CONTROL_MAX_FRAME_BYTES;
    if request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .is_some_and(|n| n > limit as u64)
    {
        return Err((StatusCode::PAYLOAD_TOO_LARGE, "REQUEST_TOO_LARGE"));
    }
    let mut body = request.into_body();
    let bytes = tokio::time::timeout(Duration::from_secs(10), async {
        let mut bytes = Zeroizing::new(Vec::new());
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|_| (StatusCode::BAD_REQUEST, "REQUEST_INVALID"))?;
            if let Ok(data) = frame.into_data() {
                if bytes.len() + data.len() > limit {
                    return Err((StatusCode::PAYLOAD_TOO_LARGE, "REQUEST_TOO_LARGE"));
                }
                bytes.extend_from_slice(&data);
            }
        }
        Ok(bytes)
    })
    .await
    .map_err(|_| (StatusCode::REQUEST_TIMEOUT, "REQUEST_INVALID"))??;
    if public {
        let result = if endpoint == "/session/launch" {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Input {
                code: String,
            }
            let input: Input = serde_json::from_slice(&bytes)
                .map_err(|_| (StatusCode::BAD_REQUEST, "REQUEST_INVALID"))?;
            let code = Zeroizing::new(input.code);
            with_auth(&server.control.auth, move |auth| {
                auth.exchange_launch(&code, peer.ip(), &origin)
            })
            .await
            .map_err(auth_failure)?
        } else {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Input {
                token: String,
            }
            let input: Input = serde_json::from_slice(&bytes)
                .map_err(|_| (StatusCode::BAD_REQUEST, "REQUEST_INVALID"))?;
            let token = Zeroizing::new(input.token);
            with_auth(&server.control.auth, move |auth| {
                auth.exchange_token(&token, peer.ip())
            })
            .await
            .map_err(auth_failure)?
        };
        return Ok(json_reply(
            StatusCode::OK,
            serde_json::to_value(result).map_err(|_| auth_failure(AuthError::Unavailable))?,
        ));
    }
    let cluster_command = super::cluster_workspaces::Command::from_path(endpoint);
    let capture_command = ContentCaptureCommand::from_path(endpoint);
    let storage_command = super::capture_storage::Command::from_path(endpoint);
    let model_test = endpoint == "/workspace/model-test";
    let gateway_query = super::gateway_instances::Query::from_path(endpoint);
    let upstream_attempts = endpoint == "/workspace/upstream-capture/attempts";
    let command = endpoint
        .strip_prefix("/command/")
        .filter(|name| !name.contains('/'))
        .and_then(hiroute_product_session::catalog::product_command);
    if cluster_command.is_none()
        && capture_command.is_none()
        && storage_command.is_none()
        && command.is_none()
        && !model_test
        && gateway_query.is_none()
        && !upstream_attempts
    {
        return Err((StatusCode::NOT_FOUND, "COMMAND_UNKNOWN"));
    }
    let args: Option<Value> = command
        .map(|_| serde_json::from_slice(&bytes))
        .transpose()
        .map_err(|_| (StatusCode::BAD_REQUEST, "REQUEST_INVALID"))?;
    let identity = identity.ok_or(auth_failure(AuthError::Required))?;
    let context_id = context_id.ok_or((StatusCode::BAD_REQUEST, "CLIENT_CONTEXT_INVALID"))?;
    let target_workspace = match &server.content_capture {
        Some(capture) => requested_workspace.unwrap_or_else(|| capture.default_workspace()),
        None => {
            if requested_workspace.is_some() {
                return Err((StatusCode::BAD_REQUEST, "WORKSPACE_INVALID"));
            }
            server.authority.workspace_id()
        }
    };
    let workspace_mutation = match (capture_command, storage_command, model_test, command) {
        (Some(ContentCaptureCommand::Set | ContentCaptureCommand::SetUpstream), _, _, _) => true,
        (
            _,
            Some(super::capture_storage::Command::Set | super::capture_storage::Command::Cleanup),
            _,
            _,
        ) => true,
        (_, _, true, _) => true,
        (_, _, _, Some(cmd)) => {
            !super::host_settings::is_host_product(cmd.name.as_str())
                && cmd.name.as_str() != "stop_observing"
                && audited(cmd.name.as_str())
        }
        _ => false,
    };
    let (context_client, context_authority, context_workspace) = if cluster_command.is_some() {
        (
            server.client.clone(),
            server.authority.clone(),
            server.authority.workspace_id().to_string(),
        )
    } else if let Some(capture) = &server.content_capture {
        let server_ref = Arc::clone(server);
        let ws = target_workspace.clone();
        let default_ws = capture.default_workspace();
        let (client, authority) = tokio::task::spawn_blocking(move || {
            let capture = server_ref
                .content_capture
                .as_ref()
                .ok_or((StatusCode::SERVICE_UNAVAILABLE, "CONSOLE_UNAVAILABLE"))?;
            capture.verify_workspace_access(&ws, workspace_mutation)?;
            if ws == default_ws {
                Ok((server_ref.client.clone(), server_ref.authority.clone()))
            } else {
                capture.workspace_control_target(&ws)
            }
        })
        .await
        .map_err(|_| auth_failure(AuthError::Unavailable))??;
        (client, authority, target_workspace.to_string())
    } else {
        (
            server.client.clone(),
            server.authority.clone(),
            target_workspace.to_string(),
        )
    };
    let context = {
        let server = Arc::clone(server);
        let session_id = identity.id.clone();
        let context_id = context_id.clone();
        tokio::task::spawn_blocking(move || {
            match server.contexts.acquire(
                &session_id,
                &context_id,
                &context_workspace,
                context_client.clone(),
                context_authority.clone(),
                server.diagnostics.clone(),
            ) {
                Err(AuthError::Capacity) => {
                    retire_contexts(&server);
                    server.contexts.acquire(
                        &session_id,
                        &context_id,
                        &context_workspace,
                        context_client,
                        context_authority,
                        server.diagnostics.clone(),
                    )
                }
                other => other,
            }
        })
        .await
        .map_err(|_| auth_failure(AuthError::Unavailable))?
        .map_err(auth_failure)?
    };
    if let Some(command) = cluster_command {
        let value = command
            .execute(server.clone(), identity, context, &context_id, &bytes)
            .await?;
        return Ok(json_reply(StatusCode::OK, value));
    }
    if let Some(command) = storage_command {
        let value = command
            .execute(
                server.clone(),
                identity,
                context,
                &context_id,
                target_workspace,
                &bytes,
            )
            .await?;
        return Ok(json_reply(StatusCode::OK, value));
    }
    if model_test {
        audit_command(server, &identity, &context_id, "workspace_model_test", None).await?;
        let value =
            super::model_test::run(server.clone(), identity, context, target_workspace, &bytes)
                .await?;
        return Ok(json_reply(StatusCode::OK, value));
    }
    if let Some(query) = gateway_query {
        let value = super::gateway_instances::read(
            query,
            server.clone(),
            identity,
            context,
            target_workspace,
            &bytes,
        )
        .await?;
        return Ok(json_reply(StatusCode::OK, value));
    }
    if upstream_attempts {
        let body = super::upstream_capture::read(
            server.clone(),
            identity,
            context,
            target_workspace,
            &bytes,
        )
        .await?;
        return Ok(json_body(StatusCode::OK, body));
    }
    if let Some(command) = capture_command {
        let value = command
            .execute(
                server.clone(),
                identity,
                context,
                &context_id,
                target_workspace,
                &bytes,
            )
            .await?;
        return Ok(json_reply(StatusCode::OK, value));
    }
    let name = command
        .ok_or((StatusCode::NOT_FOUND, "COMMAND_UNKNOWN"))?
        .name
        .as_str();
    let args = args.ok_or((StatusCode::NOT_FOUND, "COMMAND_UNKNOWN"))?;
    let audited = audited(name);
    if audited {
        audit_command(server, &identity, &context_id, name, None).await?;
    }
    let result = if super::host_settings::is_host_product(name) {
        super::host_settings::command(server, name, args).await
    } else {
        context.command(name, args, &server.control.auth).await
    };
    let error = decision
        .and(result.as_ref().err())
        .map(DesktopFailure::event_code);
    let reply = match result {
        Ok(value) => {
            if audited && let Some(operation) = operation_id(&value) {
                audit_command(server, &identity, &context_id, name, Some(operation)).await?;
            }
            json_reply(StatusCode::OK, value)
        }
        Err(error) => json_reply(
            StatusCode::BAD_REQUEST,
            serde_json::to_value(error)
                .unwrap_or_else(|_| json!({"kind":"native","code":"RESPONSE_DATA_INVALID"})),
        ),
    };
    if let Some(trace) = decision {
        trace.end(server, true, reply.status(), error);
    }
    Ok(reply)
}
fn operation_id(value: &Value) -> Option<&str> {
    value
        .get("operation_id")
        .or_else(|| value.get("operation").and_then(|v| v.get("operation_id")))
        .or_else(|| {
            value
                .get("approval_operation")
                .and_then(|v| v.get("operation_id"))
        })
        .or_else(|| {
            value
                .get("mutation")
                .and_then(|v| v.get("operation"))
                .and_then(|v| v.get("operation_id"))
        })
        .and_then(|v| v.as_str())
}
fn audited(name: &str) -> bool {
    // Only catalogued reads are exempt; unfamiliar commands keep their audit trail.
    !matches!(
        name,
        "desktop_snapshot"
            | "agent_snapshot"
            | "agent_home_summary"
            | "agent_model_associations"
            | "trial_setup_snapshot"
            | "trial_agent_choices"
            | "trial_agent_model"
            | "preview_agent_previous_routing"
            | "decision_services"
            | "decision_services_v2"
            | "decision_services_v3"
            | "decision_connection_sources"
            | "preview_decision_removal"
            | "preview_decision_context"
            | "compute_management_snapshot"
            | "compute_key_masks"
            | "compute_key_budgets"
            | "compute_defaults"
            | "compute_scan"
            | "compute_subscriptions"
            | "compute_connection_options"
            | "preview_compute_save"
            | "preview_compute_save_v3"
            | "preview_compute_save_v4"
            | "preview_compute_key_budgets"
            | "native_source_network"
            | "preview_native_network_route"
            | "preview_native_source_network"
            | "get_subscription_check_result"
            | "recover_subscription_check"
            | "get_compute_save_result"
            | "model_reference_query"
            | "model_feed_status"
            | "model_feed_remove_preview"
            | "model_availability"
            | "list_model_metadata"
            | "get_model_metadata"
            | "effective_price_query"
            | "plan_editor_options"
            | "observation_read"
            | "observation_capacity_get"
            | "worker_settings_get"
            | "worker_executor_availability"
            | "worker_task_plans"
            | "worker_dependencies_discover"
            | "worker_task_list"
            | "worker_task_status"
            | "worker_task_result"
            | "worker_task_read"
            | "worker_task_wait"
            | "observe_operation"
            | "web_confirmation_snapshot"
            | "gateway_listener_status"
            | "subscription_proxy_status"
            | "diagnostic_status"
    )
}
pub(super) fn auth_failure(error: AuthError) -> (StatusCode, &'static str) {
    (
        match error {
            AuthError::Required | AuthError::Invalid => StatusCode::UNAUTHORIZED,
            AuthError::RateLimited => StatusCode::TOO_MANY_REQUESTS,
            AuthError::Capacity => StatusCode::CONFLICT,
            AuthError::Unavailable | AuthError::ListenerUnavailable => {
                StatusCode::SERVICE_UNAVAILABLE
            }
        },
        error.code(),
    )
}
fn failure(status: StatusCode, code: &str) -> Reply {
    json_reply(
        status,
        serde_json::to_value(hiroute_product_session::failure::DesktopFailure::from(
            code.to_owned(),
        ))
        .unwrap_or(Value::Null),
    )
}
fn json_reply(status: StatusCode, value: Value) -> Reply {
    json_body(
        status,
        Bytes::from(serde_json::to_vec(&value).unwrap_or_default()),
    )
}
fn json_body(status: StatusCode, body: Bytes) -> Reply {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Full::new(body))
        .expect("fixed response")
}
fn headers(mut response: Reply) -> Reply {
    for (name, value) in [
        ("content-security-policy", CSP),
        ("referrer-policy", "no-referrer"),
        ("x-content-type-options", "nosniff"),
        ("cache-control", "no-store"),
    ] {
        response.headers_mut().insert(
            http::header::HeaderName::from_static(name),
            http::HeaderValue::from_static(value),
        );
    }
    response
}

#[cfg(test)]
mod tests {
    use super::audited;

    #[test]
    fn audit_policy_covers_current_console_catalog() {
        let reads = [
            "observation_read",
            "observation_capacity_get",
            "decision_connection_sources",
            "decision_services_v2",
            "decision_services_v3",
            "preview_decision_removal",
            "preview_decision_context",
            "decision_services",
            "desktop_snapshot",
            "plan_editor_options",
            "model_reference_query",
            "model_feed_status",
            "model_feed_remove_preview",
            "model_availability",
            "effective_price_query",
            "compute_management_snapshot",
            "compute_key_masks",
            "compute_scan",
            "compute_connection_options",
            "preview_compute_save",
            "get_compute_save_result",
            "compute_subscriptions",
            "get_subscription_check_result",
            "recover_subscription_check",
            "web_confirmation_snapshot",
            "trial_setup_snapshot",
            "agent_model_associations",
            "agent_home_summary",
            "trial_agent_choices",
            "trial_agent_model",
            "agent_snapshot",
            "preview_agent_previous_routing",
            "worker_settings_get",
            "worker_task_plans",
            "worker_executor_availability",
            "worker_dependencies_discover",
            "worker_task_list",
            "worker_task_status",
            "worker_task_result",
            "worker_task_read",
            "worker_task_wait",
            "gateway_listener_status",
            "subscription_proxy_status",
            "observe_operation",
            "diagnostic_status",
            "list_model_metadata",
            "get_model_metadata",
            "compute_defaults",
            "preview_compute_save_v3",
            "native_source_network",
            "preview_native_network_route",
            "preview_native_source_network",
            "preview_compute_save_v4",
            "compute_key_budgets",
            "preview_compute_key_budgets",
        ];
        // Several preview commands confirm and apply changes in the same call.
        let writes = [
            "observation_delete",
            "observation_capacity_set",
            "test_classifier_decision",
            "save_decision_service_v2",
            "save_decision_service_v3",
            "test_decision_service_v2",
            "test_decision_service_v3",
            "save_decision_service",
            "save_classifier_header_secret",
            "preview_rename",
            "preview_plan_editor",
            "refresh_route_references",
            "preview_restore_name",
            "preview_price_change",
            "model_feed_refresh",
            "model_feed_settings_apply",
            "model_feed_remove_apply",
            "prepare_discovered_model_connection",
            "register_protected_model_input",
            "release_protected_model_input",
            "check_model_connection",
            "check_registered_model_connection",
            "check_saved_model_connection",
            "cancel_model_connection_check",
            "apply_compute_save",
            "manage_subscription_login",
            "submit_subscription_login_callback",
            "check_subscription",
            "close_subscription_check",
            "release_subscription_check",
            "resolve_web_confirmation",
            "preview_agent_settings",
            "retry_agent_settings",
            "check_agent_authentication",
            "check_agent_live",
            "worker_settings_set",
            "worker_dependencies_select_prepare",
            "worker_dependencies_select_confirm",
            "worker_dependencies_select_cancel",
            "worker_task_cancel",
            "worker_task_confirm_residual",
            "worker_task_continue",
            "subscription_proxy_apply",
            "gateway_listener_apply",
            "gateway_listener_recover",
            "stop_observing",
            "set_diagnostic_level",
            "apply_native_source_network",
            "check_model_connection_v2",
            "check_registered_model_connection_v2",
            "check_saved_model_connection_v2",
        ];
        let mut reviewed = std::collections::BTreeSet::new();
        for (names, expected) in [(reads.as_slice(), false), (writes.as_slice(), true)] {
            for &name in names {
                assert!(
                    hiroute_product_session::catalog::product_command(name).is_some(),
                    "stale audit policy entry: {name}"
                );
                assert!(
                    reviewed.insert(name),
                    "duplicate audit policy entry: {name}"
                );
                assert_eq!(audited(name), expected, "audit policy for {name}");
            }
        }
        for command in hiroute_product_session::catalog::commands()
            .iter()
            .filter(|command| !command.host_only)
        {
            assert!(
                reviewed.contains(command.name.as_str()),
                "review audit policy for new console command: {}",
                command.name
            );
        }
    }

    #[test]
    fn unfamiliar_and_obsolete_commands_remain_audited() {
        for name in [
            "future_command",
            "compute_snapshot",
            "get_model_connection_check",
            "worker_plans",
            "worker_list",
            "worker_status",
            "worker_result",
            "worker_read",
            "worker_wait",
        ] {
            assert!(audited(name), "audit policy for {name}");
        }
    }
}
