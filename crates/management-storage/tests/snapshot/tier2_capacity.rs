//! Receive through the runtime role, bound producer and committed Tier 1 origin.
use super::*;
use hiroute_observation::DigestAuthority;
use serde_json::Value;
use tokio_postgres::Client;

pub(super) async fn rejected_append_commits_prefix_and_allows_gap_and_suffix(
    fixture: &Fixture,
    db: &Client,
    store: &PgTier2Store,
    instance: &v1::InstanceIdentity,
    grant: &Tier2HolderGrant,
    version: &v1::BundleVersion,
    digester: &DigestAuthority,
) {
    let now = u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    )
    .unwrap();
    let producer = json!({
        "component": "gateway-content", "revision": "capacity-regression",
        "producer_id": "producer-content", "producer_epoch": "epoch-content",
        "stream_id": "stream-content"
    });
    let begin = |sequence: u64, fork: &str| {
        json!({
            "schema_version": CONVERSATION_CONTENT_SCHEMA_V2,
            "schema_digest": CONVERSATION_CONTENT_PORT_DIGEST_V2,
            "channel": "conversation_content", "producer": producer,
            "sequence": sequence, "event_id": format!("capacity-event-{sequence}"),
            "correlation": {
                "workspace_id": version.workspace_id, "request_id": "checkpoint-request",
                "conversation_id": "checkpoint-session", "turn_id": "checkpoint-turn",
                "session_scope": "conversation", "correlation_provenance": "agent_supplied"
            },
            "direction": "request_input", "phase": "begin", "fork_id": fork,
            "occurred_at_unix_nanos": now + sequence
        })
    };
    let append = |sequence: u64, fork: &str, ordinal: u32, body: &[u8], encoded: &str| {
        let mut envelope = begin(sequence, fork);
        envelope["phase"] = json!("append");
        envelope["message_instance_id"] = json!("capacity-message");
        envelope["message_role"] = json!("user");
        envelope["message_ordinal"] = json!(0);
        envelope["part_ordinal"] = json!(ordinal);
        envelope["chunk_ordinal"] = json!(ordinal);
        envelope["content_id"] = json!(format!("capacity-content-{sequence}"));
        envelope["content_kind"] = json!("text");
        envelope["canonical_media_type"] = json!("text/plain");
        envelope["canonical_bytes_base64"] = json!(encoded);
        envelope["content_blob_digest"] = json!(digester.content_blob_digest("text/plain", body));
        envelope
    };
    let payload = |body: Value| {
        Tier2Record::from_gateway_payload(&serde_json::to_vec(&body).unwrap(), version.clone())
            .unwrap()
    };
    let records = [
        payload(begin(1, "capacity-fork")),
        payload(append(2, "capacity-fork", 0, b"abc", "YWJj")),
        payload(append(3, "capacity-fork", 1, b"12345", "MTIzNDU=")),
        payload(begin(4, "recovered-fork")),
        payload(append(5, "recovered-fork", 0, b"new", "bmV3")),
    ];
    let workspace = &version.workspace_id;
    let epoch = &version.control_epoch;
    let baseline = 1_048_576_i64 - 4;
    db.execute(
        "INSERT INTO observation_tier2_usage(workspace,control_epoch,capacity_bytes,retained_bytes)
         VALUES($1,$2,1048576,$3)",
        &[workspace, epoch, &baseline],
    )
    .await
    .unwrap();
    let grants = vec![Some(grant.clone()); records.len()];
    let receive = async |records: &[Tier2Record]| {
        store
            .receive_for_instance(
                records,
                instance,
                &grants[..records.len()],
                Instant::now() + Duration::from_secs(5),
            )
            .await
    };
    let first = receive(&records).await.unwrap();
    let [
        IngestOutcome::Ack(begin_ack),
        IngestOutcome::Ack(append_ack),
        IngestOutcome::Nack(nack),
    ] = first.as_slice()
    else {
        panic!("expected two committed ACKs followed by one capacity NACK: {first:?}");
    };
    assert_eq!(begin_ack.highest_accounted_sequence, 1);
    assert_eq!(append_ack.highest_accounted_sequence, 2);
    assert_eq!(nack.identity, append_ack.identity);
    assert_eq!(nack.rejected_sequence, 3);
    assert_eq!(nack.expected_sequence, 3);
    assert!(!nack.retryable);
    assert!(matches!(
        &nack.detail,
        ObservationNackDetailV1::InvalidEnvelope {
            violation: ObservationEnvelopeViolationV1::InvalidFieldValue,
            field: Some(field),
        } if field == "retained_capacity"
    ));
    let _ =
        hiroute_integrations::gateway::project_feedback(ObservationFeedback::Nack(nack.clone()))
            .unwrap()
            .unwrap_err();

    // The failed append tried publishing the previous part before inserting
    // the new chunk. Both that publication and the new part must roll back.
    let row = db.query_one(
        "SELECT
           (SELECT array_agg(sequence::text ORDER BY sequence)
             FROM observation_tier2_receipt r JOIN observation_tier2_receipt_stream s ON s.id=r.receipt_stream_id
             WHERE workspace=$1 AND control_epoch=$2 AND channel='conversation_content'),
           (SELECT array_agg(content_id ORDER BY content_id) FROM observation_tier2_part
             WHERE workspace=$1 AND control_epoch=$2 AND NOT published),
           (SELECT count(*) FROM observation_query_content WHERE workspace=$1 AND control_epoch=$2),
           (SELECT count(*) FROM observation_tier2_capture WHERE workspace=$1 AND control_epoch=$2)",
        &[workspace, epoch],
    ).await.unwrap();
    assert_eq!(row.get::<_, Vec<String>>(0), ["1", "2"]);
    assert_eq!(row.get::<_, Vec<String>>(1), ["capacity-content-2"]);
    assert_eq!(row.get::<_, i64>(2), 0);
    assert_eq!(row.get::<_, i64>(3), 1);

    let usage = db
        .query_one(
            "SELECT retained_bytes,rejected_captures,last_rejected_bytes,last_rejected_at_ms
         FROM observation_tier2_usage WHERE workspace=$1 AND control_epoch=$2",
            &[workspace, epoch],
        )
        .await
        .unwrap();
    assert_eq!(usage.get::<_, i64>(0), baseline + 3);
    assert_eq!(usage.get::<_, i64>(1), 1);
    assert_eq!(usage.get::<_, i64>(2), 5);
    let rejected_at = usage.get::<_, i64>(3);
    assert!(rejected_at > 0);

    // Retrying after a lost receipt must replay the same decisions even if
    // the capacity now admits the body, and must not count it a second time.
    db.execute(
        "UPDATE observation_tier2_usage SET capacity_bytes=capacity_bytes+1024
         WHERE workspace=$1 AND control_epoch=$2",
        &[workspace, epoch],
    )
    .await
    .unwrap();
    assert_eq!(receive(&records).await.unwrap(), first);

    let gap = [payload(json!({
        "schema_version": OBSERVATION_GAP_HEARTBEAT_SCHEMA_V1,
        "channel": "conversation_content", "producer": producer,
        "sequence": 3, "event_id": "capacity-gap-3",
        "loss_watermark": {"first_sequence": 3, "last_sequence": 3, "reason": "sink_nack"},
        "completeness_delta": "partial"
    }))];
    for _ in 0..2 {
        let outcome = receive(&gap).await.unwrap();
        assert!(matches!(outcome.as_slice(), [IngestOutcome::Ack(ack)]
            if ack.highest_contiguous_sequence == 2 && ack.highest_accounted_sequence == 3));
    }
    let suffix = receive(&records[3..]).await.unwrap();
    assert!(
        matches!(suffix.as_slice(), [IngestOutcome::Ack(begin), IngestOutcome::Ack(append)]
        if begin.highest_accounted_sequence == 4 && append.highest_accounted_sequence == 5
            && append.highest_contiguous_sequence == 2)
    );
    let row = db.query_one(
        "SELECT retained_bytes,rejected_captures,last_rejected_bytes,last_rejected_at_ms,
            (SELECT count(*) FROM observation_tier2_capacity_rejection WHERE workspace=$1 AND control_epoch=$2),
            (SELECT partial FROM observation_tier2_capture WHERE workspace=$1 AND control_epoch=$2 AND fork_id='capacity-fork')
         FROM observation_tier2_usage WHERE workspace=$1 AND control_epoch=$2",
        &[workspace, epoch],
    ).await.unwrap();
    assert_eq!(row.get::<_, i64>(0), baseline + 6);
    assert_eq!(row.get::<_, i64>(1), 1);
    assert_eq!(row.get::<_, i64>(2), 5);
    assert_eq!(row.get::<_, i64>(3), rejected_at);
    assert_eq!(row.get::<_, i64>(4), 0);
    assert!(row.get::<_, bool>(5));

    receipts::check_compaction(fixture, db, store, instance, grant, &records[1], append_ack).await;
}
