//! Owner-authenticated reads of retained upstream evidence, scoped by the server.
use super::{
    auth::SessionIdentity,
    content_capture::{
        Failure, INVALID, now_unix_ms, owner_reader_context, parse_json_object,
        verify_active_session,
    },
    contexts::Context,
    server::Server,
};
use bytes::Bytes;
use hiroute_domain::{LogicalRequestId, ObservationQueryError, WorkspaceId};
use http::StatusCode;
use serde::Deserialize;
use std::sync::Arc;

use tokio::sync::{Semaphore, SemaphorePermit};

static READ_REPLIES: Semaphore = Semaphore::const_new(4);

struct CaptureReply {
    json: Vec<u8>,
    _credit: SemaphorePermit<'static>,
}

impl AsRef<[u8]> for CaptureReply {
    fn as_ref(&self) -> &[u8] {
        &self.json
    }
}

const UNAVAILABLE: Failure = (
    StatusCode::SERVICE_UNAVAILABLE,
    "UPSTREAM_CAPTURE_UNAVAILABLE",
);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    request_id: String,
    after_attempt: Option<u32>,
    limit: u16,
    encoding: Option<Encoding>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Encoding {
    Base64,
}

pub(super) async fn read(
    server: Arc<Server>,
    identity: SessionIdentity,
    context: Arc<Context>,
    workspace: WorkspaceId,
    body: &[u8],
) -> Result<Bytes, Failure> {
    let input: Input = parse_json_object(body)?;
    let request = LogicalRequestId::parse(&input.request_id).map_err(|_| INVALID)?;
    if input.limit == 0 || input.limit > 4 {
        return Err(INVALID);
    }
    let credit = READ_REPLIES
        .try_acquire()
        .map_err(|_| query_failure(ObservationQueryError::ReaderBusy))?;
    tokio::task::spawn_blocking(move || {
        let capture = server
            .content_capture
            .as_ref()
            .ok_or((StatusCode::FORBIDDEN, "UPSTREAM_CAPTURE_DENIED"))?;
        verify_active_session(&server, &identity, &context, UNAVAILABLE, None)?;
        if server.stop.is_cancelled() {
            return Err(UNAVAILABLE);
        }
        let store = capture
            .workspace_observation_store(&workspace)?
            .ok_or(UNAVAILABLE)?;
        let now_ms = now_unix_ms(UNAVAILABLE)?;
        // Scope and permission come exclusively from the authenticated owner
        // session and the management process; neither can be supplied by JSON.
        let reader = owner_reader_context(&workspace, &identity, UNAVAILABLE, query_failure)?;
        let page = store
            .upstream_wire_captures_json(
                &reader,
                &request,
                input.after_attempt,
                input.limit,
                now_ms,
                input.encoding.is_some(),
            )
            .map_err(query_failure)?;
        verify_active_session(&server, &identity, &context, UNAVAILABLE, None)?;
        if server.stop.is_cancelled() {
            return Err(UNAVAILABLE);
        }
        // Network backpressure can retain the reply after the handler returns.
        Ok(Bytes::from_owner(CaptureReply {
            json: page,
            _credit: credit,
        }))
    })
    .await
    .map_err(|_| UNAVAILABLE)?
}

fn query_failure(error: ObservationQueryError) -> Failure {
    match error {
        ObservationQueryError::Unauthorized => (StatusCode::FORBIDDEN, "UPSTREAM_CAPTURE_DENIED"),
        ObservationQueryError::InvalidQuery => INVALID,
        ObservationQueryError::StalePreview => {
            (StatusCode::CONFLICT, "UPSTREAM_CAPTURE_INVALIDATED")
        }
        ObservationQueryError::NotFound => (StatusCode::NOT_FOUND, "UPSTREAM_CAPTURE_NOT_FOUND"),
        ObservationQueryError::ReaderBusy => {
            (StatusCode::SERVICE_UNAVAILABLE, "OBSERVATION_QUERY_BUSY")
        }
        ObservationQueryError::ReadTimeout => {
            (StatusCode::REQUEST_TIMEOUT, "OBSERVATION_READ_TIMEOUT")
        }
        _ => UNAVAILABLE,
    }
}
