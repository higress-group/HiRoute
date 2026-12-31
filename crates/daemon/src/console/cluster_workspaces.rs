//! Owner-authenticated multi-workspace Cluster Management endpoints.
use super::{
    auth::SessionIdentity,
    content_capture::{Failure, INVALID, now_unix_ms, parse_json_object, verify_active_session},
    contexts::Context,
    server::Server,
};
use hiroute_domain::{PortError, PortErrorCode, WorkspaceId};
use http::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

const UNAVAILABLE: Failure = (
    StatusCode::SERVICE_UNAVAILABLE,
    "CLUSTER_WORKSPACES_UNAVAILABLE",
);

#[derive(Clone, Copy)]
pub(super) enum Command {
    ReadWorkspaces,
    CreateWorkspace,
    UpdateWorkspace,
    ArchiveWorkspace,
    IssueJoinToken,
    RevokeJoinToken,
    RevokeNode,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyInput {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateWorkspaceInput {
    workspace_id: String,
    display_name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateWorkspaceInput {
    workspace_id: String,
    display_name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ArchiveWorkspaceInput {
    workspace_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IssueJoinTokenInput {
    workspace_id: String,
    ttl_seconds: u32,
    max_nodes: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RevokeJoinTokenInput {
    workspace_id: String,
    grant_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RevokeNodeInput {
    workspace_id: String,
    node_id: String,
}

impl Command {
    pub(super) fn from_path(path: &str) -> Option<Self> {
        match path {
            "/cluster/workspaces/read" => Some(Self::ReadWorkspaces),
            "/cluster/workspaces/create" => Some(Self::CreateWorkspace),
            "/cluster/workspaces/update" => Some(Self::UpdateWorkspace),
            "/cluster/workspaces/archive" => Some(Self::ArchiveWorkspace),
            "/cluster/join-tokens/create" => Some(Self::IssueJoinToken),
            "/cluster/join-tokens/revoke" => Some(Self::RevokeJoinToken),
            "/cluster/nodes/revoke" => Some(Self::RevokeNode),
            _ => None,
        }
    }

    pub(super) async fn execute(
        self,
        server: Arc<Server>,
        identity: SessionIdentity,
        context: Arc<Context>,
        context_id: &str,
        body: &[u8],
    ) -> Result<Value, Failure> {
        let context_id = context_id.to_owned();
        let body = body.to_vec();
        tokio::task::spawn_blocking(move || {
            let capture = server
                .content_capture
                .as_ref()
                .ok_or((StatusCode::NOT_FOUND, "COMMAND_UNKNOWN"))?;
            let registry = capture
                .registry
                .as_ref()
                .ok_or((StatusCode::NOT_FOUND, "COMMAND_UNKNOWN"))?;
            let action = match self {
                Self::ReadWorkspaces => None,
                Self::CreateWorkspace => Some("cluster_workspace_create"),
                Self::UpdateWorkspace => Some("cluster_workspace_update"),
                Self::ArchiveWorkspace => Some("cluster_workspace_archive"),
                Self::IssueJoinToken => Some("cluster_join_token_create"),
                Self::RevokeJoinToken => Some("cluster_join_token_revoke"),
                Self::RevokeNode => Some("cluster_node_revoke"),
            };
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
            let directory = registry.directory();
            let now_ms = u64::try_from(now_unix_ms(UNAVAILABLE)?).map_err(|_| UNAVAILABLE)?;
            match self {
                Self::ReadWorkspaces => {
                    let _: EmptyInput = parse_json_object(&body)?;
                    let default_ws = registry.default_workspace();
                    // Ensure the startup default workspace row exists even before
                    // SyncConfig is attached or if a cluster was upgraded in place.
                    directory
                        .ensure_default_workspace(default_ws, default_ws.as_str(), now_ms)
                        .map_err(map_error)?;
                    let entries = directory.list_cluster_overview().map_err(map_error)?;
                    let pool = registry.repository().pool_metrics();
                    let origins = capture.test_gateway_origins_snapshot();
                    let workspaces: Vec<Value> = entries
                        .into_iter()
                        .map(|entry| {
                            let is_default = entry.workspace_id == default_ws.as_str();
                            let test_origin = WorkspaceId::parse(entry.workspace_id.clone())
                                .ok()
                                .is_some_and(|ws| origins.contains_key(&ws));
                            let instances_json = serde_json::to_value(&entry.instances)
                                .unwrap_or_else(|_| json!({ "instances": [], "truncated": false }));
                            json!({
                                "workspaceId": entry.workspace_id,
                                "displayName": entry.display_name,
                                "status": entry.status,
                                "createdAtMs": entry.created_at_ms,
                                "updatedAtMs": entry.updated_at_ms,
                                "isDefault": is_default,
                                "nodes": entry.nodes,
                                "grants": entry.grants,
                                "target": entry.target,
                                "instances": instances_json["instances"],
                                "truncated": instances_json["truncated"],
                                "testGatewayOriginConfigured": test_origin,
                            })
                        })
                        .collect();
                    Ok(json!({
                        "defaultWorkspaceId": default_ws.as_str(),
                        "pool": pool,
                        "workspaces": workspaces,
                    }))
                }
                Self::CreateWorkspace => {
                    let input: CreateWorkspaceInput = parse_json_object(&body)?;
                    let ws = WorkspaceId::parse(input.workspace_id).map_err(|_| INVALID)?;
                    let workspace = directory
                        .create_workspace(&ws, &input.display_name, now_ms)
                        .map_err(map_error)?;
                    if let Err(error) = registry.initialize_new_workspace(&ws) {
                        eprintln!(
                            "management workspace initialization deferred workspace={}: {error}",
                            ws.as_str()
                        );
                    }
                    Ok(json!({
                        "workspace": workspace,
                    }))
                }
                Self::UpdateWorkspace => {
                    let input: UpdateWorkspaceInput = parse_json_object(&body)?;
                    let ws = WorkspaceId::parse(input.workspace_id).map_err(|_| INVALID)?;
                    let workspace = directory
                        .update_workspace(&ws, &input.display_name, now_ms)
                        .map_err(map_error)?;
                    Ok(json!({ "workspace": workspace }))
                }
                Self::ArchiveWorkspace => {
                    let input: ArchiveWorkspaceInput = parse_json_object(&body)?;
                    let ws = WorkspaceId::parse(input.workspace_id).map_err(|_| INVALID)?;
                    if &ws == registry.default_workspace() {
                        return Err((StatusCode::CONFLICT, "WORKSPACE_DEFAULT_PROTECTED"));
                    }
                    let workspace = directory
                        .archive_workspace(&ws, now_ms)
                        .map_err(map_error)?;
                    Ok(json!({ "workspace": workspace }))
                }
                Self::IssueJoinToken => {
                    let input: IssueJoinTokenInput = parse_json_object(&body)?;
                    let ws = WorkspaceId::parse(input.workspace_id).map_err(|_| INVALID)?;
                    let (grant, token) = directory
                        .create_join_token(&ws, input.ttl_seconds, input.max_nodes)
                        .map_err(map_error)?;
                    Ok(json!({"grant":grant,"token":token}))
                }
                Self::RevokeJoinToken => {
                    let input: RevokeJoinTokenInput = parse_json_object(&body)?;
                    let ws = WorkspaceId::parse(input.workspace_id).map_err(|_| INVALID)?;
                    directory
                        .revoke_join_token(&ws, &input.grant_id)
                        .map_err(map_error)?;
                    Ok(json!({"ok":true}))
                }
                Self::RevokeNode => {
                    let input: RevokeNodeInput = parse_json_object(&body)?;
                    let ws = WorkspaceId::parse(input.workspace_id).map_err(|_| INVALID)?;
                    directory
                        .revoke_node(&ws, &input.node_id)
                        .map_err(map_error)?;
                    Ok(json!({"ok":true}))
                }
            }
        })
        .await
        .map_err(|_| UNAVAILABLE)?
    }
}

fn map_error(error: PortError) -> Failure {
    match (error.code, error.context) {
        (PortErrorCode::InvalidData, _) => INVALID,
        (PortErrorCode::NotFound, "workspace_directory.missing") => {
            (StatusCode::NOT_FOUND, "WORKSPACE_NOT_FOUND")
        }
        (PortErrorCode::NotFound, "workspace_directory.grant.missing") => {
            (StatusCode::NOT_FOUND, "JOIN_GRANT_NOT_FOUND")
        }
        (PortErrorCode::Conflict, "workspace_directory.exists") => {
            (StatusCode::CONFLICT, "WORKSPACE_ALREADY_EXISTS")
        }
        (PortErrorCode::Conflict, "workspace_directory.archived")
        | (PortErrorCode::Conflict, "workspace_directory.already_archived") => {
            (StatusCode::CONFLICT, "WORKSPACE_ARCHIVED")
        }
        (PortErrorCode::NotFound, "workspace_directory.node.missing") => {
            (StatusCode::NOT_FOUND, "NODE_NOT_FOUND")
        }
        (PortErrorCode::Conflict, _) => (StatusCode::CONFLICT, "CLUSTER_WORKSPACES_CONFLICT"),
        (PortErrorCode::PermissionDenied, _) => {
            (StatusCode::FORBIDDEN, "CLUSTER_WORKSPACES_DENIED")
        }
        _ => UNAVAILABLE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cluster_paths_and_strict_inputs_reject_unknown_fields() {
        assert!(Command::from_path("/cluster/workspaces/read").is_some());
        assert!(Command::from_path("/cluster/workspaces/create").is_some());
        assert!(Command::from_path("/cluster/workspaces/update").is_some());
        assert!(Command::from_path("/cluster/workspaces/archive").is_some());
        assert!(Command::from_path("/cluster/workloads/bind").is_none());
        assert!(Command::from_path("/cluster/join-tokens/create").is_some());
        assert!(Command::from_path("/cluster/join-tokens/revoke").is_some());
        assert!(Command::from_path("/cluster/nodes/revoke").is_some());
        assert!(
            parse_json_object::<IssueJoinTokenInput>(
                br#"{"workspace_id":"ws-a","ttl_seconds":600,"max_nodes":3}"#
            )
            .is_ok()
        );
        assert!(
            parse_json_object::<RevokeNodeInput>(
                br#"{"workspace_id":"ws-a","node_id":"id","force":true}"#
            )
            .is_err()
        );
        assert!(Command::from_path("/cluster/workloads/unbind").is_none());
        assert!(Command::from_path("/cluster/workspaces/drain").is_none());

        assert!(
            parse_json_object::<CreateWorkspaceInput>(
                br#"{"workspace_id":"ws-a","display_name":"Alpha","copy_template_from":"default"}"#
            )
            .is_err()
        );
        assert!(parse_json_object::<CreateWorkspaceInput>(
            br#"{"workspace_id":"ws-a","display_name":"Alpha","initial_workload":{"namespace":"ns","service_account":"sa"}}"#
        )
        .is_err());
        assert!(
            parse_json_object::<ArchiveWorkspaceInput>(br#"{"workspace_id":"ws-a","force":true}"#)
                .is_err()
        );
    }
}
