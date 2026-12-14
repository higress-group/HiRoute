use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hiroute_control_protocol::loss::v1::{ReportLossEvidenceRequest, ReportLossEvidenceResponse};
use hiroute_control_protocol::v1::gateway_control_client::GatewayControlClient;
use hiroute_control_protocol::v1::{
    InstanceIdentity, ReportUsageBatchRequest, ReportUsageBatchResponse, SyncConfigRequest,
    SyncConfigResponse,
};
use hiroute_management_rpc::{
    AllowedServiceAccount, AuthBoundary, KubeReviewConfig, KubeTokenReviewer, ManagementHandlers,
    ProjectedTls, WorkloadIdentity,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint};
use tonic::{Request, Status};

pub const AUDIENCE: &str = "hiroute-control-v1";
pub const SLOW_DELAY: Duration = Duration::from_millis(600);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct EffectCounts {
    pub configuration_reads: usize,
    pub instance_updates: usize,
    pub accounting_writes: usize,
    pub loss_evidence_writes: usize,
}

#[derive(Clone, Default)]
pub struct Effects(Arc<Mutex<EffectCounts>>);

#[tonic::async_trait]
impl ManagementHandlers for Effects {
    async fn sync_config(
        &self,
        caller: WorkloadIdentity,
        req: SyncConfigRequest,
    ) -> Result<SyncConfigResponse, Status> {
        assert_eq!(caller.pod_uid, "pod-uid-1");
        let mut effects = self.0.lock().unwrap();
        effects.configuration_reads += 1;
        effects.instance_updates += 1;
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
        caller: WorkloadIdentity,
        req: ReportUsageBatchRequest,
    ) -> Result<ReportUsageBatchResponse, Status> {
        assert_eq!(caller.pod_uid, "pod-uid-1");
        let mut effects = self.0.lock().unwrap();
        effects.instance_updates += 1;
        effects.accounting_writes += 1;
        Ok(ReportUsageBatchResponse {
            batch_id: req.batch_id,
            ..Default::default()
        })
    }
}

#[tonic::async_trait]
impl hiroute_management_rpc::loss::LossHandlers for Effects {
    async fn report_loss_evidence(
        &self,
        caller: WorkloadIdentity,
        request: ReportLossEvidenceRequest,
    ) -> Result<ReportLossEvidenceResponse, Status> {
        assert_eq!(caller.pod_uid, "pod-uid-1");
        self.0.lock().unwrap().loss_evidence_writes += 1;
        Ok(ReportLossEvidenceResponse {
            control_epoch: request.control_epoch,
            batch_id: request.batch_id,
        })
    }
}

impl Effects {
    pub fn snapshot(&self) -> EffectCounts {
        *self.0.lock().unwrap()
    }

    pub fn count(&self) -> usize {
        self.snapshot().instance_updates
    }
}

#[derive(Clone, Copy, Default)]
pub struct ApiCounts {
    pub entered: usize,
    pub finished: usize,
    pub cancelled: usize,
}

pub struct ApiFixture {
    pub url: String,
    pub ca_pem: Vec<u8>,
    pub token_file: PathBuf,
    pub counts: Arc<Mutex<HashMap<String, ApiCounts>>>,
    expected_bearer: Arc<Mutex<String>>,
    task: JoinHandle<()>,
    _files: tempfile::TempDir,
}

impl ApiFixture {
    pub async fn start() -> Self {
        let certified = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let key =
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(certified.key_pair.serialize_der()));
        let mut config = ServerConfig::builder_with_provider(Arc::new(
            tokio_rustls::rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![certified.cert.der().clone()], key)
        .unwrap();
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let counts = Arc::new(Mutex::new(HashMap::new()));
        let recorded = counts.clone();
        let expected_bearer = Arc::new(Mutex::new("management-review-credential".to_owned()));
        let server_bearer = expected_bearer.clone();
        let task = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let (socket, _) = accepted.unwrap();
                        let acceptor = acceptor.clone();
                        let recorded = recorded.clone();
                        let expected_bearer = server_bearer.clone();
                        connections.spawn(async move {
                            let Ok(mut socket) = acceptor.accept(socket).await else { return };
                            let mut bytes = Vec::new();
                            let header_end = loop {
                                let mut buffer = [0; 4096];
                                let length = socket.read(&mut buffer).await.unwrap();
                                if length == 0 { return; }
                                bytes.extend_from_slice(&buffer[..length]);
                                if let Some(end) = bytes.windows(4).position(|v| v == b"\r\n\r\n") {
                                    break end + 4;
                                }
                                assert!(bytes.len() < 65536);
                            };
                            let headers = String::from_utf8_lossy(&bytes[..header_end]);
                            assert!(headers.starts_with("POST /apis/authentication.k8s.io/v1/tokenreviews HTTP/1.1\r\n"));
                            let expected = format!("authorization: bearer {}\r\n", expected_bearer.lock().unwrap());
                            assert!(headers.to_lowercase().contains(&expected));
                            let length = headers.lines().find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().unwrap())
                            }).unwrap();
                            while bytes.len() < header_end + length {
                                let mut buffer = [0; 4096];
                                let length = socket.read(&mut buffer).await.unwrap();
                                if length == 0 { return; }
                                bytes.extend_from_slice(&buffer[..length]);
                            }
                            let review: Value = serde_json::from_slice(&bytes[header_end..header_end + length]).unwrap();
                            assert_eq!(review["apiVersion"], "authentication.k8s.io/v1");
                            assert_eq!(review["kind"], "TokenReview");
                            assert_eq!(review["spec"]["audiences"], json!([AUDIENCE]));
                            let token = review["spec"]["token"].as_str().unwrap().to_owned();
                            recorded.lock().unwrap().entry(token.clone()).or_insert(ApiCounts::default()).entered += 1;
                            if token == "slow-late" {
                                tokio::time::sleep(SLOW_DELAY).await;
                            } else if token.starts_with("slow-") {
                                let mut byte = [0];
                                tokio::select! {
                                    _ = tokio::time::sleep(SLOW_DELAY) => {}
                                    _ = socket.read(&mut byte) => {
                                        recorded.lock().unwrap().get_mut(&token).unwrap().cancelled += 1;
                                        return;
                                    }
                                }
                            }
                            let body = response(&token).to_string();
                            let status = if token == "api-error" { "503 Service Unavailable" } else { "200 OK" };
                            let header = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                            let _ = socket.write_all(header.as_bytes()).await;
                            let _ = socket.write_all(body.as_bytes()).await;
                            recorded.lock().unwrap().get_mut(&token).unwrap().finished += 1;
                        });
                    }
                    Some(result) = connections.join_next(), if !connections.is_empty() => {
                        result.unwrap();
                    }
                }
            }
        });
        let files = tempfile::tempdir().unwrap();
        let token_file = files.path().join("token");
        std::fs::write(&token_file, "management-review-credential").unwrap();
        Self {
            url: format!("https://localhost:{}", address.port()),
            ca_pem: certified.cert.pem().into_bytes(),
            token_file,
            counts,
            expected_bearer,
            task,
            _files: files,
        }
    }

    pub fn stop(&self) {
        self.task.abort();
    }

    pub fn count(&self, token: &str) -> ApiCounts {
        self.counts
            .lock()
            .unwrap()
            .get(token)
            .copied()
            .unwrap_or_default()
    }

    pub fn rotate_management_credential(&self) {
        let replacement = self.token_file.with_extension("next");
        std::fs::write(&replacement, "rotated-management-review-credential").unwrap();
        std::fs::rename(replacement, &self.token_file).unwrap();
        *self.expected_bearer.lock().unwrap() = "rotated-management-review-credential".into();
    }
}

impl Drop for ApiFixture {
    fn drop(&mut self) {
        self.stop();
    }
}

fn response(token: &str) -> Value {
    let mut status = json!({
        "authenticated": true, "audiences": [AUDIENCE],
        "user": {
            "username": "system:serviceaccount:gateway-system:gateway",
            "uid": "service-account-uid",
            "extra": {
                "authentication.kubernetes.io/pod-name": ["gateway-1"],
                "authentication.kubernetes.io/pod-uid": ["pod-uid-1"]
            }
        }
    });
    match token {
        "invalid-issuer" | "expired" | "invalid-audience" => {
            status = json!({"authenticated":false,"error":"synthetic rejected token"});
        }
        "wrong-returned-audience" => status["audiences"] = json!(["other-service"]),
        "wrong-sa" => {
            status["user"]["username"] = json!("system:serviceaccount:gateway-system:other")
        }
        "missing-uid" => {
            status["user"]["extra"]
                .as_object_mut()
                .unwrap()
                .remove("authentication.kubernetes.io/pod-uid");
        }
        "multiple-uids" => {
            status["user"]["extra"]["authentication.kubernetes.io/pod-uid"] =
                json!(["pod-uid-1", "pod-uid-2"])
        }
        "wrong-uid" => {
            status["user"]["extra"]["authentication.kubernetes.io/pod-uid"] =
                json!(["different-uid"])
        }
        "wrong-pod" => {
            status["user"]["extra"]["authentication.kubernetes.io/pod-name"] =
                json!(["different-pod"])
        }
        "valid" | "slow-configured" | "slow-deadline" | "slow-cancel" | "slow-late"
        | "api-error" => {}
        _ => status = json!({"authenticated":false,"error":"unknown synthetic token"}),
    }
    json!({"apiVersion":"authentication.k8s.io/v1","kind":"TokenReview","status":status})
}

pub struct Harness {
    pub client: GatewayControlClient<Channel>,
    pub loss_client:
        hiroute_control_protocol::loss::v1::gateway_loss_report_client::GatewayLossReportClient<
            Channel,
        >,
    pub auth: AuthBoundary,
    pub effects: Effects,
    #[allow(dead_code)]
    pub address: std::net::SocketAddr,
    #[allow(dead_code)]
    ca_pem: String,
    shutdown: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
    _files: tempfile::TempDir,
}

impl Harness {
    pub async fn start(api: &ApiFixture, timeout: Duration) -> Self {
        let effects = Effects::default();
        Self::start_inner(
            api,
            timeout,
            effects.clone(),
            effects.clone(),
            Some(Arc::new(effects)),
        )
        .await
    }

    #[allow(dead_code)]
    pub async fn start_with_handlers<H: ManagementHandlers>(
        api: &ApiFixture,
        timeout: Duration,
        handlers: H,
    ) -> Self {
        Self::start_inner(api, timeout, handlers, Effects::default(), None).await
    }

    #[allow(dead_code)]
    pub async fn start_with_internal<H: ManagementHandlers>(
        api: &ApiFixture,
        timeout: Duration,
        handlers: H,
        loss: Arc<dyn hiroute_management_rpc::loss::LossHandlers>,
    ) -> Self {
        Self::start_inner(api, timeout, handlers, Effects::default(), Some(loss)).await
    }

    async fn start_inner<H: ManagementHandlers>(
        api: &ApiFixture,
        timeout: Duration,
        handlers: H,
        effects: Effects,
        loss: Option<Arc<dyn hiroute_management_rpc::loss::LossHandlers>>,
    ) -> Self {
        let certified = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let files = tempfile::tempdir().unwrap();
        let generation = files.path().join("generation-1");
        std::fs::create_dir(&generation).unwrap();
        std::fs::write(generation.join("tls.crt"), certified.cert.pem()).unwrap();
        std::fs::write(
            generation.join("tls.key"),
            certified.key_pair.serialize_pem(),
        )
        .unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("generation-1", files.path().join("..data")).unwrap();
        let tls = ProjectedTls::load(files.path(), Arc::new(|_| {})).unwrap();
        let reviewer = KubeTokenReviewer::new(KubeReviewConfig {
            api_server: api.url.clone(),
            ca_pem: api.ca_pem.clone(),
            bearer_token_file: api.token_file.clone(),
        })
        .unwrap();
        let auth = AuthBoundary::new(
            reviewer,
            AllowedServiceAccount {
                namespace: "gateway-system".into(),
                service_account: "gateway".into(),
            },
            timeout,
            1,
        )
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server_auth = auth.clone();
        let (shutdown, stopped) = oneshot::channel();
        let task = tokio::spawn(async move {
            hiroute_management_rpc::serve_with_internal(
                listener,
                tls,
                Duration::from_millis(25),
                server_auth,
                handlers,
                hiroute_management_rpc::InternalServices {
                    loss,
                    ..Default::default()
                },
                async {
                    let _ = stopped.await;
                },
            )
            .await
            .unwrap();
        });
        let ca_pem = certified.cert.pem();
        let channel = Self::channel_at(address, &ca_pem).await;
        let client = GatewayControlClient::new(channel.clone());
        let loss_client = hiroute_control_protocol::loss::v1::gateway_loss_report_client::GatewayLossReportClient::new(channel);
        Self {
            client,
            loss_client,
            auth,
            effects,
            address,
            ca_pem,
            shutdown: Some(shutdown),
            task,
            _files: files,
        }
    }

    #[allow(dead_code)]
    pub async fn connect_via(
        &self,
        address: std::net::SocketAddr,
    ) -> GatewayControlClient<Channel> {
        Self::connect_at(address, &self.ca_pem).await
    }

    async fn connect_at(address: std::net::SocketAddr, ca: &str) -> GatewayControlClient<Channel> {
        GatewayControlClient::new(Self::channel_at(address, ca).await)
    }

    async fn channel_at(address: std::net::SocketAddr, ca: &str) -> Channel {
        Endpoint::from_shared(format!("https://localhost:{}", address.port()))
            .unwrap()
            .tls_config(
                ClientTlsConfig::new()
                    .ca_certificate(Certificate::from_pem(ca))
                    .domain_name("localhost"),
            )
            .unwrap()
            .connect_timeout(Duration::from_secs(2))
            .connect()
            .await
            .unwrap()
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

pub fn instance() -> InstanceIdentity {
    InstanceIdentity {
        namespace: "gateway-system".into(),
        service_account: "gateway".into(),
        pod_name: "gateway-1".into(),
        pod_uid: "pod-uid-1".into(),
        process_epoch: "c3160a221b584daf83b9fcd50bfdc223".into(),
    }
}

pub fn authenticated<T>(body: T, token: &str, timeout: Option<Duration>) -> Request<T> {
    let mut request = Request::new(body);
    request
        .metadata_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    if let Some(timeout) = timeout {
        request.set_timeout(timeout);
    }
    request
}

pub async fn call(
    client: &mut GatewayControlClient<Channel>,
    report: bool,
    token: &str,
    identity: Option<InstanceIdentity>,
    timeout: Option<Duration>,
) -> Result<(), Status> {
    if report {
        client
            .report_usage_batch(authenticated(
                ReportUsageBatchRequest {
                    instance: identity,
                    batch_id: "batch".into(),
                    ..Default::default()
                },
                token,
                timeout,
            ))
            .await
            .map(|response| assert_eq!(response.into_inner().batch_id, "batch"))
    } else {
        client
            .sync_config(authenticated(
                SyncConfigRequest {
                    instance: identity,
                    workspace_id: "workspace".into(),
                    ..Default::default()
                },
                token,
                timeout,
            ))
            .await
            .map(|response| {
                let version = response
                    .into_inner()
                    .target_version
                    .expect("reviewed configuration");
                assert_eq!(version.workspace_id, "workspace");
                assert_eq!(version.bundle_revision, 41);
            })
    }
}

pub async fn wait_for(mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("condition reached within two seconds");
}
