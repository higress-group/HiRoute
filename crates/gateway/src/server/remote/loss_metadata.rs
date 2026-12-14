//! Opt-in metadata from the real LossRPC client and its parsed tonic response.
//! Neither original JSON bytes nor credentials are written. This grants no ACK authority.
use super::metadata::{append, hex, now};
use hiroute_control_protocol::loss::v1::{ReportLossEvidenceRequest, ReportLossEvidenceResponse};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

static SERIAL: AtomicU64 = AtomicU64::new(1);
// Observation bounds only: larger messages still follow the unchanged RPC path.
const MAX_METADATA_BYTES: usize = 64 * 1024;
pub(super) struct Observation {
    path: PathBuf,
    id: String,
    request: Value,
    finished: bool,
}
fn request_metadata(request: &ReportLossEvidenceRequest) -> Option<Value> {
    if [
        &request.workspace_id,
        &request.control_epoch,
        &request.batch_id,
    ]
    .iter()
    .any(|value| value.len() > 256)
        || request.registration.len() > MAX_METADATA_BYTES
        || request.declarations.len() > 32
        || request
            .declarations
            .iter()
            .any(|bytes| bytes.len() > MAX_METADATA_BYTES)
        || request.instance.as_ref().is_some_and(|i| {
            [
                &i.namespace,
                &i.service_account,
                &i.pod_name,
                &i.pod_uid,
                &i.process_epoch,
            ]
            .iter()
            .any(|value| value.len() > 256)
        })
    {
        return None;
    }
    Some(json!({
        "workspace_id":request.workspace_id,"control_epoch":request.control_epoch,"batch_id":request.batch_id,
        "instance":request.instance.as_ref().map(|i|json!({"namespace":i.namespace,"service_account":i.service_account,"pod_name":i.pod_name,"pod_uid":i.pod_uid,"process_epoch":i.process_epoch})),
        "registration_bytes":request.registration.len(),"registration_sha256":hex(&Sha256::digest(&request.registration)),
        "declarations":request.declarations.iter().enumerate().map(|(index,bytes)|json!({"index":index,"bytes":bytes.len(),"sha256":hex(&Sha256::digest(bytes))})).collect::<Vec<_>>()
    }))
}
fn response_metadata(response: &ReportLossEvidenceResponse) -> Option<Value> {
    if response.control_epoch.len() > 256 || response.batch_id.len() > 256 {
        return None;
    }
    Some(json!({"control_epoch":response.control_epoch,"batch_id":response.batch_id}))
}
impl Observation {
    pub(super) fn start(request: &ReportLossEvidenceRequest) -> Option<Self> {
        Self::at(
            crate::server::test_control::observation_marker("loss-rpc-client.jsonl")?,
            request,
        )
    }
    fn at(path: PathBuf, request: &ReportLossEvidenceRequest) -> Option<Self> {
        let observation = Self {
            path,
            id: format!(
                "loss-client-{}-{}",
                std::process::id(),
                SERIAL.fetch_add(1, Ordering::Relaxed)
            ),
            request: request_metadata(request)?,
            finished: false,
        };
        observation.emit("operation_started", None, None);
        Some(observation)
    }
    pub(super) fn dispatched(&self) {
        self.emit("dispatched", None, None);
    }
    pub(super) fn finish(
        mut self,
        stage: &str,
        response: Option<&ReportLossEvidenceResponse>,
        code: Option<&str>,
    ) {
        self.finished = true;
        self.emit(stage, response, code);
    }
    fn emit(&self, stage: &str, response: Option<&ReportLossEvidenceResponse>, code: Option<&str>) {
        if let Some(at) = now() {
            let safe_response = response.and_then(response_metadata);
            let response_fields_within_bounds = response.map(|_| safe_response.is_some());
            let _ = append(
                &self.path,
                &json!({"format_version":1,"source":"gateway.shared_management_channel","rpc":"ReportLossEvidence",
                "pid":std::process::id(),"rpc_id":self.id,"at_ns":at,"stage":stage,"request":self.request,
                "response":safe_response,"response_fields_within_bounds":response_fields_within_bounds,"code":code}),
            );
        }
    }
}
impl Drop for Observation {
    fn drop(&mut self) {
        if !self.finished {
            self.emit("dropped_unconfirmed", None, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    struct Directory(PathBuf);
    impl Directory {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "hiroute-loss-metadata-{}-{}",
                std::process::id(),
                SERIAL.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
            Self(path.canonicalize().unwrap())
        }
        fn rows(&self) -> Vec<Value> {
            std::fs::read_to_string(self.0.join("loss.jsonl"))
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        }
    }
    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn request() -> ReportLossEvidenceRequest {
        ReportLossEvidenceRequest {
            workspace_id: "workspace".into(),
            control_epoch: "epoch".into(),
            batch_id: "batch".into(),
            registration: b"private-registration-token-must-not-be-captured".to_vec(),
            declarations: vec![b"private-declaration-payload-must-not-be-captured".to_vec()],
            ..Default::default()
        }
    }
    #[test]
    fn actual_loss_response_and_original_hashes_are_retained_without_raw_bytes() {
        let directory = Directory::new();
        let request = request();
        let observation = Observation::at(directory.0.join("loss.jsonl"), &request).unwrap();
        observation.dispatched();
        observation.finish(
            "response_received",
            Some(&ReportLossEvidenceResponse {
                control_epoch: "actual-other-epoch".into(),
                batch_id: "actual-other-batch".into(),
            }),
            None,
        );
        let text = std::fs::read_to_string(directory.0.join("loss.jsonl")).unwrap();
        assert!(!text.contains(std::str::from_utf8(&request.registration).unwrap()));
        assert!(!text.contains(std::str::from_utf8(&request.declarations[0]).unwrap()));
        let rows = directory.rows();
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().all(|row| row["rpc_id"] == rows[0]["rpc_id"]));
        let fields = rows[2]["request"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            fields,
            [
                "workspace_id",
                "control_epoch",
                "batch_id",
                "instance",
                "registration_bytes",
                "registration_sha256",
                "declarations"
            ]
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>()
        );
        assert_eq!(
            rows[2]["request"]["declarations"][0]
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect::<std::collections::BTreeSet<_>>(),
            ["index", "bytes", "sha256"]
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>()
        );
        assert_eq!(
            rows[2]["request"]["registration_sha256"],
            hex(&Sha256::digest(&request.registration))
        );
        assert_eq!(
            rows[2]["request"]["declarations"][0]["sha256"],
            hex(&Sha256::digest(&request.declarations[0]))
        );
        assert_eq!(rows[2]["response"]["control_epoch"], "actual-other-epoch");
        assert_eq!(rows[2]["response"]["batch_id"], "actual-other-batch");
        assert!(rows[2]["response"].get("committed").is_none());
        assert_eq!(rows[2]["stage"], "response_received");
        assert_eq!(rows[2]["response_fields_within_bounds"], true);
    }
    #[test]
    fn cancellation_never_fabricates_a_parsed_loss_receipt() {
        let directory = Directory::new();
        let observation = Observation::at(directory.0.join("loss.jsonl"), &request()).unwrap();
        observation.dispatched();
        drop(observation);
        let rows = directory.rows();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[2]["stage"], "dropped_unconfirmed");
        assert!(rows[2]["response"].is_null());
    }
    #[test]
    fn observation_bounds_skip_capture_and_nonprivate_files_remain_untouched() {
        let directory = Directory::new();
        let mut oversized = request();
        oversized.registration = vec![0; MAX_METADATA_BYTES + 1];
        assert!(Observation::at(directory.0.join("loss.jsonl"), &oversized).is_none());
        assert!(!directory.0.join("loss.jsonl").exists());
        let target = directory.0.join("loss.jsonl");
        std::fs::write(&target, b"untouched").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        Observation::at(target.clone(), &request()).unwrap().finish(
            "rpc_error",
            None,
            Some("Unavailable"),
        );
        assert_eq!(std::fs::read(target).unwrap(), b"untouched");
    }

    #[test]
    fn oversized_response_fields_are_not_copied_into_metadata() {
        let directory = Directory::new();
        Observation::at(directory.0.join("loss.jsonl"), &request())
            .unwrap()
            .finish(
                "response_received",
                Some(&ReportLossEvidenceResponse {
                    control_epoch: "x".repeat(257),
                    batch_id: "actual".into(),
                }),
                None,
            );
        let rows = directory.rows();
        assert_eq!(rows[1]["stage"], "response_received");
        assert!(rows[1]["response"].is_null());
        assert_eq!(rows[1]["response_fields_within_bounds"], false);
    }
}
