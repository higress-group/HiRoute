//! Real TLS and HTTP/2 over memory streams for sandbox-safe transport checks.
use super::*;

use std::future::{Ready, ready};
use std::io;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::{SystemTime, UNIX_EPOCH};

use hiroute_control_protocol::loss::v1::{
    ReportLossEvidenceRequest, ReportLossEvidenceResponse,
    gateway_loss_report_server::{GatewayLossReport, GatewayLossReportServer},
};
use hiroute_control_protocol::v1::gateway_control_server::{GatewayControl, GatewayControlServer};
use hiroute_control_protocol::v1::{
    BundleVersion, DurableWatermark, InstanceIdentity, ReportUsageBatchRequest,
    ReportUsageBatchResponse, SyncConfigRequest, SyncConfigResponse, UsageRecord, UsageStream,
    sync_config_response,
};
use hyper_util::rt::TokioIo;
use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
use sha2::{Digest, Sha256};
use tokio::io::DuplexStream;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::codegen::Service;
use tonic::transport::{Identity, Server, ServerTlsConfig};
use tonic::{Response, Status};

use crate::server::core_runtime::observation::wal::reporter::UsageReportPort;
use crate::server::remote::bundle::{BundleInstaller, SystemBundleClock, fixture};

struct CertificateAuthority {
    certificate: rcgen::Certificate,
    key: KeyPair,
}

impl CertificateAuthority {
    fn new() -> Self {
        // Tonic's test server uses rustls's process default. The client endpoint
        // selects its provider explicitly when no process default is installed.
        let _ = rustls::crypto::ring::default_provider().install_default();
        let mut parameters = CertificateParams::new(Vec::<String>::new()).unwrap();
        parameters.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let key = KeyPair::generate().unwrap();
        let certificate = parameters.self_signed(&key).unwrap();
        Self { certificate, key }
    }

    fn leaf(&self, dns: &str) -> (String, String) {
        let parameters = CertificateParams::new(vec![dns.to_owned()]).unwrap();
        let key = KeyPair::generate().unwrap();
        let certificate = parameters
            .signed_by(&key, &self.certificate, &self.key)
            .unwrap();
        (certificate.pem(), key.serialize_pem())
    }

    fn pem(&self) -> Vec<u8> {
        self.certificate.pem().into_bytes()
    }
}

#[derive(Clone)]
struct Peer {
    response: SyncConfigResponse,
    expected_token: Arc<StdMutex<Option<String>>>,
    token_receipts: Arc<StdMutex<Vec<(String, bool)>>>,
    rpcs: Arc<AtomicUsize>,
    reports: Arc<StdMutex<Vec<ReportUsageBatchRequest>>>,
    sync_requests: Arc<StdMutex<Vec<SyncConfigRequest>>>,
    loss_reports: Arc<StdMutex<Vec<ReportLossEvidenceRequest>>>,
    loss_response: Arc<StdMutex<Option<ReportLossEvidenceResponse>>>,
}

#[tonic::async_trait]
impl GatewayLossReport for Peer {
    async fn report_loss_evidence(
        &self,
        request: Request<ReportLossEvidenceRequest>,
    ) -> Result<Response<ReportLossEvidenceResponse>, Status> {
        self.authenticate(&request)?;
        let request = request.into_inner();
        let response = self
            .loss_response
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| ReportLossEvidenceResponse {
                control_epoch: request.control_epoch.clone(),
                batch_id: request.batch_id.clone(),
            });
        self.loss_reports.lock().unwrap().push(request);
        Ok(Response::new(response))
    }
}

impl Peer {
    fn authenticate<T>(&self, request: &Request<T>) -> Result<(), Status> {
        self.rpcs.fetch_add(1, Ordering::SeqCst);
        if let Some(expected) = self.expected_token.lock().unwrap().as_ref() {
            let authorization = request
                .metadata()
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default();
            let accepted = authorization == expected;
            self.token_receipts.lock().unwrap().push((
                format!("{:x}", Sha256::digest(authorization.as_bytes())),
                accepted,
            ));
            if !accepted {
                return Err(Status::unauthenticated("current projected token required"));
            }
        }
        Ok(())
    }
}

#[tonic::async_trait]
impl GatewayControl for Peer {
    async fn sync_config(
        &self,
        request: Request<SyncConfigRequest>,
    ) -> Result<Response<SyncConfigResponse>, Status> {
        self.authenticate(&request)?;
        self.sync_requests
            .lock()
            .unwrap()
            .push(request.into_inner());
        Ok(Response::new(self.response.clone()))
    }

    async fn report_usage_batch(
        &self,
        request: Request<ReportUsageBatchRequest>,
    ) -> Result<Response<ReportUsageBatchResponse>, Status> {
        self.authenticate(&request)?;
        let request = request.into_inner();
        let mut prefixes = std::collections::BTreeMap::new();
        for record in &request.records {
            let prefix = prefixes
                .entry((record.producer_epoch.clone(), record.stream))
                .or_insert(0);
            *prefix = (*prefix).max(record.sequence);
        }
        let response = ReportUsageBatchResponse {
            control_epoch: request.control_epoch.clone(),
            batch_id: request.batch_id.clone(),
            committed: prefixes
                .into_iter()
                .map(
                    |((producer_epoch, stream), through_sequence)| DurableWatermark {
                        producer_epoch,
                        stream,
                        through_sequence,
                    },
                )
                .collect(),
        };
        self.reports.lock().unwrap().push(request);
        Ok(Response::new(response))
    }
}

struct MemoryConnector {
    stream: Option<DuplexStream>,
    connections: Arc<AtomicUsize>,
}

impl Service<http::Uri> for MemoryConnector {
    type Response = TokioIo<DuplexStream>;
    type Error = io::Error;
    type Future = Ready<Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, _: http::Uri) -> Self::Future {
        self.connections.fetch_add(1, Ordering::SeqCst);
        ready(
            self.stream
                .take()
                .map(TokioIo::new)
                .ok_or_else(|| io::Error::other("memory connection already used")),
        )
    }
}

struct TestConnection {
    client: GatewayControlClient<Channel>,
    channel: Channel,
    connections: Arc<AtomicUsize>,
    rpcs: Arc<AtomicUsize>,
    expected_token: Arc<StdMutex<Option<String>>>,
    token_receipts: Arc<StdMutex<Vec<(String, bool)>>>,
    reports: Arc<StdMutex<Vec<ReportUsageBatchRequest>>>,
    sync_requests: Arc<StdMutex<Vec<SyncConfigRequest>>>,
    loss_reports: Arc<StdMutex<Vec<ReportLossEvidenceRequest>>>,
    loss_response: Arc<StdMutex<Option<ReportLossEvidenceResponse>>>,
    server: tokio::task::JoinHandle<Result<(), tonic::transport::Error>>,
    _incoming: mpsc::Sender<Result<DuplexStream, io::Error>>,
}

impl Drop for TestConnection {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn connect(
    trust: &[u8],
    leaf: &(String, String),
    response: SyncConfigResponse,
) -> Result<TestConnection, tonic::transport::Error> {
    let management = ManagementChannel::new(
        "https://management.ns.svc".parse().unwrap(),
        "unused-ca".into(),
        "unused-token".into(),
        Duration::from_secs(5),
    )
    .unwrap();
    // Use the exact endpoint construction used by prepare, including its roots,
    // Service DNS, ALPN and handshake timeout. Only the socket is substituted.
    let endpoint = management.endpoint(trust).unwrap();
    let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
    let (incoming, streams) = mpsc::channel(1);
    incoming.send(Ok(server_stream)).await.unwrap();
    let expected_token = Arc::new(StdMutex::new(None));
    let token_receipts = Arc::new(StdMutex::new(Vec::new()));
    let rpcs = Arc::new(AtomicUsize::new(0));
    let reports = Arc::new(StdMutex::new(Vec::new()));
    let sync_requests = Arc::new(StdMutex::new(Vec::new()));
    let loss_reports = Arc::new(StdMutex::new(Vec::new()));
    let loss_response = Arc::new(StdMutex::new(None));
    let peer = Peer {
        response,
        expected_token: expected_token.clone(),
        token_receipts: token_receipts.clone(),
        rpcs: rpcs.clone(),
        reports: reports.clone(),
        sync_requests: sync_requests.clone(),
        loss_reports: loss_reports.clone(),
        loss_response: loss_response.clone(),
    };
    let server = tokio::spawn(
        Server::builder()
            .tls_config(ServerTlsConfig::new().identity(Identity::from_pem(&leaf.0, &leaf.1)))
            .unwrap()
            .add_service(GatewayControlServer::new(peer.clone()))
            .add_service(GatewayLossReportServer::new(peer))
            .serve_with_incoming(ReceiverStream::new(streams)),
    );
    let connections = Arc::new(AtomicUsize::new(0));
    let channel = endpoint
        .connect_with_connector(MemoryConnector {
            stream: Some(client_stream),
            connections: connections.clone(),
        })
        .await;
    match channel {
        Ok(channel) => Ok(TestConnection {
            client: control_client(channel.clone()),
            channel,
            connections,
            rpcs,
            expected_token,
            token_receipts,
            reports,
            sync_requests,
            loss_reports,
            loss_response,
            server,
            _incoming: incoming,
        }),
        Err(error) => {
            server.abort();
            assert_eq!(connections.load(Ordering::SeqCst), 1);
            Err(error)
        }
    }
}

fn receipt(label: &str, trust: &[u8], leaf: &(String, String), accepted: bool, rpcs: usize) {
    println!(
        "{}",
        serde_json::json!({
            "event": "memory_tls_http2",
            "label": label,
            "trust_bundle_sha256": format!("{:x}", Sha256::digest(trust)),
            "certificate_sha256": format!("{:x}", Sha256::digest(leaf.0.as_bytes())),
            "tls_accepted": accepted,
            "connections": 1,
            "rpcs": rpcs,
        })
    );
}

async fn accepted(label: &str, trust: &[u8], leaf: &(String, String)) {
    let mut connection = connect(trust, leaf, SyncConfigResponse::default())
        .await
        .unwrap();
    for _ in 0..2 {
        connection
            .client
            .sync_config(SyncConfigRequest::default())
            .await
            .unwrap();
    }
    assert_eq!(connection.connections.load(Ordering::SeqCst), 1);
    assert_eq!(connection.rpcs.load(Ordering::SeqCst), 2);
    receipt(label, trust, leaf, true, 2);
}

async fn rejected(label: &str, trust: &[u8], leaf: &(String, String)) {
    assert!(
        connect(trust, leaf, SyncConfigResponse::default())
            .await
            .is_err()
    );
    receipt(label, trust, leaf, false, 0);
}

#[tokio::test]
async fn fresh_tls_handshakes_cover_dual_trust_leaf_rotation_and_root_retirement() {
    let root_a = CertificateAuthority::new();
    let root_b = CertificateAuthority::new();
    let leaf_a = root_a.leaf("management.ns.svc");
    let leaf_b = root_b.leaf("management.ns.svc");
    let mut dual_trust = root_a.pem();
    dual_trust.extend(root_b.pem());

    accepted("A-trust-A-leaf", &root_a.pem(), &leaf_a).await;
    accepted("dual-trust-A-leaf", &dual_trust, &leaf_a).await;
    accepted("dual-trust-B-leaf", &dual_trust, &leaf_b).await;
    accepted("B-trust-B-leaf", &root_b.pem(), &leaf_b).await;
    rejected("old-root-only-rejects-B-leaf", &root_a.pem(), &leaf_b).await;
    rejected("retired-root-A-rejected", &root_b.pem(), &leaf_a).await;
    rejected(
        "service-DNS-mismatch-rejected",
        &root_b.pem(),
        &root_b.leaf("different.ns.svc"),
    )
    .await;
}

struct CredentialDirectory(PathBuf);

impl CredentialDirectory {
    fn new() -> Self {
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).unwrap();
        let path = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "hiroute-memory-tls-{}-{:x}",
            std::process::id(),
            Sha256::digest(nonce),
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn replace(&self, filename: &str, bytes: &[u8]) {
        let pending = self.0.join(format!("{filename}.next"));
        std::fs::write(&pending, bytes).unwrap();
        std::fs::rename(pending, self.0.join(filename)).unwrap();
    }
}

impl Drop for CredentialDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn cached_channel_reopens_atomic_credentials_and_accepts_rotated_token() {
    let root = CertificateAuthority::new();
    let leaf = root.leaf("management.ns.svc");
    let connection = connect(&root.pem(), &leaf, SyncConfigResponse::default())
        .await
        .unwrap();
    let directory = CredentialDirectory::new();
    directory.replace("ca.pem", &root.pem());
    directory.replace("token", b"projected-v1\n");
    let management = ManagementChannel::new(
        "https://management.ns.svc".parse().unwrap(),
        directory.0.join("ca.pem"),
        directory.0.join("token"),
        Duration::from_secs(5),
    )
    .unwrap();
    // Seed the real established TLS Channel. All subsequent credential loading,
    // cache reuse, metadata and invalid-update handling use production prepare.
    *management.inner.connection.lock().await = Some(TrustedConnection {
        ca_bundle: root.pem(),
        channel: connection.channel.clone(),
    });
    *connection.expected_token.lock().unwrap() = Some("Bearer projected-v1".into());
    let (mut client, request) = management
        .prepare(SyncConfigRequest::default())
        .await
        .unwrap();
    client.sync_config(request).await.unwrap();

    // Replace both path entries atomically while retaining identical CA bytes.
    directory.replace("ca.pem", &root.pem());
    directory.replace("token", b"projected-v2\n");
    *connection.expected_token.lock().unwrap() = Some("Bearer projected-v2".into());
    let (mut client, request) = management
        .prepare(SyncConfigRequest::default())
        .await
        .unwrap();
    client.sync_config(request).await.unwrap();
    assert_eq!(connection.connections.load(Ordering::SeqCst), 1);
    assert_eq!(connection.rpcs.load(Ordering::SeqCst), 2);
    {
        let tokens = connection.token_receipts.lock().unwrap();
        assert_eq!(tokens.len(), 2);
        assert!(tokens.iter().all(|(_, accepted)| *accepted));
        assert_ne!(tokens[0].0, tokens[1].0);
        println!(
            "{}",
            serde_json::json!({
                "event": "memory_tls_projected_credentials",
                "certificate_sha256": format!("{:x}", Sha256::digest(leaf.0.as_bytes())),
                "connections": 1,
                "rpcs": 2,
                "accepted_token_sha256": tokens.iter().map(|(hash, _)| hash).collect::<Vec<_>>(),
            })
        );
    }

    directory.replace("ca.pem", b"broken replacement trust bundle");
    assert!(matches!(
        management.prepare(SyncConfigRequest::default()).await,
        Err(ManagementChannelError::TrustBundleInvalid)
    ));
    assert!(management.inner.connection.lock().await.is_none());
    assert_eq!(connection.rpcs.load(Ordering::SeqCst), 2);
    println!(
        "{}",
        serde_json::json!({
            "event": "memory_tls_invalid_trust_update",
            "cached_channel_retired": true,
            "rpcs_after_invalid_update": connection.rpcs.load(Ordering::SeqCst),
        })
    );
}

#[tokio::test]
async fn valid_manifest_larger_than_tonic_default_is_received_and_installed() {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let mut response = fixture::full_response(1, now_ms, 120_000, None);
    let Some(sync_config_response::Configuration::FullBundle(manifest)) =
        response.configuration.as_mut()
    else {
        unreachable!();
    };
    let publication = manifest.publication.as_mut().unwrap();
    // Trailing JSON whitespace preserves the published snapshot's meaning.
    publication.payload.resize(5 * 1024 * 1024, b' ');
    publication.sha256 = Sha256::digest(&publication.payload).to_vec();
    fixture::seal(manifest);
    response.target_version = manifest.version.clone();
    let root = CertificateAuthority::new();
    let mut connection = connect(&root.pem(), &root.leaf("management.ns.svc"), response)
        .await
        .unwrap();
    let received = connection
        .client
        .sync_config(SyncConfigRequest::default())
        .await
        .unwrap()
        .into_inner();
    let installer = BundleInstaller::new(
        hiroute_domain::WorkspaceId::default(),
        Arc::new(SystemBundleClock),
        hiroute_domain::NativeProxyEnvironmentV1::from_variables("large-sync-test".into(), []),
    )
    .unwrap();
    installer.apply_verified_response(&received).unwrap();
    assert_eq!(installer.confirmed_version().unwrap().bundle_revision, 1);
    println!(
        "{}",
        serde_json::json!({
            "event": "memory_tls_large_manifest_installed",
            "publication_bytes": 5 * 1024 * 1024,
            "confirmed_revision": 1,
            "connections": connection.connections.load(Ordering::SeqCst),
            "rpcs": connection.rpcs.load(Ordering::SeqCst),
        })
    );
}

#[tokio::test]
async fn shared_usage_adapter_preserves_wire_records_and_rotates_credentials() {
    let root = CertificateAuthority::new();
    let connection = connect(
        &root.pem(),
        &root.leaf("management.ns.svc"),
        SyncConfigResponse::default(),
    )
    .await
    .unwrap();
    let directory = CredentialDirectory::new();
    directory.replace("ca.pem", &root.pem());
    directory.replace("token", b"projected-v1\n");
    let management = ManagementChannel::new(
        "https://management.ns.svc".parse().unwrap(),
        directory.0.join("ca.pem"),
        directory.0.join("token"),
        Duration::from_secs(5),
    )
    .unwrap();
    *management.inner.connection.lock().await = Some(TrustedConnection {
        ca_bundle: root.pem(),
        channel: connection.channel.clone(),
    });
    let reporting = management.clone();
    *connection.expected_token.lock().unwrap() = Some("Bearer projected-v1".into());
    let (mut client, sync) = management
        .prepare(SyncConfigRequest::default())
        .await
        .unwrap();
    client.sync_config(sync).await.unwrap();

    let envelope = b"original WAL envelope\0\xff".to_vec();
    let request = ReportUsageBatchRequest {
        instance: Some(InstanceIdentity {
            namespace: "default".into(),
            service_account: "gateway".into(),
            pod_name: "gateway-0".into(),
            pod_uid: "pod-uid".into(),
            process_epoch: "process-epoch".into(),
        }),
        control_epoch: "control-epoch".into(),
        batch_id: "stable-batch-id".into(),
        records: vec![UsageRecord {
            producer_epoch: "original-producer".into(),
            stream: UsageStream::ExecutionFact as i32,
            sequence: 7,
            event_id: "original-event-id".into(),
            request_id: "original-request-id".into(),
            bundle_version: Some(BundleVersion {
                workspace_id: "personal/default".into(),
                control_epoch: "control-epoch".into(),
                bundle_revision: 12,
                bundle_sha256: vec![9; 32],
            }),
            envelope_schema: "original.schema.v1".into(),
            envelope_sha256: Sha256::digest(&envelope).to_vec(),
            envelope,
        }],
    };
    let expected = ReportUsageBatchResponse {
        control_epoch: request.control_epoch.clone(),
        batch_id: request.batch_id.clone(),
        committed: vec![DurableWatermark {
            producer_epoch: "original-producer".into(),
            stream: UsageStream::ExecutionFact as i32,
            through_sequence: 7,
        }],
    };
    assert!(reporting.report_usage_batch(request.clone()).await.unwrap() == expected);
    directory.replace("token", b"projected-v2\n");
    *connection.expected_token.lock().unwrap() = Some("Bearer projected-v2".into());
    assert!(reporting.report_usage_batch(request.clone()).await.unwrap() == expected);
    assert!(*connection.reports.lock().unwrap() == vec![request.clone(), request.clone()]);
    assert_eq!(connection.connections.load(Ordering::SeqCst), 1);
    assert_eq!(connection.rpcs.load(Ordering::SeqCst), 3);
    {
        let tokens = connection.token_receipts.lock().unwrap();
        assert_eq!(tokens.len(), 3);
        assert!(tokens.iter().all(|(_, accepted)| *accepted));
        assert_eq!(tokens[0].0, tokens[1].0);
        assert_ne!(tokens[1].0, tokens[2].0);
    }

    directory.replace("token", b"projected-v1");
    assert!(reporting.report_usage_batch(request.clone()).await.is_err());
    assert_eq!(connection.rpcs.load(Ordering::SeqCst), 4);
    assert_eq!(connection.reports.lock().unwrap().len(), 2);
    assert!(!connection.token_receipts.lock().unwrap().last().unwrap().1);
    directory.replace("token", b"invalid token");
    assert!(reporting.report_usage_batch(request.clone()).await.is_err());
    assert_eq!(connection.rpcs.load(Ordering::SeqCst), 4);
    directory.replace("token", b"projected-v2");
    directory.replace("ca.pem", b"invalid replacement CA");
    assert!(reporting.report_usage_batch(request).await.is_err());
    assert!(management.inner.connection.lock().await.is_none());
    assert_eq!(connection.rpcs.load(Ordering::SeqCst), 4);
    assert_eq!(connection.connections.load(Ordering::SeqCst), 1);
    println!(
        "{}",
        serde_json::json!({
            "event": "memory_tls_shared_usage_adapter",
            "connections": 1,
            "sync_rpcs": 1,
            "accepted_report_rpcs": 2,
            "rejected_report_rpcs": 1,
            "original_wire_record_preserved": true,
            "rotated_token_same_connection": true,
            "invalid_credentials_prevented_rpc": true,
            "cached_channel_retired": true,
        })
    );
}

#[path = "tls_tests/lifecycle.rs"]
mod lifecycle;

#[path = "tls_tests/tier2_lifecycle.rs"]
mod tier2_lifecycle;

#[path = "loss_tests.rs"]
mod loss_tests;
