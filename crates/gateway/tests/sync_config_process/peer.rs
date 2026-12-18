//! Controlled management peer that records TLS handshakes and authenticated RPCs.
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hiroute_control_protocol::bundles::decode_sync_response;
use hiroute_control_protocol::v1::gateway_control_server::{GatewayControl, GatewayControlServer};
use hiroute_control_protocol::v1::{
    DeletionBarrier, DeletionCursor, DeletionPage, DurableWatermark, ReportUsageBatchRequest,
    ReportUsageBatchResponse, SyncConfigRequest, SyncConfigResponse,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio_stream::wrappers::ReceiverStream;
use tonic::transport::Server;
use tonic::transport::server::{TcpConnectInfo, TlsConnectInfo};
use tonic::{Request, Response, Status};

struct Peer {
    root: PathBuf,
    records: Arc<Mutex<File>>,
    certificate: String,
    server: SocketAddr,
}

#[tonic::async_trait]
impl GatewayControl for Peer {
    async fn sync_config(
        &self,
        request: Request<SyncConfigRequest>,
    ) -> Result<Response<SyncConfigResponse>, Status> {
        let token = request
            .metadata()
            .get("authorization")
            .and_then(|v| v.to_str().ok());
        let accepted = token
            == Some(
                fs::read_to_string(self.root.join("accepted-token"))
                    .unwrap()
                    .as_str(),
            );
        let token_sha256 = token.map(|value| format!("{:x}", Sha256::digest(value.as_bytes())));
        let peer = request
            .extensions()
            .get::<TlsConnectInfo<TcpConnectInfo>>()
            .and_then(|info| info.get_ref().remote_addr());
        let request = request.into_inner();
        let instance = request.instance.as_ref().unwrap();
        let stage = fs::read_to_string(self.root.join("stage")).unwrap();
        let record = json!({
            "stage": stage,
            "method": "sync_config",
            "peer": peer.map(|value| value.to_string()),
            "server": self.server.to_string(),
            "certificate_sha256": self.certificate,
            "accepted": accepted,
            "token_sha256": token_sha256,
            "namespace": instance.namespace,
            "service_account": instance.service_account,
            "pod_uid": instance.pod_uid,
            "pod_name": instance.pod_name,
            "process_epoch": instance.process_epoch,
            "confirmed": request.confirmed_version.as_ref().map(|v| v.bundle_revision),
            "rejected": request.rejected_version.as_ref().map(|v| v.bundle_revision),
            "rejection_reason": request.rejection_reason,
            "received": request.deletion_cursor.as_ref().map(|cursor| cursor.sequence),
            "cleared": request.cleared_through.as_ref().map(|cursor| cursor.sequence),
        });
        let mut records = self.records.lock().unwrap();
        writeln!(records, "{record}").unwrap();
        records.flush().unwrap();
        drop(records);
        if !accepted {
            return Err(Status::unauthenticated(
                "controlled peer rejected projected token",
            ));
        }
        let mut response = decode_sync_response(&fs::read(self.root.join("response.pb")).unwrap())
            .map_err(|_| Status::internal("invalid peer fixture"))?;
        let mut next = request
            .deletion_cursor
            .clone()
            .unwrap_or_else(|| DeletionCursor {
                control_epoch: response
                    .target_version
                    .as_ref()
                    .unwrap()
                    .control_epoch
                    .clone(),
                sequence: 0,
            });
        let mut page = DeletionPage {
            after: request.deletion_cursor,
            ..Default::default()
        };
        if stage == "deletion" && next.sequence == 0 {
            next.sequence = 1;
            page.barriers.push(DeletionBarrier {
                sequence: 1,
                workspace_id: request.workspace_id,
                session_id: "test-session".into(),
                session_generation: 1,
                operation_id: "delete-1".into(),
            });
        } else if stage == "cursor-reset" && next.sequence < 10 {
            next.sequence = 10;
            page.reset_required = true;
        }
        page.next = Some(next);
        response.deletions = Some(page);
        Ok(Response::new(response))
    }

    async fn report_usage_batch(
        &self,
        request: Request<ReportUsageBatchRequest>,
    ) -> Result<Response<ReportUsageBatchResponse>, Status> {
        let token = request
            .metadata()
            .get("authorization")
            .and_then(|value| value.to_str().ok());
        let accepted = token
            == Some(
                fs::read_to_string(self.root.join("accepted-token"))
                    .unwrap()
                    .as_str(),
            );
        let token_sha256 = token.map(|value| format!("{:x}", Sha256::digest(value.as_bytes())));
        let peer = request
            .extensions()
            .get::<TlsConnectInfo<TcpConnectInfo>>()
            .and_then(|info| info.get_ref().remote_addr());
        let request = request.into_inner();
        let instance = request.instance.as_ref().unwrap();
        let record = json!({
            "stage": fs::read_to_string(self.root.join("stage")).unwrap(),
            "method": "report_usage_batch",
            "peer": peer.map(|value| value.to_string()),
            "server": self.server.to_string(),
            "certificate_sha256": self.certificate,
            "accepted": accepted,
            "token_sha256": token_sha256,
            "namespace": instance.namespace,
            "service_account": instance.service_account,
            "pod_uid": instance.pod_uid,
            "pod_name": instance.pod_name,
            "process_epoch": instance.process_epoch,
            "control_epoch": request.control_epoch,
            "batch_id": request.batch_id,
            "records": request.records.iter().map(|row| json!({
                "event_id": row.event_id,
                "request_id": row.request_id,
                "producer_epoch": row.producer_epoch,
                "stream": row.stream,
                "sequence": row.sequence,
                "bundle_revision": row.bundle_version.as_ref().map(|version| version.bundle_revision),
                "envelope_sha256": format!("{:x}", Sha256::digest(&row.envelope)),
                "envelope_digest_valid": row.envelope_sha256 == Sha256::digest(&row.envelope).to_vec(),
                "fact_kind": serde_json::from_slice::<serde_json::Value>(&row.envelope)
                    .ok().and_then(|envelope| envelope["fact"]["kind"].as_str().map(str::to_owned)),
            })).collect::<Vec<_>>(),
        });
        let mut records = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.root.join("usage.jsonl"))
            .unwrap();
        writeln!(records, "{record}").unwrap();
        records.sync_all().unwrap();
        if !accepted {
            return Err(Status::unauthenticated(
                "controlled peer rejected projected token",
            ));
        }
        if self.root.join("refuse-usage").exists() {
            return Err(Status::unavailable("controlled accounting outage"));
        }
        let mut watermarks = std::collections::BTreeMap::new();
        for row in request.records {
            watermarks
                .entry((row.producer_epoch, row.stream))
                .and_modify(|through: &mut u64| *through = (*through).max(row.sequence))
                .or_insert(row.sequence);
        }
        Ok(Response::new(ReportUsageBatchResponse {
            control_epoch: request.control_epoch,
            batch_id: request.batch_id,
            committed: watermarks
                .into_iter()
                .map(
                    |((producer_epoch, stream), through_sequence)| DurableWatermark {
                        producer_epoch,
                        stream,
                        through_sequence,
                    },
                )
                .collect(),
        }))
    }
}

/// Launched by the parent test as an independent management process.
#[test]
#[ignore = "subprocess entry invoked by sync_config_real_gateway_tls_rotation"]
fn sync_config_peer_process() {
    let Some(root) = std::env::var_os("HIROUTE_SYNC_PEER_ROOT") else {
        return;
    };
    let root = PathBuf::from(root);
    let address: SocketAddr = std::env::var("HIROUTE_SYNC_PEER_ADDRESS")
        .unwrap()
        .parse()
        .unwrap();
    let certificate = fs::read(root.join("server.crt")).unwrap();
    let key = fs::read(root.join("server.key")).unwrap();
    let peer = Peer {
        root: root.clone(),
        records: Arc::new(Mutex::new(
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(root.join("requests.jsonl"))
                .unwrap(),
        )),
        certificate: format!("{:x}", Sha256::digest(&certificate)),
        server: address,
    };
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let listener = tokio::net::TcpListener::bind(address).await.unwrap();
        let certificates = rustls_pemfile::certs(&mut certificate.as_slice())
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let key = rustls_pemfile::private_key(&mut key.as_slice())
            .unwrap()
            .unwrap();
        let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(certificates, key)
        .unwrap();
        tls.alpn_protocols = vec![b"h2".to_vec()];
        tls.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
        tls.send_tls13_tickets = 0;
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
        let (send, receive) = tokio::sync::mpsc::channel(8);
        let handshakes = Arc::new(Mutex::new(
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(root.join("handshakes.jsonl"))
                .unwrap(),
        ));
        let peer_root = root.clone();
        let peer_address = address;
        let digest = format!("{:x}", Sha256::digest(&certificate));
        tokio::spawn(async move {
            loop {
                let (connection, address) = listener.accept().await.unwrap();
                let acceptor = acceptor.clone();
                let send = send.clone();
                let records = handshakes.clone();
                let root = peer_root.clone();
                let digest = digest.clone();
                tokio::spawn(async move {
                    let result =
                        tokio::time::timeout(Duration::from_secs(3), acceptor.accept(connection))
                            .await;
                    let outcome = match &result {
                        Ok(Ok(_)) => "accepted",
                        Ok(Err(_)) => "rejected",
                        Err(_) => "timeout",
                    };
                    let record = json!({
                        "stage": fs::read_to_string(root.join("stage")).unwrap(),
                        "peer": address.to_string(),
                        "server": peer_address.to_string(),
                        "certificate_sha256": digest,
                        "outcome": outcome,
                    });
                    writeln!(records.lock().unwrap(), "{record}").unwrap();
                    if let Ok(Ok(connection)) = result {
                        let _ = send.send(Ok::<_, std::io::Error>(connection)).await;
                    }
                });
            }
        });
        fs::write(root.join("peer.ready"), address.to_string()).unwrap();
        Server::builder()
            .add_service(GatewayControlServer::new(peer))
            .serve_with_incoming(ReceiverStream::new(receive))
            .await
            .unwrap();
    });
}
