use super::*;

use std::future::{Ready, ready};
use std::io;
use std::task::{Context, Poll};

use hiroute_control_protocol::v1::gateway_control_server::{GatewayControl, GatewayControlServer};
use hiroute_control_protocol::v1::{
    BundleManifest, ReportUsageBatchRequest, ReportUsageBatchResponse, SnapshotComponent,
    SyncConfigRequest, SyncConfigResponse, sync_config_response::Configuration,
};
use hyper_util::rt::TokioIo;
use tokio::io::DuplexStream;
use tokio_stream::StreamExt;
use tonic::codegen::Service;
use tonic::transport::Server;
use tonic::{Code, Response, Status};

const ROOT: &[u8] = include_bytes!("fixtures/root.pem");
const OTHER_ROOT: &[u8] = include_bytes!("fixtures/other-root.pem");

struct BundlePeer(usize);

#[tonic::async_trait]
impl GatewayControl for BundlePeer {
    async fn sync_config(
        &self,
        _: Request<SyncConfigRequest>,
    ) -> Result<Response<SyncConfigResponse>, Status> {
        Ok(Response::new(SyncConfigResponse {
            configuration: Some(Configuration::FullBundle(BundleManifest {
                publication: Some(SnapshotComponent {
                    payload: vec![b'x'; self.0],
                    ..Default::default()
                }),
                ..Default::default()
            })),
            ..Default::default()
        }))
    }

    async fn report_usage_batch(
        &self,
        _: Request<ReportUsageBatchRequest>,
    ) -> Result<Response<ReportUsageBatchResponse>, Status> {
        Err(Status::unimplemented("fixture serves only SyncConfig"))
    }
}

struct MemoryConnector(Option<DuplexStream>);

impl Service<http::Uri> for MemoryConnector {
    type Response = TokioIo<DuplexStream>;
    type Error = io::Error;
    type Future = Ready<Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, _: http::Uri) -> Self::Future {
        ready(
            self.0
                .take()
                .map(TokioIo::new)
                .ok_or_else(|| io::Error::other("memory connection already used")),
        )
    }
}

async fn sync_response(payload_bytes: usize) -> Result<SyncConfigResponse, Status> {
    let (client, server) = tokio::io::duplex(64 * 1024);
    let incoming = tokio_stream::once(Ok::<_, io::Error>(server)).chain(tokio_stream::pending());
    let server = tokio::spawn(
        Server::builder()
            .add_service(GatewayControlServer::new(BundlePeer(payload_bytes)))
            .serve_with_incoming(incoming),
    );
    let deadline = Duration::from_secs(15);
    let channel = Endpoint::from_static("http://management.test")
        .connect_timeout(deadline)
        .connect_with_connector(MemoryConnector(Some(client)))
        .await
        .unwrap();
    let mut client = control_client(channel);
    let response =
        tokio::time::timeout(deadline, client.sync_config(SyncConfigRequest::default())).await;
    server.abort();
    response
        .expect("SyncConfig response timed out")
        .map(Response::into_inner)
}

#[tokio::test]
async fn accepts_sync_response_above_tonics_default_decode_limit() {
    const PAYLOAD_BYTES: usize = 5 * 1024 * 1024;
    let response = sync_response(PAYLOAD_BYTES).await.unwrap();
    let Some(Configuration::FullBundle(bundle)) = response.configuration else {
        panic!("expected a full bundle");
    };
    let payload = bundle.publication.unwrap().payload;
    assert_eq!(payload.len(), PAYLOAD_BYTES);
    assert!(payload.iter().all(|&byte| byte == b'x'));
}

#[tokio::test]
async fn rejects_sync_response_above_gateway_decode_limit() {
    // The protobuf envelope puts this response over the per-message limit.
    let Err(status) = sync_response(MAX_CONTROL_RESPONSE_BYTES).await else {
        panic!("oversized response decoded successfully");
    };
    assert_eq!(status.code(), Code::OutOfRange);
    assert!(
        status
            .message()
            .contains("decoded message length too large")
    );
}

#[test]
fn checks_every_root_and_rejects_an_empty_or_damaged_trust_bundle() {
    validate_ca_bundle(ROOT).unwrap();
    let mut both = ROOT.to_vec();
    both.extend_from_slice(OTHER_ROOT);
    validate_ca_bundle(&both).unwrap();
    both.extend_from_slice(b"\n-----BEGIN CERTIFICATE-----\ninvalid\n");
    assert!(validate_ca_bundle(&both).is_err());
    assert!(validate_ca_bundle(b"").is_err());
    assert!(validate_ca_bundle(b"not a certificate").is_err());
    assert!(
        validate_ca_bundle(b"-----BEGIN CERTIFICATE-----\nYWJj\n-----END CERTIFICATE-----")
            .is_err()
    );
}

#[test]
fn rejects_zero_deadlines() {
    assert!(
        ManagementChannel::new(
            "https://localhost".parse().unwrap(),
            "ca.pem".into(),
            "join.token".into(),
            Duration::ZERO
        )
        .is_err()
    );
}
