//! Real TLS enrollment, shared business traffic, renewal and saved-identity recovery.
use super::*;
use hiroute_control_protocol::v1::{
    ReportUsageBatchRequest, ReportUsageBatchResponse, SyncConfigRequest, SyncConfigResponse,
    gateway_control_server::{GatewayControl, GatewayControlServer},
    node_enrollment_server::{NodeEnrollment, NodeEnrollmentServer},
};
use rcgen::{
    BasicConstraints, Certificate as RcgenCertificate, CertificateParams,
    CertificateSigningRequestParams, ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose,
};
use sha2::{Digest, Sha256};
use std::{
    net::SocketAddr,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize},
    },
};
use tokio_stream::wrappers::TcpListenerStream;
use tonic::{
    Response, Status,
    transport::{Server, ServerTlsConfig},
};

struct Authority {
    cert: RcgenCertificate,
    key: KeyPair,
}
impl Authority {
    fn new() -> Self {
        let mut p = CertificateParams::new(Vec::<String>::new()).unwrap();
        p.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        p.key_usages = vec![
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::DigitalSignature,
        ];
        let key = KeyPair::generate().unwrap();
        let cert = p.self_signed(&key).unwrap();
        Self { cert, key }
    }
    fn server(&self) -> (String, String) {
        let key = KeyPair::generate().unwrap();
        let mut p = CertificateParams::new(vec!["localhost".into()]).unwrap();
        p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let cert = p.signed_by(&key, &self.cert, &self.key).unwrap();
        (cert.pem(), key.serialize_pem())
    }
    fn node(&self, csr: Vec<u8>, workspace: &str) -> Result<NodeCertificate, Status> {
        use x509_parser::prelude::FromDer;
        let (_, parsed) =
            x509_parser::certification_request::X509CertificationRequest::from_der(&csr)
                .map_err(|_| Status::invalid_argument("bad CSR"))?;
        let id = Sha256::digest(parsed.certification_request_info.subject_pki.raw)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        let mut request = CertificateSigningRequestParams::from_der(&csr.into())
            .map_err(|_| Status::invalid_argument("bad CSR"))?;
        let mut p = CertificateParams::new(Vec::<String>::new()).unwrap();
        p.not_before = time::OffsetDateTime::now_utc() - time::Duration::minutes(1);
        p.not_after = time::OffsetDateTime::from_unix_timestamp(
            time::OffsetDateTime::now_utc().unix_timestamp() + 3600,
        )
        .unwrap();
        p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        p.subject_alt_names = vec![rcgen::SanType::URI(
            format!("urn:hiroute:node:{id}").try_into().unwrap(),
        )];
        let expiry = p.not_after.unix_timestamp() as u64 * 1000;
        request.params = p;
        let cert = request
            .signed_by(&self.cert, &self.key)
            .map_err(|_| Status::internal("sign failed"))?;
        Ok(NodeCertificate {
            node_id: id,
            workspace_id: workspace.into(),
            certificate_pem: cert.pem(),
            expires_at_ms: expiry,
        })
    }
}
#[derive(Clone)]
struct Peer {
    ca: Arc<Authority>,
    enrolls: Arc<AtomicUsize>,
    renewals: Arc<AtomicUsize>,
    business: Arc<AtomicUsize>,
    denied: Arc<AtomicBool>,
    fail_first: Arc<AtomicBool>,
    enrolled_keys: Arc<Mutex<Vec<String>>>,
    workspace: String,
    response: Arc<Mutex<SyncConfigResponse>>,
    sync_requests: Arc<Mutex<Vec<SyncConfigRequest>>>,
}
impl Peer {
    fn authenticated<T>(&self, req: &Request<T>) -> Result<(), Status> {
        assert!(!req.metadata().contains_key("authorization"));
        if self.denied.load(Ordering::Relaxed) {
            return Err(Status::permission_denied("revoked"));
        }
        if req.peer_certs().is_none_or(|certs| certs.is_empty()) {
            return Err(Status::unauthenticated("client certificate required"));
        }
        Ok(())
    }
}
#[tonic::async_trait]
impl NodeEnrollment for Peer {
    async fn enroll(
        &self,
        request: Request<EnrollNodeRequest>,
    ) -> Result<Response<NodeCertificate>, Status> {
        assert!(!request.metadata().contains_key("authorization"));
        self.enrolls.fetch_add(1, Ordering::Relaxed);
        let input = request.into_inner();
        if input.join_token != "join-secret" {
            return Err(Status::unauthenticated("invalid registration"));
        }
        if !input.expected_workspace.is_empty() && input.expected_workspace != self.workspace {
            return Err(Status::permission_denied("workspace mismatch"));
        }
        let certificate = self.ca.node(input.csr_der, &self.workspace)?;
        self.enrolled_keys
            .lock()
            .unwrap()
            .push(certificate.node_id.clone());
        if self.fail_first.swap(false, Ordering::Relaxed) {
            return Err(Status::unavailable("registration response lost"));
        }
        Ok(Response::new(certificate))
    }
    async fn renew(
        &self,
        request: Request<RenewNodeRequest>,
    ) -> Result<Response<NodeCertificate>, Status> {
        self.authenticated(&request)?;
        self.renewals.fetch_add(1, Ordering::Relaxed);
        self.ca
            .node(request.into_inner().csr_der, &self.workspace)
            .map(Response::new)
    }
}
#[tonic::async_trait]
impl GatewayControl for Peer {
    async fn sync_config(
        &self,
        request: Request<SyncConfigRequest>,
    ) -> Result<Response<SyncConfigResponse>, Status> {
        self.authenticated(&request)?;
        self.business.fetch_add(1, Ordering::Relaxed);
        self.sync_requests
            .lock()
            .unwrap()
            .push(request.into_inner());
        Ok(Response::new(self.response.lock().unwrap().clone()))
    }
    async fn report_usage_batch(
        &self,
        request: Request<ReportUsageBatchRequest>,
    ) -> Result<Response<ReportUsageBatchResponse>, Status> {
        self.authenticated(&request)?;
        self.business.fetch_add(1, Ordering::Relaxed);
        Ok(Response::new(ReportUsageBatchResponse::default()))
    }
}
struct Fixture {
    root: PathBuf,
    peer: Peer,
    address: SocketAddr,
    task: tokio::task::JoinHandle<Result<(), tonic::transport::Error>>,
}
impl Fixture {
    async fn start() -> Self {
        Self::start_response(None).await
    }
    async fn start_response(response: Option<SyncConfigResponse>) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let _ = rustls::crypto::ring::default_provider().install_default();
        let root = std::env::temp_dir().join(format!(
            "hiroute-node-tls-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let ca = Arc::new(Authority::new());
        let leaf = ca.server();
        std::fs::write(root.join("ca.pem"), ca.cert.pem()).unwrap();
        std::fs::write(root.join("join.token"), "join-secret\n").unwrap();
        let peer = Peer {
            ca: ca.clone(),
            enrolls: Arc::default(),
            renewals: Arc::default(),
            business: Arc::default(),
            denied: Arc::default(),
            fail_first: Arc::default(),
            enrolled_keys: Arc::default(),
            workspace: response
                .as_ref()
                .and_then(|r| r.target_version.as_ref())
                .map(|v| v.workspace_id.clone())
                .unwrap_or_else(|| "enterprise/test".into()),
            response: Arc::new(Mutex::new(response.unwrap_or_default())),
            sync_requests: Arc::default(),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(
            Server::builder()
                .tls_config(
                    ServerTlsConfig::new()
                        .identity(Identity::from_pem(leaf.0, leaf.1))
                        .client_ca_root(Certificate::from_pem(ca.cert.pem()))
                        .client_auth_optional(true),
                )
                .unwrap()
                .add_service(NodeEnrollmentServer::new(peer.clone()))
                .add_service(GatewayControlServer::new(peer.clone()))
                .serve_with_incoming(TcpListenerStream::new(listener)),
        );
        Self {
            root,
            peer,
            address,
            task,
        }
    }
    fn channel(&self) -> ManagementChannel {
        ManagementChannel::new(
            format!("https://localhost:{}", self.address.port())
                .parse()
                .unwrap(),
            self.root.join("ca.pem"),
            self.root.join("join.token"),
            Duration::from_secs(3),
        )
        .unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn enrollment_retries_same_key_and_business_uses_client_certificate_without_bearer() {
    let fixture = Fixture::start().await;
    fixture.peer.fail_first.store(true, Ordering::Relaxed);
    let channel = fixture.channel();
    let (node, workspace) = channel.initialize(None).await.unwrap();
    assert_eq!(workspace.as_str(), "enterprise/test");
    let keys = fixture.peer.enrolled_keys.lock().unwrap().clone();
    assert_eq!(keys.len(), 2);
    assert_eq!(keys[0], keys[1]);
    assert_eq!(keys[0], node);
    let copy = channel.clone();
    let (mut control, request) = copy.prepare(SyncConfigRequest::default()).await.unwrap();
    assert!(!request.metadata().contains_key("authorization"));
    control.sync_config(request).await.unwrap();
    let (mut control, request) = channel
        .prepare(ReportUsageBatchRequest::default())
        .await
        .unwrap();
    control.report_usage_batch(request).await.unwrap();
    assert_eq!(fixture.peer.business.load(Ordering::Relaxed), 2);
    assert!(channel.readiness(&node, workspace.as_str()).valid());
    channel
        .inner
        .state
        .write()
        .await
        .as_mut()
        .unwrap()
        .renew_at_ms = 0;
    channel.prepare_rpc(()).await.unwrap();
    assert_eq!(fixture.peer.renewals.load(Ordering::Relaxed), 1);
    fixture.peer.denied.store(true, Ordering::Relaxed);
    channel
        .inner
        .state
        .write()
        .await
        .as_mut()
        .unwrap()
        .renew_at_ms = 0;
    assert!(matches!(
        channel.prepare_rpc(()).await,
        Err(ManagementChannelError::Revoked)
    ));
    assert!(!channel.readiness(&node, workspace.as_str()).valid());
    assert!(matches!(
        channel.prepare_rpc(()).await,
        Err(ManagementChannelError::Revoked)
    ));
    assert_eq!(fixture.peer.enrolls.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn persisted_node_restarts_without_registration_credential_and_wrong_workspace_fails_closed()
{
    let fixture = Fixture::start().await;
    let identity = fixture.root.join("private");
    let channel = fixture
        .channel()
        .with_identity_directory(identity.clone())
        .unwrap();
    let (node, ws) = channel.initialize(Some("enterprise/test")).await.unwrap();
    drop(channel);
    std::fs::remove_file(fixture.root.join("join.token")).unwrap();
    let channel = fixture.channel().with_identity_directory(identity).unwrap();
    let (same, workspace) = channel.initialize(None).await.unwrap();
    assert_eq!(same, node);
    assert_eq!(workspace, ws);
    assert_eq!(fixture.peer.enrolls.load(Ordering::Relaxed), 1);
    assert!(matches!(
        channel.initialize(Some("other/workspace")).await,
        Err(ManagementChannelError::Workspace)
    ));
}

#[tokio::test]
async fn incorrect_registration_credential_or_server_trust_never_reaches_business() {
    let fixture = Fixture::start().await;
    std::fs::write(fixture.root.join("join.token"), "wrong").unwrap();
    assert!(matches!(
        fixture.channel().initialize(None).await,
        Err(ManagementChannelError::Enrollment(
            tonic::Code::Unauthenticated
        ))
    ));
    std::fs::write(fixture.root.join("ca.pem"), Authority::new().cert.pem()).unwrap();
    assert!(matches!(
        fixture.channel().initialize(None).await,
        Err(ManagementChannelError::Connect)
    ));
    assert_eq!(fixture.peer.business.load(Ordering::Relaxed), 0);
}

mod tier2_lifecycle;
