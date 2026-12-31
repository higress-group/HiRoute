//! Real loopback TLS and node enrollment backed by an explicitly owned PG fixture.
#![allow(dead_code)]
use hiroute_control_protocol::v1::{
    EnrollNodeRequest, InstanceIdentity, NodeCertificate, ReportUsageBatchRequest,
    ReportUsageBatchResponse, SyncConfigRequest, SyncConfigResponse,
    gateway_control_client::GatewayControlClient, node_enrollment_client::NodeEnrollmentClient,
};
use hiroute_domain::WorkspaceId;
use hiroute_management_rpc::{AuthBoundary, ManagementHandlers, NodeIdentity, ProjectedTls};
use hiroute_management_storage::{
    PgConfig, PgPool, repository::PgControlRepository, workspace_directory::PgWorkspaceDirectory,
};
use rcgen::{
    BasicConstraints, Certificate, CertificateParams, ExtendedKeyUsagePurpose, IsCa, KeyPair,
    KeyUsagePurpose, SanType,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{net::TcpListener, sync::oneshot, task::JoinHandle};
use tonic::{
    Request, Status,
    transport::{Certificate as TonicCertificate, Channel, ClientTlsConfig, Endpoint, Identity},
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct EffectCounts {
    pub configuration_reads: usize,
    pub instance_updates: usize,
    pub accounting_writes: usize,
}
#[derive(Clone, Default)]
pub struct Effects(Arc<Mutex<EffectCounts>>);
impl Effects {
    pub fn snapshot(&self) -> EffectCounts {
        *self.0.lock().unwrap()
    }
}
#[tonic::async_trait]
impl ManagementHandlers for Effects {
    async fn sync_config(
        &self,
        caller: NodeIdentity,
        req: SyncConfigRequest,
    ) -> Result<SyncConfigResponse, Status> {
        assert_eq!(caller.node_id, req.instance.unwrap().node_id);
        if caller.workspace_id != req.workspace_id {
            return Err(Status::permission_denied("workspace mismatch"));
        }
        let mut v = self.0.lock().unwrap();
        v.configuration_reads += 1;
        v.instance_updates += 1;
        Ok(SyncConfigResponse {
            target_version: Some(hiroute_control_protocol::v1::BundleVersion {
                workspace_id: req.workspace_id,
                bundle_revision: 41,
                ..Default::default()
            }),
            ..Default::default()
        })
    }
    async fn report_usage_batch(
        &self,
        caller: NodeIdentity,
        req: ReportUsageBatchRequest,
    ) -> Result<ReportUsageBatchResponse, Status> {
        assert_eq!(caller.node_id, req.instance.unwrap().node_id);
        let mut v = self.0.lock().unwrap();
        v.instance_updates += 1;
        v.accounting_writes += 1;
        Ok(ReportUsageBatchResponse {
            batch_id: req.batch_id,
            ..Default::default()
        })
    }
}

pub fn fixture_manifest() -> Value {
    let path = std::env::var_os("HIROUTE_PG_FIXTURE_MANIFEST")
        .expect("explicit owned PostgreSQL fixture required");
    let manifest: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(manifest["backend"], "native");
    let root = PathBuf::from(manifest["root"].as_str().unwrap());
    assert_eq!(
        std::fs::read_to_string(root.join(".hiroute-management-pg-fixture"))
            .unwrap()
            .trim(),
        "hiroute-management-pg-fixture-1"
    );
    manifest
}
pub fn pg_config(manifest: &Value, role: &str) -> PgConfig {
    serde_json::from_slice(&std::fs::read(manifest["configs"][role].as_str().unwrap()).unwrap())
        .unwrap()
}
pub fn directory(workspace: &str) -> PgWorkspaceDirectory {
    let manifest = fixture_manifest();
    PgWorkspaceDirectory::new(
        PgControlRepository::open(
            pg_config(&manifest, "runtime"),
            WorkspaceId::parse(workspace.to_owned()).unwrap(),
        )
        .unwrap(),
    )
}
pub async fn fixture_pool() -> PgPool {
    let manifest = fixture_manifest();
    let migration = PgPool::open(pg_config(&manifest, "migrate")).await.unwrap();
    migration
        .bootstrap_gateway_sync("hiroute_runtime")
        .await
        .unwrap();
    PgPool::open(pg_config(&manifest, "runtime")).await.unwrap()
}

pub fn authority() -> (Certificate, KeyPair) {
    let key = KeyPair::generate().unwrap();
    let mut p = CertificateParams::default();
    p.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    p.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::DigitalSignature,
        KeyUsagePurpose::CrlSign,
    ];
    (p.self_signed(&key).unwrap(), key)
}
pub fn node_id(key: &KeyPair) -> String {
    Sha256::digest(key.public_key_der())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
pub fn csr(key: &KeyPair) -> Vec<u8> {
    CertificateParams::default()
        .serialize_request(key)
        .unwrap()
        .der()
        .to_vec()
}
pub fn signed_node(
    key: &KeyPair,
    ca: &Certificate,
    ca_key: &KeyPair,
    claimed_id: &str,
    lifetime: i64,
) -> String {
    let mut p = CertificateParams::default();
    p.subject_alt_names = vec![SanType::URI(
        format!("urn:hiroute:node:{claimed_id}").try_into().unwrap(),
    )];
    p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
    p.not_before = time::OffsetDateTime::now_utc() - time::Duration::seconds(60);
    p.not_after = time::OffsetDateTime::now_utc() + time::Duration::seconds(lifetime);
    p.signed_by(key, ca, ca_key).unwrap().pem()
}

pub struct Harness {
    pub client: GatewayControlClient<Channel>,
    pub effects: Effects,
    pub auth: AuthBoundary,
    pub address: std::net::SocketAddr,
    pub node_id: String,
    pub workspace: String,
    pub node_key: KeyPair,
    pub node_certificate: String,
    pub ca_pem: String,
    pub node_ca: Certificate,
    pub node_ca_key: KeyPair,
    pub directory: PgWorkspaceDirectory,
    shutdown: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
    _files: tempfile::TempDir,
}
impl Harness {
    pub async fn start(pool: PgPool, workspace: &str) -> Self {
        let effects = Effects::default();
        Self::start_inner(pool, workspace, effects.clone(), effects).await
    }
    pub async fn start_with_handlers<H: ManagementHandlers>(
        pool: PgPool,
        workspace: &str,
        handlers: H,
    ) -> Self {
        Self::start_inner(pool, workspace, handlers, Effects::default()).await
    }
    async fn start_inner<H: ManagementHandlers>(
        pool: PgPool,
        workspace: &str,
        handlers: H,
        effects: Effects,
    ) -> Self {
        let directory = directory(workspace);
        directory
            .ensure_default_workspace(
                &WorkspaceId::parse(workspace.to_owned()).unwrap(),
                workspace,
                1,
            )
            .unwrap();
        let server = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let ca_pem = server.cert.pem();
        let files = tempfile::tempdir().unwrap();
        let generation = files.path().join("generation1");
        std::fs::create_dir(&generation).unwrap();
        std::fs::write(generation.join("tls.crt"), &ca_pem).unwrap();
        std::fs::write(generation.join("tls.key"), server.key_pair.serialize_pem()).unwrap();
        std::os::unix::fs::symlink("generation1", files.path().join("..data")).unwrap();
        let tls = ProjectedTls::load(files.path(), Arc::new(|_| {})).unwrap();
        let (node_ca, node_ca_key) = authority();
        let auth = AuthBoundary::new(
            pool,
            node_ca.pem().as_bytes(),
            node_ca_key.serialize_pem().as_bytes(),
        )
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (shutdown, stopped) = oneshot::channel();
        let server_auth = auth.clone();
        let task = tokio::spawn(async move {
            hiroute_management_rpc::serve_with_internal(
                listener,
                tls,
                Duration::from_millis(20),
                server_auth,
                handlers,
                Default::default(),
                async {
                    let _ = stopped.await;
                },
            )
            .await
            .unwrap()
        });
        let node_key = KeyPair::generate().unwrap();
        let (_, secret) = directory
            .create_join_token(&WorkspaceId::parse(workspace.to_owned()).unwrap(), 60, 8)
            .unwrap();
        let channel = Self::channel_at(address, &ca_pem, None).await.unwrap();
        let reply = NodeEnrollmentClient::new(channel)
            .enroll(EnrollNodeRequest {
                join_token: secret,
                csr_der: csr(&node_key),
                expected_workspace: workspace.into(),
            })
            .await
            .unwrap()
            .into_inner();
        let identity = Identity::from_pem(&reply.certificate_pem, node_key.serialize_pem());
        let channel = Self::channel_at(address, &ca_pem, Some(identity))
            .await
            .unwrap();
        Self {
            client: GatewayControlClient::new(channel),
            effects,
            auth,
            address,
            node_id: reply.node_id,
            workspace: workspace.into(),
            node_key,
            node_certificate: reply.certificate_pem,
            ca_pem,
            node_ca,
            node_ca_key,
            directory,
            shutdown: Some(shutdown),
            task,
            _files: files,
        }
    }
    pub fn instance(&self) -> InstanceIdentity {
        InstanceIdentity {
            node_id: self.node_id.clone(),
            process_epoch: "acceptance-process".into(),
        }
    }
    pub fn identity(&self) -> Identity {
        Identity::from_pem(&self.node_certificate, self.node_key.serialize_pem())
    }
    pub async fn channel(
        &self,
        identity: Option<Identity>,
    ) -> Result<Channel, tonic::transport::Error> {
        Self::channel_at(self.address, &self.ca_pem, identity).await
    }
    pub async fn connect_via(
        &self,
        address: std::net::SocketAddr,
    ) -> GatewayControlClient<Channel> {
        GatewayControlClient::new(
            Self::channel_at(address, &self.ca_pem, Some(self.identity()))
                .await
                .unwrap(),
        )
    }
    pub async fn channel_at(
        address: std::net::SocketAddr,
        ca: &str,
        identity: Option<Identity>,
    ) -> Result<Channel, tonic::transport::Error> {
        let mut tls = ClientTlsConfig::new()
            .ca_certificate(TonicCertificate::from_pem(ca))
            .domain_name("localhost");
        if let Some(identity) = identity {
            tls = tls.identity(identity)
        }
        Endpoint::from_shared(format!("https://localhost:{}", address.port()))
            .unwrap()
            .tls_config(tls)
            .unwrap()
            .connect_timeout(Duration::from_secs(3))
            .connect()
            .await
    }
    pub async fn enroll(
        &self,
        token: &str,
        key: &KeyPair,
        expected: &str,
    ) -> Result<NodeCertificate, Status> {
        NodeEnrollmentClient::new(self.channel(None).await.unwrap())
            .enroll(EnrollNodeRequest {
                join_token: token.into(),
                csr_der: csr(key),
                expected_workspace: expected.into(),
            })
            .await
            .map(|r| r.into_inner())
    }
    pub async fn finish(mut self) {
        let _ = self.shutdown.take().unwrap().send(());
        tokio::time::timeout(Duration::from_secs(3), &mut self.task)
            .await
            .unwrap()
            .unwrap();
    }
}
impl Drop for Harness {
    fn drop(&mut self) {
        self.task.abort();
    }
}
pub fn rpc_request<T>(value: T) -> Request<T> {
    Request::new(value)
}
pub fn instance() -> InstanceIdentity {
    InstanceIdentity {
        node_id: "0".repeat(64),
        process_epoch: "acceptance-process".into(),
    }
}
pub async fn call(
    client: &mut GatewayControlClient<Channel>,
    report: bool,
    identity: Option<InstanceIdentity>,
    workspace: &str,
) -> Result<(), Status> {
    if report {
        client
            .report_usage_batch(ReportUsageBatchRequest {
                instance: identity,
                batch_id: "auth-batch".into(),
                ..Default::default()
            })
            .await
            .map(|_| ())
    } else {
        client
            .sync_config(SyncConfigRequest {
                instance: identity,
                workspace_id: workspace.into(),
                ..Default::default()
            })
            .await
            .map(|_| ())
    }
}
