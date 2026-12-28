//! Read-only workspace endpoint, available only to authenticated Management owners.
use super::{
    auth::SessionIdentity,
    content_capture::{Failure, parse_json_object, verify_active_session},
    contexts::Context,
    server::Server,
};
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

pub(super) async fn read(
    server: Arc<Server>,
    identity: SessionIdentity,
    context: Arc<Context>,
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
        let instances = management
            .repository
            .gateway_instances()
            .map_err(|_| UNAVAILABLE)?;
        verify()?;
        serde_json::to_value(instances).map_err(|_| UNAVAILABLE)
    })
    .await
    .map_err(|_| UNAVAILABLE)?
}
