//! The native PG fixture exercises receipt migration through scheduled retention.
use super::*;
use hiroute_management_storage::observation_query::PgObservationStore;
use hiroute_observation::DigestAuthority;
use std::sync::Arc;
use tokio_postgres::Client;

pub(super) fn upgrade_v1(fixture: &Fixture) {
    // Recreate the frozen base's receipt DDL on an otherwise empty fixture.
    fixture.operator_sql(
        "DROP TABLE hiroute.observation_tier2_receipt,hiroute.observation_tier2_receipt_stream,
             hiroute.observation_tier2_receipt_compaction;
         DROP TRIGGER observation_tier2_legacy_receipts_read_only ON hiroute.observation_tier2_event;
         ALTER TABLE hiroute.observation_tier2_version DROP CONSTRAINT observation_tier2_version_version_check;
         UPDATE hiroute.observation_tier2_version SET version=1;
         ALTER TABLE hiroute.observation_tier2_version ADD CHECK(version=1);
         CREATE INDEX observation_tier2_event_request
             ON hiroute.observation_tier2_event(workspace,control_epoch,request_id);
         INSERT INTO hiroute.observation_tier2_event VALUES(
             'upgrade-fixture','old','lifecycle','producer','p1','s1',1,'retained',
             'sha256:'||repeat('1',64),decode('ff','hex'),NULL,NULL,
             '{\"schema_version\":\"hiroute.observation.ack/v2\",\"identity\":{\"channel\":\"lifecycle\",
               \"producer_id\":\"producer\",\"producer_epoch\":\"p1\",\"stream_id\":\"s1\"},
               \"highest_contiguous_sequence\":0,\"highest_accounted_sequence\":1,\"content_acknowledgement\":null}',
             false);",
    );
    fixture.runtime().block_on(async {
        let pool = PgPool::open(fixture.config("migrate")).await.unwrap();
        for _ in 0..2 {
            pool.install_observation_query_schema().await.unwrap();
        }
        let db = pool.get().await.unwrap();
        let row = db
            .query_one(
                "SELECT (SELECT version FROM observation_tier2_version),
                    (SELECT bundle FROM observation_tier2_event WHERE workspace='upgrade-fixture'),
                    EXISTS(SELECT 1 FROM observation_tier2_receipt)",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(row.get::<_, i32>(0), 2);
        assert_eq!(row.get::<_, Vec<u8>>(1), [255]);
        assert!(!row.get::<_, bool>(2));
    });
}

pub(super) async fn check_compaction(
    fixture: &Fixture,
    db: &Client,
    receiver: &PgTier2Store,
    instance: &v1::InstanceIdentity,
    grant: &Tier2HolderGrant,
    record: &Tier2Record,
    ack: &ObservationAckV2,
) {
    let version = record.source();
    let workspace = WorkspaceId::parse(&version.workspace_id).unwrap();
    let principal = ObservationPrincipalV1::local_user(workspace);
    let mut config = fixture.config("runtime");
    config.statement_timeout_ms = 5000; // Allows the deliberate PG commit barrier below.
    let epoch = version.control_epoch.clone();
    let store = tokio::task::spawn_blocking(move || {
        PgObservationStore::open(config, epoch, Arc::new(DigestAuthority::new([51; 32]))).unwrap()
    })
    .await
    .unwrap();
    let receive = async |record: &Tier2Record| {
        receiver
            .receive_for_instance(
                std::slice::from_ref(record),
                instance,
                &[Some(grant.clone())],
                Instant::now() + Duration::from_secs(5),
            )
            .await
            .unwrap()
            .remove(0)
    };
    let expected = IngestOutcome::Ack(ack.clone());
    assert!(ack.content_acknowledgement.is_some());

    // Place the exact durable source/digest and serialized ACK back in the
    // base revision's row format. The real projection and checkpoint stay live.
    let literal = |value: &str| format!("'{}'", value.replace('\'', "''"));
    let ws = literal(&version.workspace_id);
    let epoch = literal(&version.control_epoch);
    let feedback = literal(&serde_json::to_string(ack).unwrap());
    fixture.operator_sql(&format!(
        "BEGIN;
         ALTER TABLE hiroute.observation_tier2_event DISABLE TRIGGER observation_tier2_legacy_receipts_read_only;
         WITH moved AS (
            DELETE FROM hiroute.observation_tier2_receipt r USING hiroute.observation_tier2_receipt_stream s
            WHERE s.id=r.receipt_stream_id AND s.workspace={ws} AND s.control_epoch={epoch}
              AND s.channel='conversation_content' AND r.event_id='capacity-event-2'
            RETURNING s.workspace,s.control_epoch,s.channel,s.producer_id,s.producer_epoch,s.stream_id,
                      r.sequence,r.event_id,'sha256:'||encode(r.digest,'hex') AS digest,r.bundle,r.data_record
         )
         INSERT INTO hiroute.observation_tier2_event
         SELECT workspace,control_epoch,channel,producer_id,producer_epoch,stream_id,sequence,event_id,
             digest,bundle,'checkpoint-request','checkpoint-session',{feedback},data_record FROM moved;
         ALTER TABLE hiroute.observation_tier2_event ENABLE TRIGGER observation_tier2_legacy_receipts_read_only;
         COMMIT;",
    ));
    let legacy_bytes: i32 = db
        .query_one(
            "SELECT pg_column_size(e.*) FROM observation_tier2_event e
         WHERE workspace=$1 AND control_epoch=$2 AND event_id='capacity-event-2'",
            &[&version.workspace_id, &version.control_epoch],
        )
        .await
        .unwrap()
        .get(0);
    let stale_write = db
        .execute(
            "INSERT INTO observation_tier2_event SELECT * FROM observation_tier2_event WHERE false",
            &[],
        )
        .await
        .unwrap_err();
    assert_eq!(stale_write.code().unwrap().code(), "55000");
    assert_eq!(receive(record).await, expected);

    fixture.operator_sql(
        "CREATE FUNCTION hiroute.receipt_test_barrier() RETURNS trigger LANGUAGE plpgsql AS $$
          BEGIN RAISE EXCEPTION 'receipt fixture interruption'; END $$;
         CREATE TRIGGER receipt_test_barrier AFTER DELETE ON hiroute.observation_tier2_event
          FOR EACH ROW WHEN (OLD.event_id='capacity-event-2')
          EXECUTE FUNCTION hiroute.receipt_test_barrier();",
    );
    assert_eq!(
        retention(&store, &principal).await,
        Err(ObservationQueryError::Unavailable)
    );
    assert_eq!(receipt_counts(db, version).await, (1, 0));
    assert_eq!(receive(record).await, expected);

    // The compactor pauses inside the transaction after copying the row. The
    // foreground replay must complete while the legacy row is still visible.
    fixture.operator_sql(
        "CREATE OR REPLACE FUNCTION hiroute.receipt_test_barrier() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           PERFORM set_config('lock_timeout','4s',true);
           PERFORM pg_advisory_xact_lock(72135201);
           PERFORM pg_advisory_xact_lock(72135202);
           RETURN OLD;
         END $$;",
    );
    db.query_one("SELECT pg_advisory_lock(72135202)", &[])
        .await
        .unwrap();
    let compacting = start_retention(&store, &principal);
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let started: bool = db
                .query_one(
                    "SELECT EXISTS(SELECT 1 FROM pg_locks WHERE locktype='advisory' AND classid=0
                 AND objid=72135201 AND objsubid=1 AND granted)",
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            if started {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("compaction reached the PostgreSQL commit barrier");
    let during = tokio::time::timeout(Duration::from_secs(1), receive(record)).await;
    db.query_one("SELECT pg_advisory_unlock(72135202)", &[])
        .await
        .unwrap();
    assert_eq!(during.unwrap(), expected);
    assert_eq!(compacting.await.unwrap().unwrap(), 0);
    fixture.operator_sql(
        "DROP TRIGGER receipt_test_barrier ON hiroute.observation_tier2_event;
         DROP FUNCTION hiroute.receipt_test_barrier();",
    );

    assert_eq!(retention(&store, &principal).await.unwrap(), 0);
    assert_eq!(receipt_counts(db, version).await, (0, 1));
    assert_eq!(receive(record).await, expected);
    let compact_bytes: i32 = db
        .query_one(
            "SELECT pg_column_size(r.*) FROM observation_tier2_receipt r
         JOIN observation_tier2_receipt_stream s ON s.id=r.receipt_stream_id
         WHERE s.workspace=$1 AND s.control_epoch=$2 AND r.event_id='capacity-event-2'",
            &[&version.workspace_id, &version.control_epoch],
        )
        .await
        .unwrap()
        .get(0);
    assert!(compact_bytes < legacy_bytes);

    let producer = json!({
        "component":"gateway-content", "revision":"capacity-regression",
        "producer_id":"producer-content", "producer_epoch":"epoch-content",
        "stream_id":"stream-content"
    });
    for (sequence, event, first, last) in [
        (2, "different-at-same-sequence", 2, 2),
        (6, "capacity-event-2", 6, 6),
        (6, "overlap-received-data", 2, 6),
    ] {
        let heartbeat = json!({
            "schema_version": OBSERVATION_GAP_HEARTBEAT_SCHEMA_V1,
            "channel": "conversation_content", "producer": producer,
            "sequence": sequence, "event_id": event,
            "loss_watermark": {"first_sequence": first, "last_sequence": last, "reason": "sink_nack"},
            "completeness_delta": "partial"
        });
        let submitted = Tier2Record::from_gateway_payload(
            &serde_json::to_vec(&heartbeat).unwrap(),
            version.clone(),
        )
        .unwrap();
        let IngestOutcome::Nack(nack) = receive(&submitted).await else {
            panic!(
                "the compact receipt must continue to reserve sequence, event ID and received data"
            );
        };
        assert!(!nack.retryable);
        assert_eq!(nack.expected_sequence, 6);
        match sequence {
            2 => assert!(
                matches!(nack.detail, ObservationNackDetailV1::SequenceEventConflict { ref expected_event_id, .. }
                if expected_event_id == "capacity-event-2")
            ),
            _ if event == "capacity-event-2" => assert!(matches!(nack.detail,
                ObservationNackDetailV1::ImmutableProjectionConflict { ref projection_key, .. }
                if projection_key == "capacity-event-2")),
            _ => assert!(
                matches!(nack.detail, ObservationNackDetailV1::InvalidEnvelope { field: Some(ref field), .. }
                if field == "loss_watermark")
            ),
        }
    }
    let checkpoint = db
        .query_one(
            "SELECT contiguous::text,accounted::text,received::text,
            EXISTS(SELECT 1 FROM observation_tier2_gap
                   WHERE workspace=$1 AND control_epoch=$2 AND channel='conversation_content'
                     AND first_sequence=3 AND last_sequence=3 AND known_loss AND reason='sink_nack')
         FROM observation_tier2_stream
         WHERE workspace=$1 AND control_epoch=$2 AND channel='conversation_content'",
            &[&version.workspace_id, &version.control_epoch],
        )
        .await
        .unwrap();
    assert_eq!(checkpoint.get::<_, String>(0), "2");
    assert_eq!(checkpoint.get::<_, String>(1), "5");
    assert_eq!(checkpoint.get::<_, String>(2), "4");
    assert!(checkpoint.get::<_, bool>(3));

    // Normal full erasure cascades lifecycle rows and keeps compact receipts.
    let store_for_delete = store.clone();
    let owner = principal.clone();
    tokio::task::spawn_blocking(move || {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let spec = SessionDeletionSpecV1 {
            workspace_id: owner.workspace_id.clone(),
            session_id: SessionId::parse("checkpoint-session").unwrap(),
            data_class: DeletionDataClass::FactsAndContent,
            delete_rollups: true,
        };
        let preview = store_for_delete
            .preview_session_deletion_v2(&owner, &spec, now)
            .unwrap();
        store_for_delete
            .apply_session_deletion_v2(&owner, &preview, &preview.change_digest, now)
            .unwrap();
    })
    .await
    .unwrap();
    let life: i64 = db.query_one(
        "SELECT count(*) FROM observation_tier2_lifecycle WHERE workspace=$1 AND control_epoch=$2",
        &[&version.workspace_id, &version.control_epoch],
    ).await.unwrap().get(0);
    assert_eq!(life, 0);
    assert_eq!(receipt_counts(db, version).await, (0, 1));
    assert!(
        matches!(receive(record).await, IngestOutcome::Nack(nack) if matches!(
            nack.detail, ObservationNackDetailV1::ImmutableProjectionConflict { ref existing_digest, .. }
            if existing_digest == "retired_or_accounted"
        ))
    );
}

async fn receipt_counts(db: &Client, version: &v1::BundleVersion) -> (i64, i64) {
    let row = db.query_one(
        "SELECT (SELECT count(*) FROM observation_tier2_event
                     WHERE workspace=$1 AND control_epoch=$2 AND event_id='capacity-event-2'),
                (SELECT count(*) FROM observation_tier2_receipt r JOIN observation_tier2_receipt_stream s
                     ON s.id=r.receipt_stream_id WHERE workspace=$1 AND control_epoch=$2
                     AND event_id='capacity-event-2')",
        &[&version.workspace_id, &version.control_epoch],
    ).await.unwrap();
    (row.get(0), row.get(1))
}

fn start_retention(
    store: &PgObservationStore,
    owner: &ObservationPrincipalV1,
) -> tokio::task::JoinHandle<Result<u64, ObservationQueryError>> {
    let store = store.clone();
    let owner = owner.clone();
    tokio::task::spawn_blocking(move || store.run_retention(&owner, 1))
}

async fn retention(
    store: &PgObservationStore,
    owner: &ObservationPrincipalV1,
) -> Result<u64, ObservationQueryError> {
    start_retention(store, owner).await.unwrap()
}
