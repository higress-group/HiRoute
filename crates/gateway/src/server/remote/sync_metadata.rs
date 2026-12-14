//! Opt-in scalar evidence for actual TLS SyncConfig calls and committed installation.
//! Bundle contents, credentials, HMAC keys and deletion/session bodies are excluded.
use hiroute_control_protocol::v1::{
    BundleVersion, SyncConfigRequest, SyncConfigResponse, sync_config_response::Configuration,
};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use super::super::usage_service::metadata::{append, hex, now};
static SERIAL: AtomicU64 = AtomicU64::new(1);
pub(super) struct Observation {
    path: PathBuf,
    id: String,
    request: Value,
    finished: bool,
}
fn version(value: Option<&BundleVersion>) -> Option<Value> {
    let value = value?;
    if value.workspace_id.len() > 256
        || value.control_epoch.len() > 256
        || value.bundle_sha256.len() != 32
    {
        return None;
    }
    Some(
        json!({"workspace_id":value.workspace_id,"control_epoch":value.control_epoch,
        "bundle_revision":value.bundle_revision,"bundle_sha256":hex(&value.bundle_sha256)}),
    )
}
fn request_metadata(request: &SyncConfigRequest) -> Option<Value> {
    let instance = request.instance.as_ref()?;
    if [
        &request.workspace_id,
        &instance.namespace,
        &instance.service_account,
        &instance.pod_name,
        &instance.pod_uid,
        &instance.process_epoch,
    ]
    .iter()
    .any(|s| s.len() > 256)
        || request
            .confirmed_version
            .as_ref()
            .is_some_and(|v| version(Some(v)).is_none())
    {
        return None;
    }
    Some(json!({"workspace_id":request.workspace_id,
        "instance":{"namespace":instance.namespace,"service_account":instance.service_account,
            "pod_name":instance.pod_name,"pod_uid":instance.pod_uid,"process_epoch":instance.process_epoch},
        "confirmed_version":version(request.confirmed_version.as_ref())}))
}
fn response_metadata(response: &SyncConfigResponse) -> Value {
    let (configuration, manifest_version) = match response.configuration.as_ref() {
        Some(Configuration::FullBundle(bundle)) => {
            ("full_bundle", version(bundle.version.as_ref()))
        }
        Some(Configuration::Unchanged(bundle)) => ("unchanged", version(bundle.version.as_ref())),
        None => ("absent", None),
    };
    json!({"configuration":configuration,"target_version":version(response.target_version.as_ref()),
        "configuration_version":manifest_version})
}
impl Observation {
    pub(super) fn start(request: &SyncConfigRequest) -> Option<Self> {
        Self::at(
            crate::server::test_control::observation_marker("sync-rpc-client.jsonl")?,
            request,
        )
    }
    fn at(path: PathBuf, request: &SyncConfigRequest) -> Option<Self> {
        let this = Self {
            path,
            id: format!(
                "sync-client-{}-{}",
                std::process::id(),
                SERIAL.fetch_add(1, Ordering::Relaxed)
            ),
            request: request_metadata(request)?,
            finished: false,
        };
        this.emit("operation_started", None, None, None);
        Some(this)
    }
    pub(super) fn dispatched(&self) {
        self.emit("dispatched", None, None, None);
    }
    pub(super) fn fail(mut self, stage: &str, code: Option<tonic::Code>) {
        self.finished = true;
        self.emit(stage, None, None, code.map(|v| format!("{v:?}")));
    }
    pub(super) fn received(&self, response: &SyncConfigResponse) {
        self.emit(
            "response_received",
            Some(response_metadata(response)),
            None,
            None,
        );
    }
    pub(super) fn applied(mut self, complete: bool, confirmed: Option<&BundleVersion>) {
        self.finished = true;
        self.emit(
            if complete {
                "response_accepted"
            } else {
                "response_rejected"
            },
            None,
            Some(json!({"complete":complete,"confirmed_version":version(confirmed)})),
            None,
        );
    }
    fn emit(
        &self,
        stage: &str,
        response: Option<Value>,
        installation: Option<Value>,
        code: Option<String>,
    ) {
        if let Some(at) = now() {
            let _ = append(
                &self.path,
                &json!({"format_version":1,"source":"gateway.shared_management_channel.sync",
                "pid":std::process::id(),"rpc_id":self.id,"at_ns":at,"stage":stage,
                "request":self.request,"response":response,"installation":installation,"code":code}),
            );
        }
    }
}
impl Drop for Observation {
    fn drop(&mut self) {
        if !self.finished {
            self.emit("dropped_unconfirmed", None, None, None);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use hiroute_control_protocol::v1::{
        BundleManifest, CredentialLease, HmacKey, InstanceIdentity, SnapshotComponent,
    };
    use std::os::unix::fs::DirBuilderExt;
    fn directory() -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "hiroute-sync-metadata-{}-{}",
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        root.canonicalize().unwrap()
    }
    fn request() -> SyncConfigRequest {
        SyncConfigRequest {
            instance: Some(InstanceIdentity {
                namespace: "ns".into(),
                service_account: "sa".into(),
                pod_name: "pod".into(),
                pod_uid: "uid".into(),
                process_epoch: "process".into(),
            }),
            workspace_id: "workspace".into(),
            ..Default::default()
        }
    }
    #[test]
    fn sync_metadata_records_actual_full_response_and_install_without_secret_components() {
        let root = directory();
        let path = root.join("sync.jsonl");
        let secret = b"private-provider-token-HMAC-publication-body";
        let version = BundleVersion {
            workspace_id: "workspace".into(),
            control_epoch: "actual-control".into(),
            bundle_revision: 7,
            bundle_sha256: vec![3; 32],
        };
        let response = SyncConfigResponse {
            target_version: Some(version.clone()),
            configuration: Some(Configuration::FullBundle(BundleManifest {
                version: Some(version.clone()),
                publication: Some(SnapshotComponent {
                    payload: secret.to_vec(),
                    ..Default::default()
                }),
                credentials: vec![CredentialLease {
                    authorization_value: secret.to_vec(),
                    ..Default::default()
                }],
                write_hmac_key: Some(HmacKey {
                    key: secret.to_vec(),
                    ..Default::default()
                }),
                ..Default::default()
            })),
            ..Default::default()
        };
        let observation = Observation::at(path.clone(), &request()).unwrap();
        observation.dispatched();
        observation.received(&response);
        observation.applied(true, Some(&version));
        let text = std::fs::read_to_string(path).unwrap();
        assert!(!text.contains(std::str::from_utf8(secret).unwrap()));
        let rows = text
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[2]["response"]["configuration"], "full_bundle");
        assert_eq!(rows[2]["response"]["target_version"]["bundle_revision"], 7);
        assert_eq!(
            rows[3]["installation"]["confirmed_version"]["control_epoch"],
            "actual-control"
        );
        assert_eq!(rows[3]["installation"]["complete"], true);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn cancelled_sync_is_unconfirmed_and_rejection_does_not_become_installation() {
        let root = directory();
        let path = root.join("sync.jsonl");
        drop(Observation::at(path.clone(), &request()).unwrap());
        Observation::at(path.clone(), &request())
            .unwrap()
            .applied(false, None);
        let text = std::fs::read_to_string(path).unwrap();
        let rows = text
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(rows[1]["stage"], "dropped_unconfirmed");
        assert_eq!(rows[3]["stage"], "response_rejected");
        assert_eq!(rows[3]["installation"]["complete"], false);
        assert!(rows[3]["installation"]["confirmed_version"].is_null());
        std::fs::remove_dir_all(root).unwrap();
    }
}
