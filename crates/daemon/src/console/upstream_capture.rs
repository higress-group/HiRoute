//! Owner-authenticated reads of retained upstream evidence, scoped by the server.
use super::{auth::SessionIdentity, contexts::Context, http::auth_failure, server::Server};
use bytes::Bytes;
use hiroute_domain::{LogicalRequestId, ObservationQueryError, ObservationReaderContext};
use http::StatusCode;
use serde::Deserialize;
use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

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

type Failure = (StatusCode, &'static str);
const INVALID: Failure = (StatusCode::BAD_REQUEST, "REQUEST_INVALID");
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
    body: &[u8],
) -> Result<Bytes, Failure> {
    if body.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
        return Err(INVALID);
    }
    let input: Input = serde_json::from_slice(body).map_err(|_| INVALID)?;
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
        {
            let mut auth = server.control.auth.lock().map_err(|_| UNAVAILABLE)?;
            if !context.is_active() || !auth.session_active(&identity.id) {
                return Err(auth_failure(super::auth::AuthError::Required));
            }
        }
        if server.stop.is_cancelled() {
            return Err(UNAVAILABLE);
        }
        let store = capture.upstream_captures.get().ok_or(UNAVAILABLE)?;
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| UNAVAILABLE)?
            .as_millis();
        let now_ms = i64::try_from(now_ms).map_err(|_| UNAVAILABLE)?;
        // Scope and permission come exclusively from the authenticated owner
        // session and the management process; neither can be supplied by JSON.
        let reader = ObservationReaderContext::local_user(
            capture.repository.workspace().clone(),
            identity.id.clone(),
            0,
            i64::try_from(identity.expires.saturating_mul(1000)).map_err(|_| UNAVAILABLE)?,
            true,
            false,
        )
        .map_err(query_failure)?;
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
        let mut auth = server.control.auth.lock().map_err(|_| UNAVAILABLE)?;
        if !context.is_active() || !auth.session_active(&identity.id) {
            return Err(auth_failure(super::auth::AuthError::Required));
        }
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
