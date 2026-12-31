use hiroute_control_protocol::snapshots::{HMAC_KEY_BYTES, validate_hmac_key_material};
use hiroute_control_protocol::v1::gateway_control_client::GatewayControlClient;
use hiroute_control_protocol::v1::gateway_control_server::{GatewayControl, GatewayControlServer};
use hiroute_control_protocol::v1::{
    BundleManifest, BundleVersion, CredentialLease, DecisionSourceCredentials, DeletionCursor,
    DeletionPage, DurableWatermark, HmacKey, InstanceIdentity, ReportUsageBatchRequest,
    ReportUsageBatchResponse, SnapshotComponent, SyncConfigRequest, SyncConfigResponse,
    UsageRecord, UsageStream, Validity, sync_config_response,
};
use prost::Message;
use tokio::sync::oneshot;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::{Request, Response, Status};

fn instance(process_epoch: &str) -> InstanceIdentity {
    InstanceIdentity {
        node_id: "a".repeat(64),
        process_epoch: process_epoch.into(),
    }
}

fn version() -> BundleVersion {
    BundleVersion {
        workspace_id: "sample-workspace".into(),
        control_epoch: "sample-control-epoch".into(),
        bundle_revision: 1,
        bundle_sha256: b"00000000000000000000000000000000".to_vec(),
    }
}

fn validity(expires_at_unix_ms: u64) -> Validity {
    Validity {
        issued_at_unix_ms: 1_800_000_000_000,
        expires_at_unix_ms,
    }
}

fn component(schema_version: &str) -> SnapshotComponent {
    SnapshotComponent {
        schema_version: schema_version.into(),
        payload: b"{}".to_vec(),
        ..Default::default()
    }
}

fn sync_request() -> SyncConfigRequest {
    SyncConfigRequest {
        instance: Some(instance("00000000000000000000000000000001")),
        workspace_id: "sample-workspace".into(),
        ..Default::default()
    }
}

fn sync_response() -> SyncConfigResponse {
    let cursor = DeletionCursor {
        control_epoch: "sample-control-epoch".into(),
        sequence: 0,
    };
    SyncConfigResponse {
        target_version: Some(version()),
        configuration: Some(sync_config_response::Configuration::FullBundle(
            BundleManifest {
                version: Some(version()),
                validity: Some(validity(1_800_000_060_000)),
                publication: Some(component("wire-sample/publication")),
                pricing: Some(component("wire-sample/pricing")),
                native_network: Some(component("wire-sample/network")),
                credentials: vec![CredentialLease {
                    credential_ref: "sample-credential".into(),
                    key_id: "sample-key".into(),
                    generation: 1,
                    authorization_header: "authorization".into(),
                    authorization_value: b"Bearer SYNTHETIC-NO-ACCESS".to_vec(),
                    validity: Some(validity(1_800_000_030_000)),
                }],
                write_hmac_key: Some(HmacKey {
                    key_epoch: 1,
                    key: b"0123456789abcdef0123456789abcdef".to_vec(),
                    validity: Some(validity(1_800_000_060_000)),
                }),
                decision_source_credentials: vec![DecisionSourceCredentials {
                    source_id: "sample-source".into(),
                    source_lineage_digest:
                        "sha256:658597935154f9327d06d4317d20e26cf76a51a3b5b091ecaa20c77aa624e200"
                            .into(),
                    credential_refs: vec!["sample-credential".into()],
                }],
                ..Default::default()
            },
        )),
        deletions: Some(DeletionPage {
            after: Some(cursor.clone()),
            next: Some(cursor),
            reset_required: true,
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn report_request() -> ReportUsageBatchRequest {
    ReportUsageBatchRequest {
        instance: Some(instance("00000000000000000000000000000002")),
        control_epoch: "sample-control-epoch".into(),
        batch_id: "sample-batch-1".into(),
        records: vec![UsageRecord {
            producer_epoch: "sample-old-process-epoch".into(),
            stream: UsageStream::ExecutionFact.into(),
            sequence: 1,
            event_id: "sample-event-1".into(),
            request_id: "sample-request-1".into(),
            bundle_version: Some(version()),
            envelope_schema: "wire-sample/execution-fact".into(),
            envelope: b"{}".to_vec(),
            ..Default::default()
        }],
    }
}

fn report_response() -> ReportUsageBatchResponse {
    ReportUsageBatchResponse {
        control_epoch: "sample-control-epoch".into(),
        batch_id: "sample-batch-1".into(),
        committed: vec![DurableWatermark {
            producer_epoch: "sample-old-process-epoch".into(),
            stream: UsageStream::ExecutionFact.into(),
            through_sequence: 1,
        }],
    }
}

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
        assert!(request.into_inner() == sync_request());
        Ok(Response::new(sync_response()))
    }

    async fn report_usage_batch(
        &self,
        request: Request<ReportUsageBatchRequest>,
    ) -> Result<Response<ReportUsageBatchResponse>, Status> {
        assert!(request.into_inner() == report_request());
        Ok(Response::new(report_response()))
    }
}

#[tokio::test]
async fn generated_client_and_server_exchange_both_rpc_messages() {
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
        .sync_config(sync_request())
        .await
        .unwrap()
        .into_inner();
    assert!(sync == sync_response());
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
        .report_usage_batch(report_request())
        .await
        .unwrap()
        .into_inner();
    assert!(report == report_response());
    shutdown.send(()).unwrap();
    server.await.unwrap();
}

#[test]
fn retired_identity_tags_cannot_claim_a_node() {
    // Legacy fields 1–4 are never interpreted as a node identifier.
    let legacy = [
        10, 1, b'n', 18, 1, b's', 26, 1, b'p', 34, 1, b'u', 42, 1, b'e',
    ];
    let decoded = InstanceIdentity::decode(&legacy[..]).unwrap();
    assert!(decoded.node_id.is_empty());
    assert_eq!(decoded.process_epoch, "e");
    let node = instance("fresh");
    assert!(InstanceIdentity::decode(node.encode_to_vec().as_slice()).unwrap() == node);
}
