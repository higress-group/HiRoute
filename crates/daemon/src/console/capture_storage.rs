//! Owner-scoped management of optional capture retention and capacity.
use super::{auth::SessionIdentity, contexts::Context, http::auth_failure, server::Server};
use hiroute_domain::{ObservationPrincipalV1, ObservationQueryError, ObservationReaderContext};
use hiroute_management_storage::observation_query::capture_storage::CaptureStorageStatus;
use http::StatusCode;
use serde::Deserialize;
use serde_json::Value;
use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

type Failure = (StatusCode, &'static str);
const INVALID: Failure = (StatusCode::BAD_REQUEST, "REQUEST_INVALID");
const UNAVAILABLE: Failure = (
    StatusCode::SERVICE_UNAVAILABLE,
    "CAPTURE_STORAGE_UNAVAILABLE",
);

#[derive(Clone, Copy)]
pub(super) enum Command {
    Read,
    Set,
    Cleanup,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadInput {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetInput {
    expected_revision: String,
    capacity_bytes: u64,
    retention_days: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CleanupInput {
    expected_revision: String,
}

enum Operation {
    Read,
    Set {
        revision: u64,
        capacity: u64,
        days: u32,
    },
    Cleanup {
        revision: u64,
    },
}

impl Operation {
    fn check_available(&self, stopping: bool, managed_available: bool) -> Result<(), Failure> {
        if stopping || (!managed_available && !matches!(self, Self::Read)) {
            return Err(UNAVAILABLE);
        }
        Ok(())
    }
}

fn response(status: CaptureStorageStatus, managed_available: bool) -> Result<Value, Failure> {
    let revision = status.revision.to_string();
    let mut value = serde_json::to_value(status).map_err(|_| UNAVAILABLE)?;
    value["revision"] = Value::String(revision);
    value["managed_available"] = Value::Bool(managed_available);
    Ok(value)
}

fn revision(value: &str) -> Result<u64, Failure> {
    let revision: u64 = value.parse().map_err(|_| INVALID)?;
    if revision.to_string() != value {
        return Err(INVALID);
    }
    Ok(revision)
}

impl Command {
    pub(super) fn from_path(path: &str) -> Option<Self> {
        match path {
            "/workspace/capture-storage/read" => Some(Self::Read),
            "/workspace/capture-storage/set" => Some(Self::Set),
            "/workspace/capture-storage/cleanup" => Some(Self::Cleanup),
            _ => None,
        }
    }

    fn parse(self, body: &[u8]) -> Result<Operation, Failure> {
        if body.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
            return Err(INVALID);
        }
        match self {
            Self::Read => {
                serde_json::from_slice::<ReadInput>(body).map_err(|_| INVALID)?;
                Ok(Operation::Read)
            }
            Self::Set => {
                let input: SetInput = serde_json::from_slice(body).map_err(|_| INVALID)?;
                Ok(Operation::Set {
                    revision: revision(&input.expected_revision)?,
                    capacity: input.capacity_bytes,
                    days: input.retention_days,
                })
            }
            Self::Cleanup => {
                let input: CleanupInput = serde_json::from_slice(body).map_err(|_| INVALID)?;
                Ok(Operation::Cleanup {
                    revision: revision(&input.expected_revision)?,
                })
            }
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
        let operation = self.parse(body)?;
        let context_id = context_id.to_owned();
        tokio::task::spawn_blocking(move || {
            let capture = server
                .content_capture
                .as_ref()
                .ok_or((StatusCode::FORBIDDEN, "CAPTURE_STORAGE_DENIED"))?;
            {
                let mut auth = server.control.auth.lock().map_err(|_| UNAVAILABLE)?;
                if !context.is_active() || !auth.session_active(&identity.id) {
                    return Err(auth_failure(super::auth::AuthError::Required));
                }
                let action = match operation {
                    Operation::Read => None,
                    Operation::Set { .. } => Some("workspace_capture_storage_set"),
                    Operation::Cleanup { .. } => Some("workspace_capture_storage_cleanup"),
                };
                if let Some(action) = action {
                    auth.audit_command(&identity, &context_id, action, None)
                        .map_err(auth_failure)?;
                }
            }
            let managed_available = capture.managed_available();
            operation.check_available(server.stop.is_cancelled(), managed_available)?;
            let store = capture.upstream_captures.get().ok_or(UNAVAILABLE)?;
            let now = i64::try_from(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_err(|_| UNAVAILABLE)?
                    .as_millis(),
            )
            .map_err(|_| UNAVAILABLE)?;
            let reader = ObservationReaderContext::local_user(
                capture.repository.workspace().clone(),
                identity.id,
                0,
                i64::try_from(identity.expires.saturating_mul(1000)).map_err(|_| UNAVAILABLE)?,
                true,
                false,
            )
            .map_err(failure)?;
            let principal = ObservationPrincipalV1::local_user(reader.workspace().clone());
            let status = match operation {
                Operation::Read => store.capture_storage_status(&reader, now),
                Operation::Set {
                    revision,
                    capacity,
                    days,
                } => store
                    .set_capture_storage_policy(&reader, &principal, revision, capacity, days, now),
                Operation::Cleanup { revision } => {
                    store.cleanup_capture_storage(&reader, &principal, revision, now)
                }
            }
            .map_err(failure)?;
            response(status, managed_available)
        })
        .await
        .map_err(|_| UNAVAILABLE)?
    }
}

fn failure(error: ObservationQueryError) -> Failure {
    match error {
        ObservationQueryError::Unauthorized => (StatusCode::FORBIDDEN, "CAPTURE_STORAGE_DENIED"),
        ObservationQueryError::InvalidQuery => INVALID,
        ObservationQueryError::RevisionConflict => {
            (StatusCode::CONFLICT, "CAPTURE_STORAGE_CONFLICT")
        }
        ObservationQueryError::ReaderBusy => {
            (StatusCode::SERVICE_UNAVAILABLE, "OBSERVATION_QUERY_BUSY")
        }
        ObservationQueryError::ReadTimeout => {
            (StatusCode::REQUEST_TIMEOUT, "OBSERVATION_READ_TIMEOUT")
        }
        _ => UNAVAILABLE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unmanaged_capture_allows_reads_and_rejects_mutations() {
        for (command, body, unmanaged_result) in [
            (Command::Read, b"{}".as_slice(), Ok(())),
            (
                Command::Set,
                br#"{"expected_revision":"0","capacity_bytes":1048576,"retention_days":1}"#,
                Err(UNAVAILABLE),
            ),
            (
                Command::Cleanup,
                br#"{"expected_revision":"0"}"#,
                Err(UNAVAILABLE),
            ),
        ] {
            let operation = command.parse(body).unwrap();
            assert_eq!(operation.check_available(false, false), unmanaged_result);
            assert_eq!(operation.check_available(false, true), Ok(()));
            for managed_available in [false, true] {
                assert_eq!(
                    operation.check_available(true, managed_available),
                    Err(UNAVAILABLE)
                );
            }
        }
    }

    #[test]
    fn status_reports_actual_management_availability_and_lossless_revision() {
        use hiroute_management_storage::observation_query::capture_storage::CaptureCapacityState;

        for managed_available in [false, true] {
            let value = response(
                CaptureStorageStatus {
                    revision: 9007199254740993,
                    capacity_bytes: 512 * 1024 * 1024,
                    retained_bytes: 0,
                    retention_days: 7,
                    rejected_captures: 0,
                    last_rejected_at_ms: None,
                    last_rejected_bytes: None,
                    last_cleanup_at_ms: None,
                    last_cleanup_bytes: 0,
                    capacity_state: CaptureCapacityState::Available,
                    cleanup_pending: false,
                },
                managed_available,
            )
            .unwrap();
            assert_eq!(value["managed_available"], managed_available);
            assert_eq!(value["revision"], "9007199254740993");
            assert_eq!(value["retention_days"], 7);
        }
    }

    #[test]
    fn input_is_strict_and_cannot_select_a_workspace() {
        assert!(Command::Read.parse(br#"{"workspace":"other"}"#).is_err());
        assert!(Command::Read.parse(b"[]").is_err());
        assert!(
            Command::Set
                .parse(br#"{"expected_revision":"01","capacity_bytes":1048576,"retention_days":1}"#)
                .is_err()
        );
        assert!(
            Command::Cleanup
                .parse(br#"{"expected_revision":"0","workspace":"other"}"#)
                .is_err()
        );
        assert!(
            Command::Set
                .parse(br#"{"expected_revision":"0","capacity_bytes":1048576,"retention_days":1}"#)
                .is_ok()
        );
        assert!(
            Command::Cleanup
                .parse(br#"{"expected_revision":"0"}"#)
                .is_ok()
        );
    }
}
