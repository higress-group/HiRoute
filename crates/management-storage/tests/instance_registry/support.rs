use hiroute_control_protocol::v1::{BundleVersion, InstanceIdentity};
use hiroute_domain::{PortResult, WorkspaceId};
use hiroute_management_storage::{PgConfig, PgPool, repository::PgControlRepository};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub const WORKSPACE: &str = "t19/instances";
pub const EPOCH: &str = "t19-control";
pub const WINDOW_MS: u64 = 60_000;

pub struct Fixture {
    pub root: PathBuf,
    pub manifest: Value,
}

impl Fixture {
    pub fn load() -> Self {
        let path = PathBuf::from(std::env::var_os("HIROUTE_PG_FIXTURE_MANIFEST").unwrap());
        let manifest: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let root = PathBuf::from(manifest["root"].as_str().unwrap());
        assert_eq!(path.canonicalize().unwrap(), root.join("manifest.json"));
        assert_eq!(manifest["backend"], "native");
        assert_eq!(manifest["provisioned"], true);
        assert_eq!(manifest["schema"], "hiroute");
        assert_eq!(
            std::fs::read_to_string(root.join(".hiroute-management-pg-fixture"))
                .unwrap()
                .trim(),
            "hiroute-management-pg-fixture-1"
        );
        Self { root, manifest }
    }

    pub fn config(&self, role: &str) -> PgConfig {
        serde_json::from_slice(
            &std::fs::read(self.manifest["configs"][role].as_str().unwrap()).unwrap(),
        )
        .unwrap()
    }

    pub fn repository(&self, workspace: &str) -> PgControlRepository {
        PgControlRepository::open(
            self.config("runtime"),
            WorkspaceId::parse(workspace).unwrap(),
        )
        .unwrap()
    }

    pub async fn bootstrap(&self) {
        let pool = PgPool::open(self.config("migrate")).await.unwrap();
        pool.bootstrap_control_repository("hiroute_runtime")
            .await
            .unwrap();
        let upstream = std::fs::read_to_string(
            std::env::var_os("HIROUTE_T19_T07_SCHEMA").expect("exact extracted T07 schema"),
        )
        .unwrap();
        let client = pool.get().await.unwrap();
        // The host script extracts this file from the pinned T07 commit. These
        // are the dependency's real tables, including its sole ACK authority.
        client
            .batch_execute(&upstream.replace("{schema}", "\"hiroute\""))
            .await
            .unwrap();
        client.batch_execute(&format!(
            "INSERT INTO hiroute.workspace_revision_heads(workspace_id) VALUES('{WORKSPACE}');
             INSERT INTO hiroute.gateway_control_epochs(workspace_id,control_epoch,recovery_ready)
             VALUES('{WORKSPACE}','{EPOCH}',true);
             INSERT INTO hiroute.gateway_sync_workspaces(workspace_id,control_epoch,protection_key_id,active_bundle_revision)
             VALUES('{WORKSPACE}','{EPOCH}','test-component-key',1);"
        )).await.unwrap();
    }

    pub fn restart(&self) {
        for operation in ["stop", "start"] {
            let result = std::process::Command::new("python3")
                .arg(
                    Path::new(env!("CARGO_MANIFEST_DIR"))
                        .join("../../scripts/management-pg-fixture.py"),
                )
                .arg("--root")
                .arg(&self.root)
                .arg(operation)
                .output()
                .unwrap();
            assert!(result.status.success(), "owned PG restart failed");
        }
    }

    pub fn save(&self, name: &str, value: &Value) {
        if let Some(directory) = std::env::var_os("HIROUTE_T19_EVIDENCE") {
            let directory = PathBuf::from(directory);
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(
                directory.join(name),
                serde_json::to_vec_pretty(value).unwrap(),
            )
            .unwrap();
        }
    }
}

pub fn identity(pod: &str, uid: &str, process: &str) -> InstanceIdentity {
    InstanceIdentity {
        namespace: "gateway".into(),
        service_account: "hiroute-gateway".into(),
        pod_name: pod.into(),
        pod_uid: uid.into(),
        process_epoch: process.into(),
    }
}

pub fn version(revision: u64) -> BundleVersion {
    BundleVersion {
        workspace_id: WORKSPACE.into(),
        control_epoch: EPOCH.into(),
        bundle_revision: revision,
        bundle_sha256: vec![revision as u8; 32],
    }
}

/// Committed output of the upstream T07 state machine is an explicit component
/// input here. This fixture does not validate or implement installation ACKs.
pub async fn commit_session(
    pool: &PgPool,
    repo: &PgControlRepository,
    identity: &InstanceIdentity,
    confirmed: Option<u64>,
    delivered: u64,
    cleared: u64,
) -> PortResult<u64> {
    let mut client = pool.get().await.unwrap();
    let tx = client.transaction().await.unwrap();
    let confirmation = confirmed.map(|revision| {
        let mut confirmation = version(revision);
        confirmation.workspace_id = repo.workspace().to_string();
        confirmation
    });
    let contact = repo
        .fence_sync_instance(&tx, identity, confirmation.as_ref())
        .await?;
    write_session(
        &tx,
        repo.workspace().as_str(),
        identity,
        confirmed,
        delivered,
        cleared,
        contact,
    )
    .await;
    tx.commit().await.unwrap();
    Ok(contact)
}

pub async fn write_session(
    tx: &deadpool_postgres::Transaction<'_>,
    workspace: &str,
    identity: &InstanceIdentity,
    confirmed: Option<u64>,
    delivered: u64,
    cleared: u64,
    contact: u64,
) {
    tx.execute(
        "INSERT INTO hiroute.gateway_sync_sessions
         (workspace_id,namespace,service_account,pod_name,pod_uid,process_epoch,control_epoch,
          confirmed_revision,delivered_through,cleared_through,last_contact_at_ms,offered_revision,offered_sha256)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8::text::numeric,$9::text::numeric,$10::text::numeric,$11,$8::text::numeric,$12)
         ON CONFLICT(workspace_id,namespace,service_account,pod_name,pod_uid,process_epoch)
         DO UPDATE SET confirmed_revision=EXCLUDED.confirmed_revision,
         delivered_through=EXCLUDED.delivered_through,cleared_through=EXCLUDED.cleared_through,
         last_contact_at_ms=EXCLUDED.last_contact_at_ms,
         offered_revision=EXCLUDED.offered_revision,offered_sha256=EXCLUDED.offered_sha256",
        &[
            &workspace,
            &identity.namespace,
            &identity.service_account,
            &identity.pod_name,
            &identity.pod_uid,
            &identity.process_epoch,
            &EPOCH,
            &confirmed.map(|value| value.to_string()),
            &delivered.to_string(),
            &cleared.to_string(),
            &(contact as i64),
            &confirmed.map(|revision| version(revision).bundle_sha256),
        ],
    )
    .await
    .unwrap();
}

pub fn snapshot(repo: &PgControlRepository) -> Value {
    serde_json::to_value(repo.list_sync_instances(WINDOW_MS).unwrap()).unwrap()
}

pub fn pod<'a>(snapshot: &'a Value, name: &str) -> &'a Value {
    snapshot
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["pod_name"] == name)
        .unwrap()
}

pub fn trace(trace: &mut Vec<Value>, stage: &str, repo: &PgControlRepository) -> Value {
    let rows = snapshot(repo);
    trace.push(json!({"stage":stage,"instances":rows}));
    if let Some(directory) = std::env::var_os("HIROUTE_T19_EVIDENCE") {
        std::fs::write(
            PathBuf::from(directory).join("partial-state-trace.json"),
            serde_json::to_vec_pretty(trace).unwrap(),
        )
        .unwrap();
    }
    rows
}
