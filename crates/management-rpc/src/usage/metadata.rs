//! Opt-in read-only metadata after T09 review and T12 WAL admission.
//! PG-return and network ACK receipt remain different facts; no payload or key is logged.
use crate::WorkloadIdentity;
use hiroute_control_protocol::v1::{ReportUsageBatchRequest, ReportUsageBatchResponse};
use serde_json::{Value, json};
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
    caller: Value,
    finished: bool,
}
fn now() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos()
        .try_into()
        .ok()
}
fn hex(bytes: &[u8]) -> String {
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
            "envelope_sha256":hex(&r.envelope_sha256),"envelope_bytes":r.envelope.len(),
            "bundle_version":r.bundle_version.as_ref().map(|v|json!({"workspace_id":v.workspace_id,"control_epoch":v.control_epoch,
                "bundle_revision":v.bundle_revision,"bundle_sha256":hex(&v.bundle_sha256)}))})).collect::<Vec<_>>()}),
    )
}
fn response_metadata(response: &ReportUsageBatchResponse) -> Value {
    json!({"control_epoch":response.control_epoch,"batch_id":response.batch_id,"committed":response.committed.iter()
        .map(|m|json!({"producer_epoch":m.producer_epoch,"stream":m.stream,"through_sequence":m.through_sequence})).collect::<Vec<_>>()})
}
impl Observation {
    pub(super) fn admitted(
        caller: &WorkloadIdentity,
        request: &ReportUsageBatchRequest,
    ) -> Option<Self> {
        if std::env::var("HIROUTE_E2E_OBSERVATION_CAPTURE").as_deref() != Ok("1") {
            return None;
        }
        let path = PathBuf::from(std::env::var_os("HIROUTE_OBSERVATION_DIRECTORY")?)
            .join("usage-rpc-server.jsonl");
        Self::at(path, caller, request)
    }
    fn at(
        path: PathBuf,
        caller: &WorkloadIdentity,
        request: &ReportUsageBatchRequest,
    ) -> Option<Self> {
        let this = Self {
            path,
            id: format!(
                "usage-server-{}-{}",
                std::process::id(),
                SERIAL.fetch_add(1, Ordering::Relaxed)
            ),
            request: request_metadata(request)?,
            caller: json!({"namespace":caller.namespace,"service_account":caller.service_account,"pod_name":caller.pod_name,"pod_uid":caller.pod_uid}),
            finished: false,
        };
        this.emit("wal_authority_admitted", None, None);
        Some(this)
    }
    pub(super) fn finish(mut self, result: &Result<ReportUsageBatchResponse, tonic::Status>) {
        self.finished = true;
        match result {
            Ok(response) => self.emit("commit_returned", Some(response), None),
            Err(status) => self.emit("commit_error", None, Some(&format!("{:?}", status.code()))),
        }
    }
    fn emit(&self, stage: &str, response: Option<&ReportUsageBatchResponse>, code: Option<&str>) {
        if let Some(at) = now() {
            let _ = append(
                &self.path,
                &json!({"format_version":1,"source":"management.usage_receiver",
            "pid":std::process::id(),"rpc_id":self.id,"at_ns":at,"stage":stage,"caller":self.caller,"request":self.request,
            "response":response.map(response_metadata),"code":code}),
            );
        }
    }
}
impl Drop for Observation {
    fn drop(&mut self) {
        if !self.finished {
            self.emit("handler_dropped_unconfirmed", None, None);
        }
    }
}
fn append(path: &Path, row: &Value) -> std::io::Result<()> {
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
    #[test]
    fn receiver_metadata_keeps_pg_return_separate_and_does_not_emit_envelopes() {
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = root.path().canonicalize().unwrap().join("server.jsonl");
        let secret = b"private-envelope-token-provider-key-HMAC";
        let request = ReportUsageBatchRequest {
            control_epoch: "epoch".into(),
            batch_id: "batch".into(),
            records: vec![UsageRecord {
                producer_epoch: "producer".into(),
                stream: 1,
                sequence: 1,
                event_id: "event".into(),
                request_id: "request".into(),
                envelope_schema: "schema".into(),
                envelope: secret.to_vec(),
                envelope_sha256: vec![7; 32],
                ..Default::default()
            }],
            ..Default::default()
        };
        let caller = WorkloadIdentity {
            namespace: "ns".into(),
            service_account: "sa".into(),
            pod_name: "pod".into(),
            pod_uid: "uid".into(),
        };
        Observation::at(path.clone(), &caller, &request)
            .unwrap()
            .finish(&Err(tonic::Status::unavailable(
                "must-not-log-driver-secret",
            )));
        let text = std::fs::read_to_string(path).unwrap();
        assert!(!text.contains(std::str::from_utf8(secret).unwrap()));
        assert!(!text.contains("must-not-log-driver-secret"));
        let rows = text
            .lines()
            .map(|s| serde_json::from_str::<Value>(s).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1]["stage"], "commit_error");
        assert_eq!(rows[1]["code"], "Unavailable");
        assert!(rows[1]["response"].is_null());
    }
    #[test]
    fn receiver_metadata_does_not_write_linked_or_public_files() {
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let dir = root.path().canonicalize().unwrap();
        let target = dir.join("token");
        std::fs::write(&target, b"untouched").unwrap();
        let path = dir.join("server.jsonl");
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(append(&path, &json!({})).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"untouched");
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, b"public").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(append(&path, &json!({})).is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"public");
    }
}
