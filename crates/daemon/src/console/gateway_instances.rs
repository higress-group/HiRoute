//! Read-only workspace endpoint, available only to authenticated Management owners.
use super::{
    auth::SessionIdentity,
    content_capture::{Failure, parse_json_object, verify_active_session},
    contexts::Context,
    server::Server,
};
use hiroute_domain::WorkspaceId;
use http::StatusCode;
use serde::Deserialize;
use serde_json::Value;
use std::sync::Arc;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {}

const UNAVAILABLE: Failure = (
    StatusCode::SERVICE_UNAVAILABLE,
    "GATEWAY_INSTANCES_UNAVAILABLE",
);

pub(super) enum Query {
    Instances,
    Pool,
}

impl Query {
    pub(super) fn from_path(path: &str) -> Option<Self> {
        match path {
            "/workspace/gateway-instances/read" => Some(Self::Instances),
            "/workspace/gateway-instances/pool" => Some(Self::Pool),
            _ => None,
        }
    }
}

pub(super) async fn read(
    query: Query,
    server: Arc<Server>,
    identity: SessionIdentity,
    context: Arc<Context>,
    workspace: WorkspaceId,
    body: &[u8],
) -> Result<Value, Failure> {
    let _: Input = parse_json_object(body)?;
    tokio::task::spawn_blocking(move || {
        let management = server
            .content_capture
            .as_ref()
            .ok_or((StatusCode::FORBIDDEN, "GATEWAY_INSTANCES_DENIED"))?;
        let verify = || {
            verify_active_session(&server, &identity, &context, UNAVAILABLE, None)?;
            if server.stop.is_cancelled() {
                return Err(UNAVAILABLE);
            }
            Ok(())
        };
        verify()?;
        let repository = management.workspace_repository(&workspace)?;
        let reply = match query {
            Query::Instances => {
                serde_json::to_value(repository.gateway_instances().map_err(|_| UNAVAILABLE)?)
            }
            Query::Pool => serde_json::to_value(repository.pool_metrics()),
        }
        .map_err(|_| UNAVAILABLE)?;
        verify()?;
        Ok(reply)
    })
    .await
    .map_err(|_| UNAVAILABLE)?
}
