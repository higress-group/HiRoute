//! Receive-path regression with an owned native PG fixture and a real published bundle.
use super::{MIB, common, legacy_upload, reader};
use base64::{Engine, engine::general_purpose::STANDARD};
use hiroute_application::prices::PriceSnapshot;
use hiroute_control_protocol::{
    bundles::manifest_sha256,
    snapshots::{NATIVE_NETWORK_SNAPSHOT_SCHEMA_V1, NativeNetworkComponentV1, PricingSnapshotV1},
    tier2::v1::{CompactWireBodyV1, CompactWireCaptureV1},
    upstream_capture::{UpstreamCaptureLimits, encode_compact_upload},
    v1,
};
use hiroute_domain::*;
use hiroute_management_storage::{
    PgPool,
    observation_query::{PgObservationStore, upstream_wire::PgUpstreamWireStore},
    snapshot::{PgGatewaySnapshots, SnapshotProtectionKey},
};
use hiroute_observation::DigestAuthority;
use prost::Message;
use sha2::{Digest, Sha256};
use std::{
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

fn commit_initial_configuration(
    repository: &hiroute_management_storage::repository::PgControlRepository,
    key: &str,
    source_id: &str,
) {
    let workspace = repository.workspace();
    let mut configuration = common::operation(workspace, key, 0, None, common::source(source_id));
    let authorization = common::authorize(repository, &configuration, key);
    assert!(matches!(
        repository
            .begin_operation(&configuration, &authorization)
            .unwrap(),
        BeginOperationOutcome::Created
    ));
    let effect = repository
        .apply_control(
            &configuration.operation_id,
            workspace,
            0,
            configuration.plan.control(),
        )
        .unwrap();
    repository.activate_control(&effect).unwrap();
    common::terminal(repository, &mut configuration, OperationState::Succeeded);
    assert_eq!(repository.current_revisions(workspace).unwrap().target, 1);
}

fn publication(workspace: &WorkspaceId, revision: u64) -> PublicationRecordV1 {
    PublicationRecordV1::from_publication(
        workspace.clone(),
        &GatewayPublicationV1::new(
            workspace.clone(),
            GatewayPublicationRevision::new(revision).unwrap(),
            AliasRegistryV1::default(),
            vec![],
        )
        .unwrap(),
    )
    .unwrap()
}

fn publish(store: &PgGatewaySnapshots, now: u64) -> v1::BundleVersion {
    let context = store.current_context().unwrap();
    let workspace = store.workspace();
    let payload =
        serde_json::to_vec(context.publication.gateway_snapshot().unwrap().as_ref()).unwrap();
    let prices = PriceSnapshot::build(context.stamp.configuration.target, vec![], vec![]).unwrap();
    let mut manifest = v1::BundleManifest {
        upstream_capture_limits: context.stamp.upstream_capture_limits.to_wire(),
        version: Some(v1::BundleVersion {
            workspace_id: workspace.to_string(),
            control_epoch: context.stamp.control_epoch.clone(),
            bundle_revision: context.stamp.active_bundle_revision.unwrap_or(0) + 1,
            bundle_sha256: vec![],
        }),
        validity: Some(v1::Validity {
            issued_at_unix_ms: now,
            expires_at_unix_ms: now + 1000,
        }),
        publication: Some(v1::SnapshotComponent {
            schema_version: GATEWAY_SNAPSHOT_SCHEMA_V3.into(),
            sha256: Sha256::digest(&payload).to_vec(),
            payload,
        }),
        pricing: Some(
            PricingSnapshotV1::from_snapshot(workspace.clone(), &prices)
                .unwrap()
                .encode()
                .unwrap(),
        ),
        native_network: Some(
            NativeNetworkComponentV1 {
                schema_version: NATIVE_NETWORK_SNAPSHOT_SCHEMA_V1.into(),
                workspace_id: workspace.clone(),
                sources: vec![],
            }
            .encode()
            .unwrap(),
        ),
        write_hmac_key: Some(v1::HmacKey {
            key_epoch: context.stamp.key_epoch,
            key: store
                .hmac_material(context.stamp.key_epoch)
                .unwrap()
                .expose()
                .to_vec(),
            validity: Some(v1::Validity {
                issued_at_unix_ms: now,
                expires_at_unix_ms: now + 100_000,
            }),
        }),
        managed_content_capture_enabled: context.stamp.content_capture_enabled.then_some(true),
        managed_upstream_capture_enabled: context.stamp.upstream_capture_enabled.then_some(true),
        ..Default::default()
    };
    manifest.version.as_mut().unwrap().bundle_sha256 = manifest_sha256(&manifest).to_vec();
    store.publish_bundle(&context.stamp, &manifest).unwrap()
}

fn request(workspace: &WorkspaceId, process: &str) -> v1::SyncConfigRequest {
    v1::SyncConfigRequest {
        workspace_id: workspace.to_string(),
        instance: Some(v1::InstanceIdentity {
            namespace: "gateway-system".into(),
            service_account: "gateway".into(),
            pod_name: "gateway-0".into(),
            pod_uid: "pod-uid".into(),
            process_epoch: process.into(),
        }),
        ..Default::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an exclusive owned native PostgreSQL fixture"]
async fn upstream_wire_receive_compresses_replays_reads_and_accounts_rejected_stored_bytes() {
    let fixture = common::Fixture::load_native();
    fixture.control("start");
    let migrate = PgPool::open(fixture.config("migrate")).await.unwrap();
    migrate
        .bootstrap_gateway_sync("hiroute_runtime")
        .await
        .unwrap();
    migrate.install_tier1_schema().await.unwrap();
    migrate.install_observation_query_schema().await.unwrap();
    let workspace = common::workspace();
    let repository = fixture.repository(workspace.clone());
    let snapshots = PgGatewaySnapshots::open(
        repository.clone(),
        SnapshotProtectionKey::new(ProtectedSecret::new(vec![79; 32]).unwrap()).unwrap(),
    )
    .unwrap();
    let epoch = snapshots.initialize_workspace().unwrap();
    commit_initial_configuration(&repository, "receive-configuration", "receive-source");
    let active = publication(&workspace, 1);
    repository.prepare_publication(&active, None).unwrap();
    repository
        .mark_publication_active(&workspace, active.publication_revision, &active.digest)
        .unwrap();
    let limits = UpstreamCaptureLimits::new(768, 1024).unwrap();
    repository
        .set_upstream_capture_policy_with_limits(0, true, Some(limits))
        .unwrap();
    let now = i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    let source = publish(&snapshots, now as u64);
    let sync = request(&workspace, "wire-receive-process");
    snapshots
        .sync_reply(&sync, "pod-uid", now as u64, 2000, 2)
        .unwrap();
    let instance = sync.instance.unwrap();
    let receiver = PgUpstreamWireStore::new(snapshots.clone()).unwrap();
    let pool = PgPool::open(fixture.config("runtime")).await.unwrap();
    let store = PgObservationStore::from_pool(
        pool.clone(),
        epoch.clone(),
        Arc::new(DigestAuthority::new([73; 32])),
    )
    .unwrap();
    let reader = reader(&workspace, now);
    let owner = ObservationPrincipalV1::local_user(workspace.clone());
    store
        .set_capture_storage_policy(&reader, &owner, 0, MIB, 7, now)
        .unwrap();
    let id = LogicalRequestId::parse("wire-receive-target").unwrap();
    let upload = legacy_upload(id.as_str(), &vec![255; MIB as usize / 4]);
    let upload_digest = CanonicalDigest::of_bytes(&upload);
    let origin = v1::UsageRecord {
        request_id: id.to_string(),
        bundle_version: Some(source.clone()),
        ..Default::default()
    };
    // Seed committed origin and matching Attempt prerequisites. The write under
    // test goes through the production receiver and all its admission fences.
    let db = pool.get().await.unwrap();
    let stream: i64 = db.query_one(
        "INSERT INTO tier1_stream(workspace,control_epoch,producer_epoch,stream,through_sequence) VALUES($1,$2,'wire-receive-origin',1,1) RETURNING id",
        &[&workspace.as_str(), &epoch],
    ).await.unwrap().get(0);
    db.execute(
        "INSERT INTO tier1_event(stream_id,sequence,event_id,request_id,record) VALUES($1,1,'wire-receive-origin',$2,$3)",
        &[&stream, &id.as_str(), &origin.encode_to_vec()],
    ).await.unwrap();
    let facts = serde_json::json!([
        {"fact": {"kind":"attempt_started", "ordinal":1, "profile_digest":"test-profile", "upstream_protocol":"responses"}},
        {"fact": {"kind":"attempt_started", "ordinal":2, "profile_digest":"test-profile", "upstream_protocol":"responses"}},
        {"fact": {"kind":"attempt_started", "ordinal":3, "profile_digest":"test-profile", "upstream_protocol":"responses"}},
        {"fact": {"kind":"attempt_started", "ordinal":4, "profile_digest":"test-profile", "upstream_protocol":"responses"}}
    ]).to_string();
    db.execute(
        "INSERT INTO observation_query_request(workspace,control_epoch,request_id,session_id,turn_id,facts_completeness,started_at_ms,updated_at_ms,summary,timeline_facts) VALUES($1,$2,$3,'wire-receive-session','wire-receive-turn','complete',$4,$4,'{}',$5)",
        &[&workspace.as_str(), &epoch, &id.as_str(), &now, &facts],
    ).await.unwrap();
    let deadline = || Instant::now() + Duration::from_secs(5);
    let authorize = |record: &v1::UsageRecord| record.request_id == id.as_str();
    assert!(
        !receiver
            .receive(
                &instance,
                &source,
                "wire-receive-capture",
                &upload,
                deadline(),
                &authorize
            )
            .await
            .unwrap()
    );
    let row = db.query_one(
        "SELECT body,digest FROM observation_upstream_wire WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND attempt_ordinal=1",
        &[&workspace.as_str(), &epoch, &id.as_str()],
    ).await.unwrap();
    let stored: Vec<u8> = row.get(0);
    assert!(
        stored.starts_with(b"\x89HRW\x01"),
        "new receive must store the binary format"
    );
    assert!(stored.len() < upload.len());
    assert_eq!(row.get::<_, String>(1), upload_digest.as_str());
    assert_ne!(CanonicalDigest::of_bytes(&stored), upload_digest);
    assert!(
        receiver
            .receive(
                &instance,
                &source,
                "wire-receive-capture",
                &upload,
                deadline(),
                &authorize
            )
            .await
            .unwrap()
    );
    let page = store
        .upstream_wire_captures(&reader, &id, None, 1, now)
        .unwrap();
    assert_eq!(page.attempts.len(), 1);
    assert_eq!(page.attempts[0].capture_id, "wire-receive-capture");
    assert_eq!(
        page.attempts[0].payload,
        serde_json::from_slice::<serde_json::Value>(&upload).unwrap()
    );
    assert_eq!(
        store
            .capture_storage_status(&reader, now)
            .unwrap()
            .retained_bytes,
        stored.len() as u64
    );

    // Change the live limits while the source bundle and origin are still
    // retained. The old request keeps its two original limits.
    repository
        .set_upstream_capture_policy_with_limits(1, true, Some(UpstreamCaptureLimits::default()))
        .unwrap();
    publish(&snapshots, now as u64);
    let wide_upload = |ordinal, request_len: usize| {
        encode_compact_upload(CompactWireCaptureV1 {
            request_id: id.to_string(),
            attempt_ordinal: ordinal,
            upstream_protocol: "responses".into(),
            profile_digest: "test-profile".into(),
            streaming: true,
            request: Some(CompactWireBodyV1 {
                bytes: vec![0xff; request_len],
                observed_bytes: request_len as u64,
                complete: true,
                truncated: false,
            }),
            response: Some(CompactWireBodyV1 {
                bytes: vec![0x80; limits.response_bytes()],
                observed_bytes: limits.response_bytes() as u64 + 1,
                complete: true,
                truncated: true,
            }),
            response_status: Some(200),
        })
    };
    let too_large = wide_upload(2, limits.request_bytes() + 1);
    assert!(matches!(
        receiver
            .receive(
                &instance,
                &source,
                "wire-receive-wide",
                &too_large,
                deadline(),
                &authorize
            )
            .await,
        Err(ObservationQueryError::InvalidQuery)
    ));
    let large = wide_upload(2, 500 * 1024);
    assert!(
        !receiver
            .receive(
                &instance,
                &source,
                "wire-receive-wide",
                &large,
                deadline(),
                &authorize
            )
            .await
            .unwrap()
    );
    assert!(
        receiver
            .receive(
                &instance,
                &source,
                "wire-receive-wide",
                &large,
                deadline(),
                &authorize
            )
            .await
            .unwrap()
    );
    let wide_body: Vec<u8> = db.query_one(
        "SELECT body FROM observation_upstream_wire WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND attempt_ordinal=2",
        &[&workspace.as_str(), &epoch, &id.as_str()],
    ).await.unwrap().get(0);
    assert!(wide_body.starts_with(b"\x89HRW\x02"));
    let json = store
        .upstream_wire_captures_json(&reader, &id, Some(1), 1, now, true)
        .unwrap();
    let view: serde_json::Value = serde_json::from_slice(&json).unwrap();
    let payload = &view["attempts"][0]["payload"];
    assert_eq!(
        STANDARD
            .decode(payload["request"]["bytes_base64"].as_str().unwrap())
            .unwrap(),
        vec![255; 500 * 1024]
    );
    assert_eq!(
        STANDARD
            .decode(payload["response"]["bytes_base64"].as_str().unwrap())
            .unwrap(),
        vec![128; 1024 * 1024]
    );
    assert_eq!(payload["response"]["observed_bytes"], "1048577");
    assert_eq!(payload["response"]["truncated"], true);
    assert_eq!(payload["response"]["complete"], true);
    assert_eq!(
        store
            .capture_storage_status(&reader, now)
            .unwrap()
            .retained_bytes,
        (stored.len() + wide_body.len()) as u64
    );

    let third = wide_upload(3, 500 * 1024);
    assert!(
        !receiver
            .receive(
                &instance,
                &source,
                "wire-receive-wide-next",
                &third,
                deadline(),
                &authorize
            )
            .await
            .unwrap()
    );
    let read_page = |after| {
        let bytes = store
            .upstream_wire_captures_json(&reader, &id, after, 4, now, true)
            .unwrap();
        serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
    };
    let page = read_page(None);
    assert_eq!(page["attempts"].as_array().unwrap().len(), 2);
    assert_eq!(page["next_after_attempt"], 2);
    let page = read_page(Some(2));
    assert_eq!(page["attempts"].as_array().unwrap().len(), 1);
    assert_eq!(page["attempts"][0]["attempt_ordinal"], 3);
    assert_eq!(page["next_after_attempt"], serde_json::Value::Null);

    db.execute(
        "DELETE FROM observation_upstream_wire WHERE workspace=$1 AND control_epoch=$2",
        &[&workspace.as_str(), &epoch],
    )
    .await
    .unwrap();
    // Place retained usage at its configured limit to force this same encoded
    // capture down the rejection path without a large filler upload.
    db.execute("UPDATE observation_tier2_usage SET retained_bytes=capacity_bytes WHERE workspace=$1 AND control_epoch=$2", &[&workspace.as_str(), &epoch]).await.unwrap();
    assert!(matches!(
        receiver
            .receive(
                &instance,
                &source,
                "wire-receive-capture",
                &upload,
                deadline(),
                &authorize
            )
            .await,
        Err(ObservationQueryError::ScopeTooLarge)
    ));
    let usage = db.query_one("SELECT rejected_captures,last_rejected_bytes,retained_bytes FROM observation_tier2_usage WHERE workspace=$1 AND control_epoch=$2", &[&workspace.as_str(), &epoch]).await.unwrap();
    assert_eq!(usage.get::<_, i64>(0), 1);
    assert_eq!(usage.get::<_, i64>(1), stored.len() as i64);
    assert_eq!(usage.get::<_, i64>(2), MIB as i64);
    let count: i64 = db.query_one("SELECT count(*) FROM observation_upstream_wire WHERE workspace=$1 AND control_epoch=$2", &[&workspace.as_str(), &epoch]).await.unwrap().get(0);
    assert_eq!(count, 0, "rejection must roll back the capture insert");

    // Restore the real counter before attempting a capture too large for an empty store.
    db.execute(
        "UPDATE observation_tier2_usage SET retained_bytes=0 WHERE workspace=$1 AND control_epoch=$2",
        &[&workspace.as_str(), &epoch],
    ).await.unwrap();

    // Distinct digest blocks keep the stored payload above 1 MiB after compression.
    let bytes: Vec<u8> = (0..(MIB as u32 + 64 * 1024) / 32)
        .flat_map(|block| Sha256::digest(block.to_le_bytes()))
        .collect();
    let (response, request) = bytes.split_at(MIB as usize);
    let body = |bytes: &[u8]| {
        Some(CompactWireBodyV1 {
            bytes: bytes.to_vec(),
            observed_bytes: bytes.len() as u64,
            complete: true,
            truncated: false,
        })
    };
    let oversized = encode_compact_upload(CompactWireCaptureV1 {
        request_id: id.to_string(),
        attempt_ordinal: 4,
        upstream_protocol: "responses".into(),
        profile_digest: "test-profile".into(),
        streaming: true,
        request: body(request),
        response: body(response),
        response_status: Some(200),
    });
    assert!(matches!(
        receiver
            .receive(
                &instance,
                &source,
                "wire-receive-oversized",
                &oversized,
                deadline(),
                &authorize
            )
            .await,
        Err(ObservationQueryError::ScopeTooLarge)
    ));
    let rejected = store.capture_storage_status(&reader, now).unwrap();
    assert_eq!(rejected.capacity_bytes, MIB);
    assert_eq!(rejected.retained_bytes, 0);
    assert_eq!(rejected.rejected_captures, 2);
    assert!(rejected.last_rejected_at_ms.is_some());
    assert!((MIB + 1..2 * MIB).contains(&rejected.last_rejected_bytes.unwrap()));
    assert_eq!(
        serde_json::to_value(rejected.capacity_state).unwrap(),
        "available"
    );

    assert!(
        !receiver
            .receive(
                &instance,
                &source,
                "wire-receive-capture",
                &upload,
                deadline(),
                &authorize,
            )
            .await
            .unwrap()
    );
    let admitted = store.capture_storage_status(&reader, now).unwrap();
    assert_eq!(admitted.retained_bytes, stored.len() as u64);

    // Expire the captured attempt while the original request remains within its policy window.
    db.execute(
        "UPDATE observation_upstream_wire SET expires_at_ms=$3
         WHERE workspace=$1 AND control_epoch=$2",
        &[&workspace.as_str(), &epoch, &now],
    )
    .await
    .unwrap();
    assert!(matches!(
        receiver
            .receive(
                &instance,
                &source,
                "wire-receive-capture",
                &upload,
                deadline(),
                &authorize,
            )
            .await,
        Err(ObservationQueryError::StalePreview)
    ));
    let cleaned = store
        .cleanup_capture_storage(&reader, &owner, 1, now)
        .unwrap();
    assert_eq!(cleaned.retained_bytes, 0);
    assert_eq!(cleaned.last_cleanup_bytes, stored.len() as u64);
    let raised = store
        .set_capture_storage_policy(&reader, &owner, 1, 2 * MIB, 7, now)
        .unwrap();
    assert_eq!(raised.capacity_bytes, 2 * MIB);
    assert_eq!(raised.retained_bytes, 0);
    for status in [admitted, cleaned, raised] {
        assert_eq!(
            serde_json::to_value(status.capacity_state).unwrap(),
            "available"
        );
        assert_eq!(status.rejected_captures, rejected.rejected_captures);
        assert_eq!(status.last_rejected_at_ms, rejected.last_rejected_at_ms);
        assert_eq!(status.last_rejected_bytes, rejected.last_rejected_bytes);
    }
    for capture_id in ["wire-receive-capture", "wire-receive-replacement"] {
        assert!(matches!(
            receiver
                .receive(
                    &instance,
                    &source,
                    capture_id,
                    &upload,
                    deadline(),
                    &authorize
                )
                .await,
            Err(ObservationQueryError::StalePreview)
        ));
    }
}
