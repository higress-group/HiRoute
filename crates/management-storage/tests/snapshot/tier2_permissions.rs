//! The actual runtime role must announce and reach Content prerequisites while
//! retaining SELECT-only immutable bundles. This is not body/wire acceptance.
use super::*;
use hiroute_management_storage::observation_query::tier2::{
    IngestOutcome, PgTier2Store, Tier2Channel, Tier2HolderGrant, Tier2Record, Tier2TailCause,
    Tier2TailNotice,
};
use std::time::{Duration, Instant};

#[path = "tier2_capacity.rs"]
mod capacity;
#[path = "tier2_input_anchor.rs"]
mod input_anchor;

#[test]
#[ignore = "requires an exclusive owned PostgreSQL 16.16 fixture; unified lane only"]
fn runtime_role_announces_and_admits_content_without_bundle_update_privilege() {
    let fixture = Fixture::load_native();
    fixture.bootstrap();
    fixture.runtime().block_on(async {
        let migration = PgPool::open(fixture.config("migrate")).await.unwrap();
        migration
            .bootstrap_gateway_sync("hiroute_runtime")
            .await
            .unwrap();
        migration.install_tier1_schema().await.unwrap();
        migration.install_observation_query_schema().await.unwrap();
    });
    let workspace = WorkspaceId::parse("t35/runtime-permissions").unwrap();
    let repository = fixture.repository(workspace.clone());
    commit_initial_configuration(
        &repository,
        "tier2-permission-configuration",
        "tier2-permission-source",
    );
    let snapshots = PgGatewaySnapshots::open(
        repository.clone(),
        SnapshotProtectionKey::new(ProtectedSecret::new(vec![85; 32]).unwrap()).unwrap(),
    )
    .unwrap();
    let epoch = snapshots.initialize_workspace().unwrap();
    repository.set_content_capture_policy(0, true).unwrap();
    let active = publication(&workspace, 1);
    repository.prepare_publication(&active, None).unwrap();
    repository
        .mark_publication_active(&workspace, active.publication_revision, &active.digest)
        .unwrap();
    assert_eq!(
        snapshots
            .current_context()
            .unwrap()
            .stamp
            .configuration
            .target,
        1
    );
    let version = publish(&snapshots, 1000);
    let mut req = request(&workspace, "tier2-process");
    let first = snapshots
        .sync_reply(&req, "pod-uid", 1100, 2000, 2)
        .unwrap();
    req.confirmed_version = Some(version.clone());
    req.deletion_cursor = first.deletions.as_ref().and_then(|p| p.next.clone());
    req.cleared_through = req.deletion_cursor.clone();
    snapshots
        .sync_reply(&req, "pod-uid", 1200, 2000, 2)
        .unwrap();
    let instance = req.instance.unwrap();
    let grant = Tier2HolderGrant {
        authorization_id: "t35-runtime-permissions".into(),
        namespace: instance.namespace.clone(),
        service_account: instance.service_account.clone(),
        pod_name: instance.pod_name.clone(),
        pod_uid: instance.pod_uid.clone(),
        channels: vec![Tier2Channel::Lifecycle, Tier2Channel::ConversationContent],
    };
    let streams = [
        (Tier2Channel::Lifecycle, "lifecycle"),
        (Tier2Channel::ConversationContent, "content"),
    ]
    .map(|(channel, id)| Tier2TailNotice {
        channel,
        producer_id: format!("producer-{id}"),
        producer_epoch: format!("epoch-{id}"),
        stream_id: format!("stream-{id}"),
        cause: Tier2TailCause::ProducerReplaced,
    });
    let store = PgTier2Store::new_managed(snapshots.clone()).unwrap();
    let authority = snapshots.tier2_content_authority(&version).unwrap();
    fixture.runtime().block_on(async{
        let pool=PgPool::open(fixture.config("runtime")).await.unwrap();
        let db=pool.get().await.unwrap();
        let permissions=db.query_one("SELECT current_user='hiroute_runtime',has_table_privilege(current_user,'hiroute.gateway_bundle_versions','SELECT'),has_table_privilege(current_user,'hiroute.gateway_bundle_versions','UPDATE'),has_table_privilege(current_user,'hiroute.gateway_bundle_versions','DELETE')",&[]).await.unwrap();
        assert!(permissions.get::<_,bool>(0)&&permissions.get::<_,bool>(1));
        assert!(!permissions.get::<_,bool>(2)&&!permissions.get::<_,bool>(3));
        store.install_holder_grants(std::slice::from_ref(&grant)).await.unwrap();
        let grants=[Some(grant.clone()),Some(grant.clone())];
        store.announce(&instance,&version,&streams,&grants,false,Instant::now()+Duration::from_secs(5)).await.unwrap();
        let count:i64=db.query_one("SELECT count(*) FROM observation_tier2_binding WHERE workspace=$1 AND control_epoch=$2",&[&workspace.as_str(),&epoch]).await.unwrap().get(0);
        assert_eq!(count,2);
        let body=json!({"schema_version":CONVERSATION_CONTENT_SCHEMA_V2,"schema_digest":CONVERSATION_CONTENT_PORT_DIGEST_V2,
            "channel":"conversation_content","producer":{"component":"gateway-content","revision":"permission-regression","producer_id":"producer-content","producer_epoch":"epoch-content","stream_id":"stream-content"},
            "sequence":1,"event_id":"content-begin","correlation":{"workspace_id":workspace,"conversation_id":"missing-session","session_scope":"conversation","correlation_provenance":"agent_supplied","turn_id":"missing-turn","request_id":"missing-request"},
            "direction":"request_input","phase":"begin","fork_id":"input-fork","occurred_at_unix_nanos":1000000});
        let record=Tier2Record::from_gateway_payload(&serde_json::to_vec(&body).unwrap(),version.clone()).unwrap();
        let outcomes=store.receive_for_instance(&[record],&instance,&[Some(grant.clone())],Instant::now()+Duration::from_secs(5)).await.unwrap();
        assert!(matches!(outcomes.as_slice(),[IngestOutcome::Nack(nack)] if matches!(nack.detail,ObservationNackDetailV1::MissingPrerequisite{..})));
        let mut wrong=version.clone();wrong.bundle_sha256[0]^=1;
        assert!(store.announce(&instance,&wrong,&streams,&grants,false,Instant::now()+Duration::from_secs(5)).await.is_err());
        checkpoint_regression(&pool, &store, &instance, &grant, &version, &active).await;
        capacity::rejected_append_commits_prefix_and_allows_gap_and_suffix(
            &db, &store, &instance, &grant, &version, authority.digester(),
        ).await;
        input_anchor::verify(&pool, &db, &store, &instance, &grant, &version, &active, authority.digester(), fixture.config("runtime")).await;
    });
}

// Exercise the acknowledged path that the missing-prerequisite case above cannot reach.
async fn checkpoint_regression(
    pool: &PgPool,
    store: &PgTier2Store,
    instance: &v1::InstanceIdentity,
    grant: &Tier2HolderGrant,
    version: &v1::BundleVersion,
    publication: &PublicationRecordV1,
) {
    let now = u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    )
    .unwrap();
    let correlation = json!({
        "workspace_id": version.workspace_id,
        "conversation_id": "checkpoint-session", "turn_id": "checkpoint-turn",
        "request_id": "checkpoint-request", "session_scope": "conversation",
        "correlation_provenance": "agent_supplied"
    });
    commit_origin(pool, instance, version, publication, &correlation, now).await;
    verify_lifecycle_checkpoints(pool, store, instance, grant, version, &correlation, now).await;
}

async fn commit_origin(
    pool: &PgPool,
    instance: &v1::InstanceIdentity,
    version: &v1::BundleVersion,
    publication: &PublicationRecordV1,
    correlation: &serde_json::Value,
    now: u64,
) {
    let request = correlation["request_id"].as_str().unwrap();
    let producer_epoch = format!("{request}-execution-epoch");
    // A real in-flight request's first fact creates its query projection through
    // managed Tier1 admission and the strict Gateway codec, without inserting query rows.
    let wire = json!({
        "schema_version": "hiroute.observation.execution-fact-envelope/v3",
        "schema_digest": "sha256:7720d9b1e658f2f9fc27943695f8ed5210121d1bcdbc01b3746b466380f6fbd0",
        "channel": "execution_fact",
        "producer": {"component": "gateway-execution", "revision": "checkpoint-regression",
            "producer_id": "fixture-execution", "producer_epoch": producer_epoch,
            "stream_id": "fixture-execution-stream"},
        "sequence": 1, "event_id": format!("{request}-execution-event"), "correlation": correlation,
        "attempt_id": null, "authority_id": version.workspace_id, "authority_epoch": 1,
        "served_model_id": "hiroute/checkpoint", "selector_source": "trusted_model_alias",
        "agent_plan_id": null,
        "route": {"kind": "fixed", "binding_digest": CanonicalDigest::of_bytes(b"checkpoint-binding")},
        "gateway_publication_revision": publication.publication_revision.get().to_string(),
        "gateway_publication_digest": publication.digest,
        "grant_id": "checkpoint-grant", "grant_generation": 1, "ingress_protocol": "responses",
        "occurred_at_unix_nanos": now,
        "fact": {"kind": "request_input_selection", "version": 1, "evidence": "wire_observed",
            "message_ordinal": 0, "source_unverified": true},
        "loss_watermark": null, "completeness_delta": null
    });
    let envelope = serde_json::to_vec(&wire).unwrap();
    hiroute_integrations::gateway::project_execution_payload(&envelope).unwrap();
    let mut batch = v1::ReportUsageBatchRequest {
        instance: Some(instance.clone()),
        control_epoch: version.control_epoch.clone(),
        batch_id: format!("{request}-origin"),
        records: vec![v1::UsageRecord {
            producer_epoch,
            stream: v1::UsageStream::ExecutionFact as i32,
            sequence: 1,
            event_id: format!("{request}-execution-event"),
            request_id: request.into(),
            bundle_version: Some(version.clone()),
            envelope_schema: "hiroute.observation.execution-fact-envelope/v3".into(),
            envelope_sha256: Sha256::digest(&envelope).to_vec(),
            envelope,
        }],
    };
    batch.batch_id = hiroute_management_storage::tier1::content_addressed_batch_id(
        &version.workspace_id,
        &version.control_epoch,
        &batch.records,
    );
    let committed = pool
        .commit_direct_tier1_batch(&version.workspace_id, &version.control_epoch, &batch)
        .await
        .unwrap();
    assert_eq!(committed.committed.len(), 1);
    assert_eq!(committed.committed[0].through_sequence, 1);
}

async fn verify_lifecycle_checkpoints(
    pool: &PgPool,
    store: &PgTier2Store,
    instance: &v1::InstanceIdentity,
    grant: &Tier2HolderGrant,
    version: &v1::BundleVersion,
    correlation: &serde_json::Value,
    now: u64,
) {
    let db = pool.get().await.unwrap();
    let request_count: i64 = db
        .query_one(
            "SELECT count(*) FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND request_id='checkpoint-request'",
            &[&version.workspace_id, &version.control_epoch],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(request_count, 1);

    let producer = json!({
        "component": "gateway-lifecycle", "revision": "checkpoint-regression",
        "producer_id": "producer-lifecycle", "producer_epoch": "epoch-lifecycle",
        "stream_id": "stream-lifecycle"
    });
    let lifecycle = |sequence: u64| {
        json!({
            "schema_version": LIFECYCLE_FACT_SCHEMA_V2, "schema_digest": LIFECYCLE_FACT_PORT_DIGEST_V2,
            "channel": "lifecycle", "producer": producer, "sequence": sequence,
            "event_id": format!("checkpoint-lifecycle-{sequence}"), "correlation": correlation,
            "occurred_at_unix_nanos": now + sequence,
            "fact": {"kind": "request_accepted", "ingress_protocol": "responses"},
            "loss_watermark": null, "completeness_delta": null
        })
    };
    for (sequence, received, event_count) in [
        (1, "1", 1_i64),
        (1, "1", 1), // Identical replay must not increment or duplicate rows.
        (2, "9223372036854775809", 2),
    ] {
        if sequence == 2 {
            // Fixture-only numeric boundary setup on the already committed stream.
            // Only its counter is seeded; request/event/holder rows remain production-written.
            assert_eq!(db.execute(
                "UPDATE observation_tier2_stream SET received=9223372036854775808::numeric WHERE workspace=$1 AND control_epoch=$2 AND channel='lifecycle' AND producer_id='producer-lifecycle' AND producer_epoch='epoch-lifecycle' AND stream_id='stream-lifecycle'",
                &[&version.workspace_id, &version.control_epoch],
            ).await.unwrap(), 1);
        }
        let ack = receive_ack(store, instance, grant, version, &lifecycle(sequence)).await;
        assert_eq!(ack.highest_contiguous_sequence, sequence);
        assert_eq!(ack.highest_accounted_sequence, sequence);
        let state = db.query_one(
            "SELECT contiguous::text,accounted::text,received::text FROM observation_tier2_stream WHERE workspace=$1 AND control_epoch=$2 AND channel='lifecycle' AND producer_id='producer-lifecycle' AND producer_epoch='epoch-lifecycle' AND stream_id='stream-lifecycle'",
            &[&version.workspace_id, &version.control_epoch],
        ).await.unwrap();
        assert_eq!(state.get::<_, String>(0), sequence.to_string());
        assert_eq!(state.get::<_, String>(1), sequence.to_string());
        assert_eq!(state.get::<_, String>(2), received);
        let rows = db.query_one(
            "SELECT (SELECT count(*) FROM observation_tier2_receipt r JOIN observation_tier2_receipt_stream s ON s.id=r.receipt_stream_id WHERE workspace=$1 AND control_epoch=$2 AND channel='lifecycle'),(SELECT count(*) FROM observation_tier2_lifecycle WHERE workspace=$1 AND control_epoch=$2 AND request_id='checkpoint-request')",
            &[&version.workspace_id, &version.control_epoch],
        ).await.unwrap();
        assert_eq!(rows.get::<_, i64>(0), event_count);
        assert_eq!(rows.get::<_, i64>(1), event_count);
    }
    // A committed batch retains each record's own checkpoint, including on
    // identical replay after a lost RPC response. A shared final watermark
    // would fail the Gateway's exact per-record feedback validation.
    for _ in 0..2 {
        let records: Vec<_> = (3..=5)
            .map(|sequence| {
                Tier2Record::from_gateway_payload(
                    &serde_json::to_vec(&lifecycle(sequence)).unwrap(),
                    version.clone(),
                )
                .unwrap()
            })
            .collect();
        let outcomes = store
            .receive_for_instance(
                &records,
                instance,
                &[
                    Some(grant.clone()),
                    Some(grant.clone()),
                    Some(grant.clone()),
                ],
                Instant::now() + Duration::from_secs(5),
            )
            .await
            .expect("contiguous lifecycle batch must commit");
        assert_eq!(outcomes.len(), records.len());
        for (sequence, outcome) in (3..=5).zip(outcomes) {
            let IngestOutcome::Ack(ack) = outcome else {
                panic!("every lifecycle record needs an ordered durable ACK");
            };
            assert_eq!(ack.identity.channel.as_str(), "lifecycle");
            assert_eq!(ack.identity.producer_id.as_str(), "producer-lifecycle");
            assert_eq!(ack.identity.producer_epoch.as_str(), "epoch-lifecycle");
            assert_eq!(ack.identity.stream_id.as_str(), "stream-lifecycle");
            assert_eq!(ack.highest_contiguous_sequence, sequence);
            assert_eq!(ack.highest_accounted_sequence, sequence);
        }
    }
    let lifecycle_rows: i64 = db
        .query_one(
            "SELECT count(*) FROM observation_tier2_lifecycle WHERE workspace=$1 AND control_epoch=$2 AND request_id='checkpoint-request'",
            &[&version.workspace_id, &version.control_epoch],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(lifecycle_rows, 5);
    let gap = json!({
        "schema_version": OBSERVATION_GAP_HEARTBEAT_SCHEMA_V1,
        "channel": "lifecycle", "producer": producer,
        "sequence": 6, "event_id": "checkpoint-gap-6",
        "loss_watermark": {"first_sequence": 6, "last_sequence": 6, "reason": "queue_bytes_exceeded"},
        "completeness_delta": "partial"
    });
    let ack = receive_ack(store, instance, grant, version, &gap).await;
    assert_eq!(ack.highest_contiguous_sequence, 5);
    assert_eq!(ack.highest_accounted_sequence, 6);
    let state = db.query_one(
        "SELECT contiguous::text,accounted::text,received::text FROM observation_tier2_stream WHERE workspace=$1 AND control_epoch=$2 AND channel='lifecycle' AND producer_id='producer-lifecycle' AND producer_epoch='epoch-lifecycle' AND stream_id='stream-lifecycle'",
        &[&version.workspace_id, &version.control_epoch],
    ).await.unwrap();
    assert_eq!(state.get::<_, String>(0), "5");
    assert_eq!(state.get::<_, String>(1), "6");
    assert_eq!(state.get::<_, String>(2), "9223372036854775812");
    let rows = db.query_one(
        "SELECT count(*),count(*) FILTER (WHERE data_record)
         FROM observation_tier2_receipt r JOIN observation_tier2_receipt_stream s ON s.id=r.receipt_stream_id
         WHERE workspace=$1 AND control_epoch=$2 AND channel='lifecycle'",
        &[&version.workspace_id, &version.control_epoch],
    ).await.unwrap();
    assert_eq!(rows.get::<_, i64>(0), 6);
    assert_eq!(rows.get::<_, i64>(1), 5);
}

async fn receive_ack(
    store: &PgTier2Store,
    instance: &v1::InstanceIdentity,
    grant: &Tier2HolderGrant,
    version: &v1::BundleVersion,
    payload: &serde_json::Value,
) -> ObservationAckV2 {
    let record =
        Tier2Record::from_gateway_payload(&serde_json::to_vec(payload).unwrap(), version.clone())
            .unwrap();
    let outcomes = store
        .receive_for_instance(
            &[record],
            instance,
            &[Some(grant.clone())],
            Instant::now() + Duration::from_secs(5),
        )
        .await
        .expect("valid Tier2 record must commit its event and checkpoint");
    let mut outcomes = outcomes.into_iter();
    let Some(IngestOutcome::Ack(ack)) = outcomes.next() else {
        panic!("valid Tier2 record must receive a durable ACK");
    };
    assert!(outcomes.next().is_none());
    ack
}
