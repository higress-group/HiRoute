//! Opt-in local acceptance metadata around the real shared-channel call.
//! No envelope, token, provider secret or HMAC is written; this is not an ACK authority.
use hiroute_control_protocol::v1::{ReportUsageBatchRequest, ReportUsageBatchResponse};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::{
    fs::OpenOptions,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

static SERIAL: AtomicU64 = AtomicU64::new(1);
static WRITER: Mutex<()> = Mutex::new(());
pub(super) struct Observation {
    path: PathBuf,
    id: String,
    request: Value,
    finished: bool,
}
pub(in crate::server::remote) fn now() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos()
        .try_into()
        .ok()
}
pub(in crate::server::remote) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
fn request_metadata(request: &ReportUsageBatchRequest) -> Option<Value> {
    if request.records.len() > 32
        || request.batch_id.len() > 256
        || request.control_epoch.len() > 256
    {
        return None;
    }
    if request.instance.as_ref().is_some_and(|i| {
        [
            &i.namespace,
            &i.service_account,
            &i.pod_name,
            &i.pod_uid,
            &i.process_epoch,
        ]
        .iter()
        .any(|v| v.len() > 256)
    }) {
        return None;
    }
    for record in &request.records {
        if [
            &record.producer_epoch,
            &record.event_id,
            &record.request_id,
            &record.envelope_schema,
        ]
        .iter()
        .any(|v| v.len() > 256)
            || record.envelope_sha256.len() != 32
            || record.bundle_version.as_ref().is_some_and(|v| {
                v.workspace_id.len() > 256
                    || v.control_epoch.len() > 256
                    || v.bundle_sha256.len() != 32
            })
        {
            return None;
        }
    }
    Some(
        json!({"control_epoch":request.control_epoch,"batch_id":request.batch_id,
        "instance":request.instance.as_ref().map(|i|json!({"namespace":i.namespace,"service_account":i.service_account,
            "pod_name":i.pod_name,"pod_uid":i.pod_uid,"process_epoch":i.process_epoch})),
        "records":request.records.iter().map(|r|json!({"producer_epoch":r.producer_epoch,"stream":r.stream,"sequence":r.sequence,
            "event_id":r.event_id,"request_id":r.request_id,"envelope_schema":r.envelope_schema,
            "envelope_sha256":hex(&r.envelope_sha256),"envelope_actual_sha256":hex(&Sha256::digest(&r.envelope)),"envelope_bytes":r.envelope.len(),
            "bundle_version":r.bundle_version.as_ref().map(|v|json!({"workspace_id":v.workspace_id,"control_epoch":v.control_epoch,
                "bundle_revision":v.bundle_revision,"bundle_sha256":hex(&v.bundle_sha256)}))})).collect::<Vec<_>>()}),
    )
}
fn response_metadata(response: &ReportUsageBatchResponse) -> Value {
    json!({"control_epoch":response.control_epoch,"batch_id":response.batch_id,"committed":response.committed.iter()
        .map(|m|json!({"producer_epoch":m.producer_epoch,"stream":m.stream,"through_sequence":m.through_sequence})).collect::<Vec<_>>()})
}
impl Observation {
    pub(super) fn start(request: &ReportUsageBatchRequest) -> Option<Self> {
        Self::at(
            crate::server::test_control::observation_marker("usage-rpc-client.jsonl")?,
            request,
        )
    }
    fn at(path: PathBuf, request: &ReportUsageBatchRequest) -> Option<Self> {
        let this = Self {
            path,
            id: format!(
                "usage-client-{}-{}",
                std::process::id(),
                SERIAL.fetch_add(1, Ordering::Relaxed)
            ),
            request: request_metadata(request)?,
            finished: false,
        };
        this.emit("operation_started", None, None);
        Some(this)
    }
    pub(super) fn dispatched(&self) {
        self.emit("dispatched", None, None);
    }
    pub(super) fn finish(
        mut self,
        stage: &str,
        response: Option<&ReportUsageBatchResponse>,
        code: Option<&str>,
    ) {
        self.finished = true;
        self.emit(stage, response, code);
    }
    fn emit(&self, stage: &str, response: Option<&ReportUsageBatchResponse>, code: Option<&str>) {
        if let Some(at) = now() {
            let _ = append(
                &self.path,
                &json!({"format_version":1,"source":"gateway.shared_management_channel",
            "pid":std::process::id(),"rpc_id":self.id,"at_ns":at,"stage":stage,"request":self.request,
            "response":response.map(response_metadata),"code":code}),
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
pub(in crate::server::remote) fn append(path: &Path, row: &Value) -> std::io::Result<()> {
    let _lock = WRITER
        .lock()
        .map_err(|_| std::io::Error::other("metadata writer unavailable"))?;
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("metadata parent"))?;
    if !path.is_absolute()
        || parent.canonicalize()? != parent
        || !parent.is_dir()
        || parent.metadata()?.permissions().mode() & 0o077 != 0
    {
        return Err(std::io::Error::other("metadata directory is not private"));
    }
    let mut file = match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let before = std::fs::symlink_metadata(path)?;
            if !before.is_file()
                || before.file_type().is_symlink()
                || before.nlink() != 1
                || before.permissions().mode() & 0o777 != 0o600
            {
                return Err(std::io::Error::other("metadata file is not private"));
            }
            let file = OpenOptions::new().append(true).open(path)?;
            let after = file.metadata()?;
            if (before.dev(), before.ino()) != (after.dev(), after.ino())
                || after.nlink() != 1
                || after.permissions().mode() & 0o777 != 0o600
            {
                return Err(std::io::Error::other("metadata file changed"));
            }
            file
        }
        Err(error) => return Err(error),
    };
    let mut bytes = serde_json::to_vec(row)?;
    bytes.push(b'\n');
    file.write_all(&bytes)
}
#[cfg(test)]
mod tests {
    use super::*;
    use hiroute_control_protocol::v1::UsageRecord;
    struct TestDirectory(PathBuf);
    impl TestDirectory {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "hiroute-usage-metadata-{}-{}",
                std::process::id(),
                SERIAL.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
            Self(path)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    #[test]
    fn safe_usage_metadata_preserves_actual_response_and_never_serializes_payload() {
        let root = TestDirectory::new();
        let path = root.path().canonicalize().unwrap().join("client.jsonl");
        let secret = b"provider-secret-token-HMAC-must-not-be-captured";
        let request = ReportUsageBatchRequest {
            control_epoch: "epoch".into(),
            batch_id: "batch".into(),
            records: vec![UsageRecord {
                producer_epoch: "producer".into(),
                stream: 1,
                sequence: 7,
                event_id: "event".into(),
                request_id: "request".into(),
                envelope_schema: "schema".into(),
                envelope: secret.to_vec(),
                envelope_sha256: Sha256::digest(secret).to_vec(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let observation = Observation::at(path.clone(), &request).unwrap();
        observation.dispatched();
        let response = ReportUsageBatchResponse {
            control_epoch: "different-actual-epoch".into(),
            batch_id: "different-actual-batch".into(),
            committed: vec![],
        };
        observation.finish("response_received", Some(&response), None);
        let text = std::fs::read_to_string(path).unwrap();
        assert!(!text.contains(std::str::from_utf8(secret).unwrap()));
        let rows = text
            .lines()
            .map(|v| serde_json::from_str::<Value>(v).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), 3);
        assert_eq!(
            rows[2]["response"]["control_epoch"],
            "different-actual-epoch"
        );
        assert_eq!(
            rows[2]["request"]["records"][0]["envelope_actual_sha256"],
            hex(&Sha256::digest(secret))
        );
    }
    #[test]
    fn usage_metadata_does_not_follow_links_or_adopt_nonprivate_files() {
        let root = TestDirectory::new();
        let target = root.path().canonicalize().unwrap().join("token");
        std::fs::write(&target, b"untouched").unwrap();
        let link = root.path().canonicalize().unwrap().join("trace");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(append(&link, &json!({})).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"untouched");
        std::fs::remove_file(&link).unwrap();
        std::fs::write(&link, b"existing").unwrap();
        std::fs::set_permissions(&link, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(append(&link, &json!({})).is_err());
        assert_eq!(std::fs::read(link).unwrap(), b"existing");
    }
}
