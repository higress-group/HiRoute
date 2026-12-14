use hiroute_control_protocol::snapshots::{HMAC_KEY_BYTES, validate_hmac_key_material};
use hiroute_control_protocol::v1::gateway_control_client::GatewayControlClient;
use hiroute_control_protocol::v1::gateway_control_server::{GatewayControl, GatewayControlServer};
use hiroute_control_protocol::v1::{
    ReportUsageBatchRequest, ReportUsageBatchResponse, SyncConfigRequest, SyncConfigResponse,
};
use prost::Message;
use tokio::sync::oneshot;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::{Request, Response, Status};

const SYNC_REQUEST: &[u8] = include_bytes!("../samples/sync-request.pb");
const SYNC_RESPONSE: &[u8] = include_bytes!("../samples/sync-response.pb");
const REPORT_REQUEST: &[u8] = include_bytes!("../samples/report-request.pb");
const REPORT_RESPONSE: &[u8] = include_bytes!("../samples/report-response.pb");

#[test]
fn upstream_capture_optional_field_preserves_absence_and_authenticates_presence() {
    use hiroute_control_protocol::{bundles::manifest_sha256, v1::BundleManifest};

    let absent = BundleManifest::default();
    assert!(absent.encode_to_vec().is_empty());
    let enabled = BundleManifest {
        managed_upstream_capture_enabled: Some(true),
        ..Default::default()
    };
    // Protobuf field 13, varint true.
    assert_eq!(enabled.encode_to_vec(), [0x68, 0x01]);
    assert_eq!(
        BundleManifest::decode(enabled.encode_to_vec().as_slice())
            .unwrap()
            .managed_upstream_capture_enabled,
        Some(true)
    );
    let explicit_off = BundleManifest {
        managed_upstream_capture_enabled: Some(false),
        ..Default::default()
    };
    assert_eq!(explicit_off.encode_to_vec(), [0x68, 0x00]);
    assert_ne!(manifest_sha256(&absent), manifest_sha256(&enabled));
    assert_ne!(manifest_sha256(&absent), manifest_sha256(&explicit_off));
    assert_ne!(manifest_sha256(&enabled), manifest_sha256(&explicit_off));
}

#[test]
fn legacy_manifest_identity_survives_the_new_frozen_limits_extension() {
    use hiroute_control_protocol::{
        bundles::manifest_sha256, upstream_capture::UpstreamCaptureLimits, v1::BundleManifest,
    };

    // The base reader recognizes only field 13 in this minimal manifest.
    #[derive(Clone, PartialEq, Message)]
    struct PreviousManifest {
        #[prost(bool, optional, tag = "13")]
        managed_upstream_capture_enabled: Option<bool>,
    }

    let extended = BundleManifest {
        managed_upstream_capture_enabled: Some(true),
        upstream_capture_limits: UpstreamCaptureLimits::new(512, 1024).unwrap().to_wire(),
        ..Default::default()
    };
    let wire = extended.encode_to_vec();
    let legacy = PreviousManifest::decode(wire.as_slice())
        .unwrap()
        .encode_to_vec();
    assert_eq!(legacy, [0x68, 0x01]);
    let old_bytes = BundleManifest::decode(legacy.as_slice()).unwrap();
    assert_eq!(manifest_sha256(&old_bytes), manifest_sha256(&extended));
    let read = BundleManifest::decode(wire.as_slice()).unwrap();
    let limits = UpstreamCaptureLimits::from_wire(read.upstream_capture_limits.as_ref()).unwrap();
    assert_eq!(limits.request_kib(), 512);
    assert_eq!(limits.response_kib(), 1024);
}

struct WirePeer;

#[tonic::async_trait]
impl GatewayControl for WirePeer {
    async fn sync_config(
        &self,
        request: Request<SyncConfigRequest>,
    ) -> Result<Response<SyncConfigResponse>, Status> {
        // Protoc produced the fixture. The generated server must preserve its wire meaning.
        assert_eq!(request.into_inner().encode_to_vec(), SYNC_REQUEST);
        Ok(Response::new(
            SyncConfigResponse::decode(SYNC_RESPONSE).unwrap(),
        ))
    }

    async fn report_usage_batch(
        &self,
        request: Request<ReportUsageBatchRequest>,
    ) -> Result<Response<ReportUsageBatchResponse>, Status> {
        assert_eq!(request.into_inner().encode_to_vec(), REPORT_REQUEST);
        Ok(Response::new(
            ReportUsageBatchResponse::decode(REPORT_RESPONSE).unwrap(),
        ))
    }
}

#[tokio::test]
async fn generated_client_and_server_exchange_both_protoc_samples() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (shutdown, stopped) = oneshot::channel();
    let server = tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(GatewayControlServer::new(WirePeer))
            .serve_with_incoming_shutdown(TcpListenerStream::new(listener), async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
    });
    let mut client = GatewayControlClient::connect(format!("http://{address}"))
        .await
        .unwrap();
    let sync = client
        .sync_config(SyncConfigRequest::decode(SYNC_REQUEST).unwrap())
        .await
        .unwrap()
        .into_inner();
    assert_eq!(sync.encode_to_vec(), SYNC_RESPONSE);
    let Some(hiroute_control_protocol::v1::sync_config_response::Configuration::FullBundle(bundle)) =
        &sync.configuration
    else {
        panic!("sample requires a complete bundle wire arm");
    };
    assert_eq!(bundle.managed_content_capture_enabled, None);
    assert_eq!(bundle.managed_upstream_capture_enabled, None);
    assert_eq!(bundle.decision_source_credentials.len(), 1);
    assert_eq!(
        bundle.decision_source_credentials[0].source_id,
        "sample-source"
    );
    assert_eq!(
        bundle.decision_source_credentials[0].credential_refs,
        ["sample-credential"]
    );
    let hmac = bundle.write_hmac_key.as_ref().unwrap();
    assert_eq!(hmac.key.len(), HMAC_KEY_BYTES);
    validate_hmac_key_material(hmac).unwrap();
    let report = client
        .report_usage_batch(ReportUsageBatchRequest::decode(REPORT_REQUEST).unwrap())
        .await
        .unwrap()
        .into_inner();
    assert_eq!(report.encode_to_vec(), REPORT_RESPONSE);
    shutdown.send(()).unwrap();
    server.await.unwrap();
}
