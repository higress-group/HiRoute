//! Controlled HTTPS peer adapted from T09 workload-auth fixtures. The production
//! TokenReview client, TLS RPC listener, identity binding and registry stay real.
use hiroute_control_protocol::v1::gateway_control_client::GatewayControlClient;
use hiroute_management_rpc::{
    AllowedServiceAccount, AuthBoundary, KubeReviewConfig, KubeTokenReviewer, ManagementHandlers,
    ProjectedTls,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::oneshot,
    task::JoinHandle,
};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{
        ServerConfig,
        pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer},
    },
};
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint};
pub const AUDIENCE: &str = "hiroute-control-v1";
pub struct Api {
    url: String,
    ca: Vec<u8>,
    credential: PathBuf,
    pub reviewed: Arc<Mutex<Vec<(String, String)>>>,
    task: JoinHandle<()>,
    _files: tempfile::TempDir,
}
impl Api {
    pub async fn start() -> Self {
        let certified = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let config = ServerConfig::builder_with_provider(Arc::new(
            tokio_rustls::rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![certified.cert.der().clone()],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(certified.key_pair.serialize_der())),
        )
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let reviewed = Arc::new(Mutex::new(Vec::new()));
        let records = reviewed.clone();
        let identities = BTreeMap::from([
            ("pod-a", ("a", "uid-a")),
            ("pod-b-old", ("b", "uid-b-old")),
            ("pod-b-new", ("b", "uid-b-new")),
        ]);
        let task = tokio::spawn(async move {
            let mut tasks = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let (socket, _) = accepted.unwrap();
                        let acceptor = acceptor.clone(); let records = records.clone(); let identities = identities.clone();
                        tasks.spawn(async move {
                            let mut socket = acceptor.accept(socket).await.unwrap();
                            let mut bytes = Vec::new();
                            let header_end = loop {
                                let mut buffer = [0;4096];let count = socket.read(&mut buffer).await.unwrap();
                                if count == 0 {return} bytes.extend_from_slice(&buffer[..count]);
                                if let Some(index)=bytes.windows(4).position(|value|value==b"\r\n\r\n") {break index+4}
                                assert!(bytes.len()<65_536);
                            };
                            let headers=String::from_utf8_lossy(&bytes[..header_end]);
                            assert!(headers.starts_with("POST /apis/authentication.k8s.io/v1/tokenreviews HTTP/1.1\r\n"));
                            assert!(headers.to_ascii_lowercase().contains("authorization: bearer t19-reviewer\r\n"));
                            let length=headers.lines().find_map(|line| {let(name,value)=line.split_once(':')?;name.eq_ignore_ascii_case("content-length").then(||value.trim().parse::<usize>().unwrap())}).unwrap();
                            while bytes.len()<header_end+length {let mut buffer=[0;4096];let count=socket.read(&mut buffer).await.unwrap();if count==0{return}bytes.extend_from_slice(&buffer[..count]);}
                            let review:Value=serde_json::from_slice(&bytes[header_end..header_end+length]).unwrap();
                            assert_eq!(review["spec"]["audiences"],json!([AUDIENCE]));
                            let token=review["spec"]["token"].as_str().unwrap();
                            let status=if let Some((pod,uid))=identities.get(token) {
                                records.lock().unwrap().push(((*pod).into(),(*uid).into()));
                                json!({"authenticated":true,"audiences":[AUDIENCE],"user":{"username":"system:serviceaccount:gateway:hiroute-gateway","uid":"reviewed-service-account","extra":{"authentication.kubernetes.io/pod-name":[pod],"authentication.kubernetes.io/pod-uid":[uid]}}})
                            } else {json!({"authenticated":false})};
                            let body=json!({"apiVersion":"authentication.k8s.io/v1","kind":"TokenReview","status":status}).to_string();
                            let header=format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",body.len());
                            socket.write_all(header.as_bytes()).await.unwrap(); socket.write_all(body.as_bytes()).await.unwrap();
                        });
                    }
                    Some(result)=tasks.join_next(), if !tasks.is_empty() => {result.unwrap();}
                }
            }
        });
        let files = tempfile::tempdir().unwrap();
        let credential = files.path().join("reviewer-token");
        std::fs::write(&credential, "t19-reviewer").unwrap();
        Self {
            url: format!("https://localhost:{}", address.port()),
            ca: certified.cert.pem().into_bytes(),
            credential,
            reviewed,
            task,
            _files: files,
        }
    }
}
impl Drop for Api {
    fn drop(&mut self) {
        self.task.abort();
    }
}
pub struct Rpc {
    pub client: GatewayControlClient<Channel>,
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
    _files: tempfile::TempDir,
}
impl Rpc {
    pub async fn start(api: &Api, handlers: impl ManagementHandlers) -> Self {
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
            ca_pem: api.ca.clone(),
            bearer_token_file: api.credential.clone(),
        })
        .unwrap();
        let auth = AuthBoundary::new(
            reviewer,
            AllowedServiceAccount {
                namespace: "gateway".into(),
                service_account: "hiroute-gateway".into(),
            },
            Duration::from_secs(3),
            4,
        )
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(async move {
            hiroute_management_rpc::serve(
                listener,
                tls,
                Duration::from_millis(25),
                auth,
                handlers,
                async {
                    let _ = stopped.await;
                },
            )
            .await
            .unwrap();
        });
        let channel = Endpoint::from_shared(format!("https://localhost:{}", address.port()))
            .unwrap()
            .tls_config(
                ClientTlsConfig::new()
                    .ca_certificate(Certificate::from_pem(certified.cert.pem()))
                    .domain_name("localhost"),
            )
            .unwrap()
            .connect_timeout(Duration::from_secs(3))
            .connect()
            .await
            .unwrap();
        Self {
            client: GatewayControlClient::new(channel),
            stop: Some(stop),
            task,
            _files: files,
        }
    }
    pub async fn finish(mut self) {
        let _ = self.stop.take().unwrap().send(());
        tokio::time::timeout(Duration::from_secs(5), &mut self.task)
            .await
            .unwrap()
            .unwrap();
    }
}
impl Drop for Rpc {
    fn drop(&mut self) {
        self.task.abort();
    }
}
