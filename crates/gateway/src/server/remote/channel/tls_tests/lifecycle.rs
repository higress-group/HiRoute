use super::*;

use base64::Engine;
use hiroute_control_protocol::v1::{DeletionCursor, DeletionPage};
use hiroute_domain::WorkspaceId;
use pingora_core::services::background::BackgroundService;
use tokio::sync::watch;

use crate::server::core_runtime::observation::{
    ObservationFeedbackIdentityV1,
    wal::{Tier1Wal, WalBundleVersion, WalRecord},
};
use crate::server::remote::RemoteSyncOptions;
use crate::server::{GatewayLaunchIdentity, GatewayLauncher};

#[tokio::test]
async fn assembled_management_services_report_recovered_wal_and_stop_together() {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let mut response = fixture::full_response(1, now, 120_000, None);
    let version = response.target_version.clone().unwrap();
    response.deletions = Some(DeletionPage {
        after: None,
        next: Some(DeletionCursor {
            control_epoch: version.control_epoch.clone(),
            sequence: 0,
        }),
        barriers: Vec::new(),
        has_more: false,
        reset_required: false,
    });
    let root = CertificateAuthority::new();
    let connection = connect(&root.pem(), &root.leaf("management.ns.svc"), response)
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
    *connection.expected_token.lock().unwrap() = Some("Bearer projected-v1".into());

    // A retained segment exercises the production recovery reader without
    // requiring a listener or reaching across the producer's private API.
    let wal_root = directory.0.join("wal");
    hiroute_platform::private_fs::prepare_storage_directory(&wal_root).unwrap();
    let row = retained_record(&version);
    let envelope = row.envelope().unwrap();
    let bytes = serde_json::to_vec(&serde_json::json!({
        "schema_version": "hiroute.gateway.tier1-wal/v1",
        "records": [row],
    }))
    .unwrap();
    let segment = wal_root.join(format!(
        "segment-00000000000000000001-{:x}.wal",
        Sha256::digest(&bytes)
    ));
    hiroute_platform::durable::write_private_atomic(&segment, &bytes).unwrap();
    let wal = Tier1Wal::open(&wal_root).unwrap();
    let instance = InstanceIdentity {
        namespace: "default".into(),
        service_account: "gateway".into(),
        pod_name: "gateway-0".into(),
        pod_uid: "pod-uid".into(),
        process_epoch: "caller-epoch-must-be-replaced".into(),
    };
    let launcher = GatewayLauncher::standalone_control_plane(
        "127.0.0.1:0".parse().unwrap(),
        GatewayLaunchIdentity::default(),
        Some(RemoteSyncOptions {
            channel: management,
            workspace: WorkspaceId::default(),
            instance: instance.clone(),
            interval: Duration::from_secs(30),
        }),
        Some(wal.clone()),
        None,
        None,
    )
    .unwrap();
    let (sync, usage) = launcher.control_sync.unwrap();
    let (shutdown, stopped) = watch::channel(false);
    let usage_stop = stopped.clone();
    let usage_task = tokio::spawn(async move { usage.start(usage_stop).await });
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert!(connection.reports.lock().unwrap().is_empty());
    let sync_task = tokio::spawn(async move { sync.start(stopped).await });
    tokio::time::timeout(Duration::from_secs(5), async {
        while connection.reports.lock().unwrap().is_empty() || segment.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("assembled background tasks did not report and reclaim retained WAL");
    {
        let syncs = connection.sync_requests.lock().unwrap();
        let reports = connection.reports.lock().unwrap();
        assert_eq!(syncs.len(), 1);
        assert_eq!(reports.len(), 1);
        let sync_identity = syncs[0].instance.as_ref().unwrap();
        let report = &reports[0];
        assert!(report.instance.as_ref() == Some(sync_identity));
        assert_ne!(sync_identity.process_epoch, instance.process_epoch);
        assert!(!sync_identity.process_epoch.is_empty());
        assert_eq!(report.control_epoch, version.control_epoch);
        assert_eq!(report.records.len(), 1);
        assert_eq!(report.records[0].envelope, envelope);
        assert_eq!(report.records[0].event_id, "retained-event");
        assert!(report.records[0].bundle_version.as_ref() == Some(&version));
    }
    assert_eq!(connection.connections.load(Ordering::SeqCst), 1);
    // Wait for the reporter's reclamation lock before stopping, so the durable
    // directory barriers finish before the temporary volume is removed.
    wal.visit_pending(|records| {
        assert!(records.is_empty());
        Ok(())
    })
    .unwrap();
    shutdown.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        sync_task.await.unwrap();
        usage_task.await.unwrap();
    })
    .await
    .expect("management background tasks did not stop with listener shutdown");
    println!(
        "{}",
        serde_json::json!({
            "event": "memory_tls_assembled_management_lifecycle",
            "connections": 1,
            "synced_before_reporting": true,
            "shared_process_identity": true,
            "retained_envelope_preserved": true,
            "acknowledged_segment_reclaimed": true,
            "shutdown_completed": true,
        })
    );
}

fn retained_record(version: &BundleVersion) -> WalRecord {
    let envelope = serde_json::to_vec(&serde_json::json!({
        "schema_version": hiroute_domain::NATIVE_CONTINUATION_SCHEMA_V1,
        "workspace_id": version.workspace_id,
        "request_id": "retained-request",
        "current_session_id": "session-1", "ids": ["session-1"], "complete": false,
        "proof_observation": null, "current_state": null, "invalid_edges": null,
        "ingress_at_ms": 1000,
        "producer_id": "retained-producer", "producer_epoch": "retained-producer-epoch",
        "stream_id": "retained-stream", "sequence": 1, "event_id": "retained-event",
    }))
    .unwrap();
    WalRecord {
        identity: ObservationFeedbackIdentityV1 {
            channel: "native_continuation".into(),
            producer_id: "retained-producer".into(),
            producer_epoch: "retained-producer-epoch".into(),
            stream_id: "retained-stream".into(),
        },
        sequence: 1,
        event_id: "retained-event".into(),
        request_id: Some("retained-request".into()),
        bundle_version: Some(WalBundleVersion::from(version)),
        envelope_schema: hiroute_domain::NATIVE_CONTINUATION_SCHEMA_V1.into(),
        envelope_sha256: format!("{:x}", Sha256::digest(&envelope)),
        envelope_base64: base64::engine::general_purpose::STANDARD.encode(envelope),
        gap: false,
    }
}
