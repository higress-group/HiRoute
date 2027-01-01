//! This case owns the database instance and exercises an actual restart.
#[allow(dead_code)]
#[path = "repository/common.rs"]
mod common;

use hiroute_control_protocol::v1::{
    BundleVersion, ReportUsageBatchRequest, UsageRecord, UsageStream,
};
use hiroute_management_storage::{
    PgConfig, PgPool,
    tier1::{ReportError, content_addressed_batch_id},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::Path;

const WS: &str = "personal/default";
const EPOCH: &str = "accounting-a";
fn relation(sequence: u64, event: &str) -> UsageRecord {
    let bytes = serde_json::to_vec(&json!({
        "workspace_id":WS,"request_id":"request-example","task_id":"task","run_id":"run",
        "producer_epoch":"producer-a","source_event_id":event,"plan_id":"plan","plan_revision":"1",
        "publication_ref":"publication","harness_id":"harness","protocol_kind":"responses"
    }))
    .unwrap();
    UsageRecord {
        producer_epoch: "producer-a".into(),
        stream: UsageStream::RunRelation as i32,
        sequence,
        event_id: event.into(),
        request_id: "request-example".into(),
        bundle_version: Some(BundleVersion {
            workspace_id: WS.into(),
            control_epoch: EPOCH.into(),
            bundle_revision: 2,
            bundle_sha256: vec![42; 32],
        }),
        envelope_schema: "hiroute.domain.run-observation-link/v1".into(),
        envelope_sha256: Sha256::digest(&bytes).to_vec(),
        envelope: bytes,
    }
}

const DIRECT_WS: &str = "personal/direct-tier1";
const DIRECT_EPOCH: &str = "accounting-direct";

fn direct_relation(sequence: u64, event: &str) -> UsageRecord {
    let mut row = relation(sequence, event);
    let bundle = row.bundle_version.as_mut().unwrap();
    bundle.workspace_id = DIRECT_WS.into();
    bundle.control_epoch = DIRECT_EPOCH.into();
    let mut envelope: Value = serde_json::from_slice(&row.envelope).unwrap();
    envelope["workspace_id"] = DIRECT_WS.into();
    row.envelope = serde_json::to_vec(&envelope).unwrap();
    row.envelope_sha256 = Sha256::digest(&row.envelope).to_vec();
    row
}

fn native() -> UsageRecord {
    let mut row = relation(1, "native-one");
    row.stream = UsageStream::NativeContinuation as i32;
    row.envelope_schema = hiroute_domain::NATIVE_CONTINUATION_SCHEMA_V1.to_string();
    row.envelope = serde_json::to_vec(&json!({
        "schema_version":row.envelope_schema, "workspace_id":WS,
        "request_id":row.request_id, "current_session_id":"test-session",
        "ids":["test-session"], "complete":false, "proof_observation":null,
        "current_state":null,"invalid_edges":null,"ingress_at_ms":1,
        "producer_id":"gateway-native-continuation","producer_epoch":row.producer_epoch,
        "stream_id":"native-stream","sequence":1,"event_id":row.event_id
    }))
    .unwrap();
    row.envelope_sha256 = Sha256::digest(&row.envelope).to_vec();
    row
}

fn batch(records: Vec<UsageRecord>) -> ReportUsageBatchRequest {
    ReportUsageBatchRequest {
        instance: None,
        control_epoch: EPOCH.into(),
        batch_id: content_addressed_batch_id(WS, EPOCH, &records),
        records,
    }
}
async fn through(pool: &PgPool, records: Vec<UsageRecord>) -> u64 {
    pool.commit_direct_tier1_batch(WS, EPOCH, &batch(records))
        .await
        .unwrap()
        .committed[0]
        .through_sequence
}

#[test]
#[ignore = "requires an exclusive owned native PostgreSQL 16.16 fixture"]
fn direct_usage_stops_at_observed_freeze_and_holds_the_cut_lock() {
    const BACKUP_EPOCH: &str = "accounting-backup-gate";
    let backup_batch = |sequence, event| {
        let mut record = relation(sequence, event);
        record.bundle_version.as_mut().unwrap().control_epoch = BACKUP_EPOCH.into();
        let records = vec![record];
        ReportUsageBatchRequest {
            instance: None,
            control_epoch: BACKUP_EPOCH.into(),
            batch_id: content_addressed_batch_id(WS, BACKUP_EPOCH, &records),
            records,
        }
    };
    let fixture = common::Fixture::load_native();
    fixture.bootstrap();
    // A paused current-thread runtime cannot drive the migration socket to
    // close. Drop the setup runtime before readiness takes its shared lock.
    fixture.runtime().block_on(async {
        let pool = PgPool::open(fixture.config("migrate")).await.unwrap();
        pool.install_tier1_schema().await.unwrap();
    });
    let runtime = fixture.runtime();
    let repository = fixture.repository(common::workspace());
    let pool = repository.usage_pool().unwrap();
    let mut participant = repository.backup_participant().unwrap();
    let first = backup_batch(1, "before-backup-freeze");
    runtime
        .block_on(pool.commit_direct_tier1_batch(WS, BACKUP_EPOCH, &first))
        .unwrap();
    fixture.operator_sql(
        "DO $$BEGIN IF NOT EXISTS (
            SELECT 1 FROM pg_locks l WHERE l.locktype='advisory' AND l.objsubid=1
            AND l.classid=(0x4869526f757465::bigint >> 32)::oid
            AND l.objid=(0x4869526f757465::bigint & 4294967295)::oid
            AND l.database=(SELECT oid FROM pg_database WHERE datname=current_database())
            AND l.mode='ShareLock' AND l.granted
            AND NOT EXISTS (SELECT 1 FROM hiroute.management_backup_participant p WHERE p.backend_pid=l.pid)
        ) THEN RAISE EXCEPTION 'Direct backend did not retain its T16 lock'; END IF; END$$;",
    );
    fixture.operator_sql("UPDATE hiroute.management_backup_gate SET freeze_id='prepared-direct-freeze',previous_connection_limit=-1 WHERE singleton;");
    let timeout = std::time::Duration::from_secs(5);
    let until = std::time::Instant::now() + timeout;
    while !participant.freeze_requested() {
        assert!(std::time::Instant::now() < until);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let next = backup_batch(2, "after-backup-freeze");
    for request in [&first, &next] {
        assert!(matches!(
            runtime.block_on(pool.commit_direct_tier1_batch(WS, BACKUP_EPOCH, request)),
            Err(ReportError::Storage(
                hiroute_management_storage::PgError::Permission
            ))
        ));
    }
    repository.close_and_drain(timeout).unwrap();
    participant.finish_drained(timeout).unwrap();
    fixture.operator_sql("UPDATE hiroute.management_backup_gate SET freeze_id=NULL,previous_connection_limit=NULL WHERE singleton AND freeze_id='prepared-direct-freeze';");
}

#[tokio::test]
#[ignore = "requires an isolated, disposable PostgreSQL 16.16 fixture"]
async fn direct_commit_retry_conflict_gap_and_restart() {
    let manifest: Value = serde_json::from_slice(
        &std::fs::read(std::env::var("HIROUTE_PG_FIXTURE_MANIFEST").unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(manifest["backend"], "native");
    let root = Path::new(manifest["root"].as_str().unwrap());
    assert!(root.join(".hiroute-management-pg-fixture").is_file());
    let config = |name: &str| -> PgConfig {
        serde_json::from_slice(&std::fs::read(manifest["configs"][name].as_str().unwrap()).unwrap())
            .unwrap()
    };
    let migration = PgPool::open(config("migrate")).await.unwrap();
    migration.bootstrap("hiroute_runtime").await.unwrap();
    migration.install_tier1_schema().await.unwrap();
    let runtime = PgPool::open(config("runtime")).await.unwrap();
    assert_eq!(through(&runtime, vec![relation(3, "third")]).await, 3);
    // A successful commit may be followed by loss of the response. Repeat the identical record.
    // The receiver commits but its connection closes before a single reply byte is written.
    // This is a local adapter fault harness. The authenticated RPC belongs to T12.
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let commit_pool = runtime.clone();
    let receiver = tokio::spawn(async move {
        let (mut connection, _) = listener.accept().await.unwrap();
        assert_eq!(connection.read_u8().await.unwrap(), 1);
        assert_eq!(through(&commit_pool, vec![relation(1, "first")]).await, 3);
        drop(connection);
    });
    let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
    client.write_u8(1).await.unwrap();
    let mut reply = Vec::new();
    client.read_to_end(&mut reply).await.unwrap();
    assert!(reply.is_empty());
    receiver.await.unwrap();

    assert_eq!(through(&runtime, vec![relation(1, "first")]).await, 3);
    // The first insert must roll back when the second record reuses an event ID.
    let conflict = batch(vec![relation(2, "second"), relation(4, "first")]);
    assert!(matches!(
        runtime
            .commit_direct_tier1_batch(WS, EPOCH, &conflict)
            .await,
        Err(ReportError::DataLoss)
    ));
    assert_eq!(
        runtime
            .tier1_request_records(WS, EPOCH, "request-example")
            .await
            .unwrap()
            .len(),
        2
    );
    // Identical sequence with changed bundle metadata is a conflict even for identical raw payload.
    let mut changed = relation(1, "first");
    changed.bundle_version.as_mut().unwrap().bundle_revision = 3;
    assert!(matches!(
        runtime
            .commit_direct_tier1_batch(WS, EPOCH, &batch(vec![changed]))
            .await,
        Err(ReportError::DataLoss)
    ));
    let (left, right) = tokio::join!(
        through(&runtime, vec![relation(2, "second")]),
        through(&runtime, vec![relation(2, "second")])
    );
    assert_eq!((left, right), (3, 3));
    assert!(
        runtime
            .tier1_request_records("other", EPOCH, "request-example")
            .await
            .unwrap()
            .is_empty()
    );
    for command in ["stop", "start"] {
        let status = tokio::process::Command::new("python3")
            .arg(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../scripts/management-pg-fixture.py"),
            )
            .arg("--root")
            .arg(root)
            .arg(command)
            .status()
            .await
            .unwrap();
        assert!(status.success());
    }
    let after = PgPool::open(config("runtime")).await.unwrap();
    let records = after
        .tier1_request_records(WS, EPOCH, "request-example")
        .await
        .unwrap();
    assert_eq!(
        records.iter().map(|r| r.sequence).collect::<Vec<_>>(),
        [1, 2, 3]
    );
    assert_eq!(through(&after, vec![relation(3, "third")]).await, 3);
    let both = batch(vec![relation(3, "third"), native()]);
    for _ in 0..2 {
        let response = after
            .commit_direct_tier1_batch(WS, EPOCH, &both)
            .await
            .unwrap();
        assert_eq!(response.committed.len(), 2);
        assert_eq!(response.committed[0].through_sequence, 3);
        assert_eq!(response.committed[1].through_sequence, 1);
    }
    assert_eq!(
        after
            .tier1_request_records(WS, EPOCH, "request-example")
            .await
            .unwrap()
            .len(),
        4
    );
    let mut wrong = native();
    wrong.request_id = "different".into();
    assert!(matches!(
        after
            .commit_direct_tier1_batch(WS, EPOCH, &batch(vec![wrong]))
            .await,
        Err(ReportError::InvalidRecord)
    ));
    assert!(matches!(
        after.commit_direct_tier1_batch(WS, "old", &both).await,
        Err(ReportError::InvalidRecord)
    ));
}

#[tokio::test]
#[ignore = "requires an isolated, disposable PostgreSQL 16.16 fixture"]
async fn direct_commit_is_out_of_order_and_idempotent() {
    let manifest: Value = serde_json::from_slice(
        &std::fs::read(std::env::var("HIROUTE_PG_FIXTURE_MANIFEST").unwrap()).unwrap(),
    )
    .unwrap();
    let config = |name: &str| -> PgConfig {
        serde_json::from_slice(&std::fs::read(manifest["configs"][name].as_str().unwrap()).unwrap())
            .unwrap()
    };
    let migration = PgPool::open(config("migrate")).await.unwrap();
    migration.bootstrap("hiroute_runtime").await.unwrap();
    migration.install_tier1_schema().await.unwrap();
    let runtime = PgPool::open(config("runtime")).await.unwrap();
    let records = vec![direct_relation(3, "third"), direct_relation(1, "first")];
    let batch = ReportUsageBatchRequest {
        instance: None,
        control_epoch: DIRECT_EPOCH.into(),
        batch_id: content_addressed_batch_id(DIRECT_WS, DIRECT_EPOCH, &records),
        records: records.clone(),
    };
    let response = runtime
        .commit_direct_tier1_batch(DIRECT_WS, DIRECT_EPOCH, &batch)
        .await
        .unwrap();
    assert_eq!(response.committed[0].through_sequence, 3);
    assert_eq!(
        runtime
            .tier1_request_records(DIRECT_WS, DIRECT_EPOCH, "request-example")
            .await
            .unwrap()
            .len(),
        2
    );

    let retry = runtime
        .commit_direct_tier1_batch(DIRECT_WS, DIRECT_EPOCH, &batch)
        .await
        .unwrap();
    assert_eq!(retry.committed.len(), response.committed.len());
    assert_eq!(
        retry.committed[0].through_sequence,
        response.committed[0].through_sequence
    );

    // Two distinct fresh events claiming the same sequence must roll back
    // the entire array insert, even when a valid retry precedes them.
    for collision in [
        vec![direct_relation(2, "new-a"), direct_relation(2, "new-b")],
        vec![direct_relation(2, "new-a"), direct_relation(4, "new-a")],
        vec![direct_relation(2, "new-a"), direct_relation(1, "new-b")],
    ] {
        let mut mixed = vec![records[0].clone(), records[0].clone()];
        mixed.extend(collision);
        let invalid = ReportUsageBatchRequest {
            instance: None,
            control_epoch: DIRECT_EPOCH.into(),
            batch_id: content_addressed_batch_id(DIRECT_WS, DIRECT_EPOCH, &mixed),
            records: mixed,
        };
        assert!(matches!(
            runtime
                .commit_direct_tier1_batch(DIRECT_WS, DIRECT_EPOCH, &invalid)
                .await,
            Err(ReportError::DataLoss)
        ));
    }

    let mut conflict = direct_relation(3, "third");
    conflict.bundle_version.as_mut().unwrap().bundle_revision = 3;
    let conflict = ReportUsageBatchRequest {
        instance: None,
        control_epoch: DIRECT_EPOCH.into(),
        batch_id: content_addressed_batch_id(DIRECT_WS, DIRECT_EPOCH, &[conflict.clone()]),
        records: vec![conflict],
    };
    assert!(matches!(
        runtime
            .commit_direct_tier1_batch(DIRECT_WS, DIRECT_EPOCH, &conflict)
            .await,
        Err(ReportError::DataLoss)
    ));

    let persisted = runtime
        .tier1_request_records(DIRECT_WS, DIRECT_EPOCH, "request-example")
        .await
        .unwrap();
    assert_eq!(
        persisted.iter().map(|row| row.sequence).collect::<Vec<_>>(),
        [1, 3],
        "neither a retry nor a conflicting event can fill a missing sequence"
    );
    // Do not narrow the numeric(20) sequence to i64 when binding arrays.
    let mut expanded = (4..=36)
        .map(|n| direct_relation(n, &format!("bulk-{n}")))
        .collect::<Vec<_>>();
    expanded.push(expanded[0].clone());
    expanded.push(direct_relation(u64::MAX, "last"));
    let large = ReportUsageBatchRequest {
        instance: None,
        control_epoch: DIRECT_EPOCH.into(),
        batch_id: content_addressed_batch_id(DIRECT_WS, DIRECT_EPOCH, &expanded),
        records: expanded,
    };
    for _ in 0..2 {
        assert_eq!(
            runtime
                .commit_direct_tier1_batch(DIRECT_WS, DIRECT_EPOCH, &large)
                .await
                .unwrap()
                .committed[0]
                .through_sequence,
            u64::MAX
        );
    }
    assert_eq!(
        runtime
            .tier1_request_records(DIRECT_WS, DIRECT_EPOCH, "request-example")
            .await
            .unwrap()
            .len(),
        36
    );
}

#[tokio::test]
#[ignore = "requires an isolated, disposable PostgreSQL 16.16 fixture"]
async fn tier1_commit_waits_for_retention_lock_before_writing_events() {
    const RETENTION_WS: &str = "enterprise/tier1-retention-lock";
    const RETENTION_EPOCH: &str = "epoch-retention-lock";

    let manifest: Value = serde_json::from_slice(
        &std::fs::read(std::env::var("HIROUTE_PG_FIXTURE_MANIFEST").unwrap()).unwrap(),
    )
    .unwrap();
    let config = |name: &str| -> PgConfig {
        serde_json::from_slice(&std::fs::read(manifest["configs"][name].as_str().unwrap()).unwrap())
            .unwrap()
    };
    let migration = PgPool::open(config("migrate")).await.unwrap();
    migration.bootstrap("hiroute_runtime").await.unwrap();
    migration.install_tier1_schema().await.unwrap();
    migration.install_observation_query_schema().await.unwrap();
    // The eraser, two blocked writers and the NOWAIT observer must each own
    // a connection. The normal two-slot fixture would test pool starvation.
    let mut settings = config("runtime");
    settings.pool_max_size = 4;
    settings.statement_timeout_ms = 5000;
    let runtime = PgPool::open(settings).await.unwrap();

    // Seed stream rows ahead of time so an observer can probe `FOR UPDATE NOWAIT`
    // while retention holds `observation_query_meta FOR UPDATE`. If a Tier 1 commit
    // locked `tier1_stream` before `observation_query_meta`, this probe would fail.
    {
        let seed = runtime.get().await.unwrap();
        for producer in ["producer-a", "producer-direct"] {
            seed.execute(
                "INSERT INTO tier1_stream(workspace,control_epoch,producer_epoch,stream)
                 VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING",
                &[
                    &RETENTION_WS,
                    &RETENTION_EPOCH,
                    &producer,
                    &(UsageStream::RunRelation as i32),
                ],
            )
            .await
            .unwrap();
        }
    }

    // Model retention::erase_request holding the ingest lock while inserting tombstones.
    let mut eraser_db = runtime.get().await.unwrap();
    let eraser = eraser_db.transaction().await.unwrap();
    eraser
        .execute(
            "INSERT INTO observation_query_meta(workspace,control_epoch) VALUES($1,$2) ON CONFLICT DO NOTHING",
            &[&RETENTION_WS, &RETENTION_EPOCH],
        )
        .await
        .unwrap();
    eraser
        .query_one(
            "SELECT revision FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2 FOR UPDATE",
            &[&RETENTION_WS, &RETENTION_EPOCH],
        )
        .await
        .unwrap();
    for (req_id, session_id) in [
        ("retention-race", "retention-session"),
        ("direct-retention-race", "direct-retention-session"),
    ] {
        eraser
            .execute(
                "INSERT INTO observation_query_tombstone(workspace,control_epoch,request_id,session_id,content_only,delete_rollups,deleted_at_ms) VALUES($1,$2,$3,$4,false,false,$5)",
                &[&RETENTION_WS, &RETENTION_EPOCH, &req_id, &session_id, &1_i64],
            )
            .await
            .unwrap();
    }

    let retention_record = |producer: &str, request: &str| {
        let mut record = relation(1, request);
        record.producer_epoch = producer.into();
        record.request_id = request.into();
        record.bundle_version.as_mut().unwrap().workspace_id = RETENTION_WS.into();
        record.bundle_version.as_mut().unwrap().control_epoch = RETENTION_EPOCH.into();
        let mut envelope: Value = serde_json::from_slice(&record.envelope).unwrap();
        envelope["workspace_id"] = RETENTION_WS.into();
        envelope["producer_epoch"] = producer.into();
        envelope["request_id"] = request.into();
        record.envelope = serde_json::to_vec(&envelope).unwrap();
        record.envelope_sha256 = Sha256::digest(&record.envelope).to_vec();
        record
    };
    let first_record = retention_record("producer-a", "retention-race");
    let first_batch = ReportUsageBatchRequest {
        control_epoch: RETENTION_EPOCH.into(),
        batch_id: content_addressed_batch_id(
            RETENTION_WS,
            RETENTION_EPOCH,
            std::slice::from_ref(&first_record),
        ),
        records: vec![first_record],
        ..Default::default()
    };

    let direct_record = retention_record("producer-direct", "direct-retention-race");
    let direct_records = vec![direct_record];
    let direct_batch = ReportUsageBatchRequest {
        control_epoch: RETENTION_EPOCH.into(),
        batch_id: content_addressed_batch_id(RETENTION_WS, RETENTION_EPOCH, &direct_records),
        records: direct_records,
        ..Default::default()
    };
    let direct_retry = direct_batch.clone();

    let first_pool = runtime.clone();
    let first_commit = tokio::spawn(async move {
        first_pool
            .commit_direct_tier1_batch(RETENTION_WS, RETENTION_EPOCH, &first_batch)
            .await
    });
    let direct_pool = runtime.clone();
    let direct_commit = tokio::spawn(async move {
        direct_pool
            .commit_direct_tier1_batch(RETENTION_WS, RETENTION_EPOCH, &direct_batch)
            .await
    });

    // Give both spawned tasks time to reach the first blocking PG lock, then verify
    // neither acquired `tier1_stream FOR UPDATE` ahead of `observation_query_meta`.
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    assert!(!first_commit.is_finished());
    assert!(!direct_commit.is_finished());
    {
        let mut probe_db = runtime.get().await.unwrap();
        let probe_tx = probe_db.transaction().await.unwrap();
        let locked_streams = probe_tx
            .query(
                "SELECT id FROM tier1_stream WHERE workspace=$1 AND control_epoch=$2 FOR UPDATE NOWAIT",
                &[&RETENTION_WS, &RETENTION_EPOCH],
            )
            .await
            .expect("Tier 1 commits must wait on observation_query_meta before locking tier1_stream");
        assert_eq!(locked_streams.len(), 2);
        probe_tx.rollback().await.unwrap();
    }

    eraser.commit().await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), first_commit)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), direct_commit)
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    // Both concurrent direct tombstoned events must be stored scrubbed with retired_digest,
    // and retrying the scrubbed Direct batch must succeed idempotently.
    let observer = runtime.get().await.unwrap();
    for req_id in ["retention-race", "direct-retention-race"] {
        let row = observer
            .query_one(
                "SELECT octet_length(e.record), e.retired_digest IS NOT NULL FROM tier1_event e JOIN tier1_stream s ON s.id=e.stream_id WHERE s.workspace=$1 AND s.control_epoch=$2 AND e.request_id=$3",
                &[&RETENTION_WS, &RETENTION_EPOCH, &req_id],
            )
            .await
            .unwrap();
        assert_eq!(row.get::<_, i32>(0), 0);
        assert!(row.get::<_, bool>(1));
    }
    runtime
        .commit_direct_tier1_batch(RETENTION_WS, RETENTION_EPOCH, &direct_retry)
        .await
        .expect("retrying a tombstoned/scrubbed direct batch must remain idempotent");
}

#[tokio::test]
#[ignore = "requires an isolated, disposable PostgreSQL 16.16 fixture"]
async fn direct_writers_overlap_before_projection_and_drain_a_queued_eraser() {
    let manifest: Value = serde_json::from_slice(
        &std::fs::read(std::env::var("HIROUTE_PG_FIXTURE_MANIFEST").unwrap()).unwrap(),
    )
    .unwrap();
    let config = |name: &str| -> PgConfig {
        serde_json::from_slice(&std::fs::read(manifest["configs"][name].as_str().unwrap()).unwrap())
            .unwrap()
    };
    let migration = PgPool::open(config("migrate")).await.unwrap();
    migration.bootstrap("hiroute_runtime").await.unwrap();
    migration.install_tier1_schema().await.unwrap();
    migration.install_observation_query_schema().await.unwrap();
    let mut settings = config("runtime");
    settings.pool_max_size = 5;
    settings.statement_timeout_ms = 10000;
    let pool = PgPool::open(settings).await.unwrap();
    const W: &str = "enterprise/direct-overlap";
    const E: &str = "overlap";
    let observer = pool.get().await.unwrap();
    observer
        .execute(
            "INSERT INTO observation_query_meta(workspace,control_epoch) VALUES($1,$2)",
            &[&W, &E],
        )
        .await
        .unwrap();
    let mut gate = pool.get().await.unwrap();
    let tx = gate.transaction().await.unwrap();
    tx.query_one("SELECT revision FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2 FOR NO KEY UPDATE",&[&W,&E]).await.unwrap();
    let mut writers = Vec::new();
    for producer in ["left", "right"] {
        let mut record = relation(1, producer);
        record.request_id = producer.into();
        record.producer_epoch = producer.into();
        record.bundle_version.as_mut().unwrap().workspace_id = W.into();
        record.bundle_version.as_mut().unwrap().control_epoch = E.into();
        let mut body: Value = serde_json::from_slice(&record.envelope).unwrap();
        body["workspace_id"] = W.into();
        body["producer_epoch"] = producer.into();
        body["request_id"] = producer.into();
        record.envelope = serde_json::to_vec(&body).unwrap();
        record.envelope_sha256 = Sha256::digest(&record.envelope).to_vec();
        let records = vec![record];
        let batch = ReportUsageBatchRequest {
            control_epoch: E.into(),
            batch_id: content_addressed_batch_id(W, E, &records),
            records,
            ..Default::default()
        };
        let writer = pool.clone();
        writers.push(tokio::spawn(async move {
            writer.commit_direct_tier1_batch(W, E, &batch).await
        }));
    }
    // Observe the actual locks, not a fixed sleep. Both transactions have
    // already staged their events and request-specific relations, but no
    // observer may see either table until the projection commits.
    let wait_for_lock =
        async |expected: i64, require_event_write: bool| {
            tokio::time::timeout(std::time::Duration::from_secs(4), async {
                loop {
                    let row = observer.query_one(
                    "SELECT count(*) FROM pg_stat_activity a WHERE a.datname=current_database()
                     AND a.usename=current_user AND a.wait_event_type='Lock'
                     AND a.query LIKE '%observation_query_meta%'
                     AND (NOT $1 OR EXISTS(SELECT 1 FROM pg_locks l WHERE l.pid=a.pid
                       AND l.relation='observation_query_relation'::regclass
                       AND l.mode='RowExclusiveLock' AND l.granted))",
                    &[&require_event_write],
                ).await.unwrap();
                    if row.get::<_, i64>(0) >= expected {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(15)).await;
                }
            })
            .await
            .expect("writers and eraser must reach the projection gate");
        };
    wait_for_lock(2, true).await;
    let invisible: i64 = observer
        .query_one(
            "SELECT (SELECT count(*) FROM tier1_event WHERE workspace=$1) +
                (SELECT count(*) FROM observation_query_relation WHERE workspace=$1)",
            &[&W],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(invisible, 0);
    let eraser = pool.clone();
    let deletion = tokio::spawn(async move {
        let db = eraser.get().await.unwrap();
        db.query_one(
            "SELECT revision FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2 FOR UPDATE",
            &[&W, &E],
        ).await.unwrap();
    });
    wait_for_lock(3, false).await;
    tx.commit().await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        for writer in writers {
            writer.await.unwrap().unwrap();
        }
        deletion.await.unwrap();
    })
    .await
    .expect("a queued eraser must not deadlock the two writers");
    let row=observer.query_one("SELECT revision,(SELECT count(*) FROM tier1_event WHERE workspace=$1),
        (SELECT count(*) FROM observation_query_relation WHERE workspace=$1) FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2",&[&W,&E]).await.unwrap();
    assert_eq!(
        (
            row.get::<_, i64>(0),
            row.get::<_, i64>(1),
            row.get::<_, i64>(2)
        ),
        (2, 2, 2)
    );
}

#[tokio::test]
#[ignore = "requires an isolated, disposable PostgreSQL 16.16 fixture"]
async fn direct_writer_and_exclusive_fence_do_not_deadlock_on_projection_upgrade() {
    let manifest: Value = serde_json::from_slice(
        &std::fs::read(std::env::var("HIROUTE_PG_FIXTURE_MANIFEST").unwrap()).unwrap(),
    )
    .unwrap();
    let config = |name: &str| -> PgConfig {
        serde_json::from_slice(&std::fs::read(manifest["configs"][name].as_str().unwrap()).unwrap())
            .unwrap()
    };
    let migration = PgPool::open(config("migrate")).await.unwrap();
    migration.bootstrap("hiroute_runtime").await.unwrap();
    migration.install_tier1_schema().await.unwrap();
    migration.install_observation_query_schema().await.unwrap();
    let mut settings = config("runtime");
    settings.pool_max_size = 6;
    settings.statement_timeout_ms = 10000;
    let pool = PgPool::open(settings).await.unwrap();
    const W: &str = "enterprise/direct-three-way-fence";
    const E: &str = "three-way-fence";
    let observer = pool.get().await.unwrap();
    observer
        .execute(
            "INSERT INTO observation_query_meta(workspace,control_epoch) VALUES($1,$2)",
            &[&W, &E],
        )
        .await
        .unwrap();
    observer
        .execute(
            "INSERT INTO tier1_stream(workspace,control_epoch,producer_epoch,stream) VALUES($1,$2,$3,$4)",
            &[&W, &E, &"mid", &(UsageStream::RunRelation as i32)],
        )
        .await
        .unwrap();

    // Tx1 models an in-flight Direct writer already inside ingest::refresh.
    let mut tx1_db = pool.get().await.unwrap();
    let tx1 = tx1_db.transaction().await.unwrap();
    tx1.query_one(
        "SELECT pg_advisory_xact_lock_shared(
            hashtextextended(jsonb_build_array('hiroute.observation_query.fence', $1::text, $2::text)::text, 0)
         )",
        &[&W, &E],
    )
    .await
    .unwrap();
    tx1.query_one(
        "SELECT revision FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2 FOR NO KEY UPDATE",
        &[&W, &E],
    )
    .await
    .unwrap();

    // Hold Tx2's stream row briefly so Tx2 pauses right after begin_direct (holding
    // the shared fence + FOR KEY SHARE) and before ingest::refresh (FOR NO KEY UPDATE).
    let mut stream_db = pool.get().await.unwrap();
    let stream_blocker = stream_db.transaction().await.unwrap();
    stream_blocker
        .query_one(
            "SELECT id FROM tier1_stream WHERE workspace=$1 AND control_epoch=$2 AND producer_epoch=$3 FOR UPDATE",
            &[&W, &E, &"mid"],
        )
        .await
        .unwrap();

    let make_record = |producer: &str, seq: u64, req: &str| {
        let mut record = relation(seq, req);
        record.request_id = req.into();
        record.producer_epoch = producer.into();
        record.bundle_version.as_mut().unwrap().workspace_id = W.into();
        record.bundle_version.as_mut().unwrap().control_epoch = E.into();
        let mut body: Value = serde_json::from_slice(&record.envelope).unwrap();
        body["workspace_id"] = W.into();
        body["producer_epoch"] = producer.into();
        body["request_id"] = req.into();
        record.envelope = serde_json::to_vec(&body).unwrap();
        record.envelope_sha256 = Sha256::digest(&record.envelope).to_vec();
        record
    };

    let mid_records = vec![make_record("mid", 1, "mid-req")];
    let mid_batch = ReportUsageBatchRequest {
        control_epoch: E.into(),
        batch_id: content_addressed_batch_id(W, E, &mid_records),
        records: mid_records,
        ..Default::default()
    };
    let tx2_pool = pool.clone();
    let tx2 =
        tokio::spawn(async move { tx2_pool.commit_direct_tier1_batch(W, E, &mid_batch).await });

    // Wait until Tx2 has passed begin_direct and is blocked on tier1_stream.
    tokio::time::timeout(std::time::Duration::from_secs(4), async {
        loop {
            let waiting: i64 = observer
                .query_one(
                    "SELECT count(*) FROM pg_stat_activity WHERE datname=current_database()
                     AND usename=current_user AND wait_event_type='Lock'
                     AND query LIKE '%tier1_stream%'",
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            if waiting >= 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("Tx2 must pause on tier1_stream after begin_direct");

    // Tx3 (>32 records) takes the exclusive ingest::lock fence while Tx2 holds the
    // shared fence and has not yet reached ingest::refresh. Without the advisory
    // deletion fence, Tx3 would grab observation_query_meta's tuple lock and deadlock
    // Tx2 when Tx2 upgrades to FOR NO KEY UPDATE.
    let big_records: Vec<_> = (1..=33)
        .map(|seq| make_record("exclusive", seq, &format!("exclusive-req-{seq}")))
        .collect();
    let big_batch = ReportUsageBatchRequest {
        control_epoch: E.into(),
        batch_id: content_addressed_batch_id(W, E, &big_records),
        records: big_records,
        ..Default::default()
    };
    let tx3_pool = pool.clone();
    let tx3 =
        tokio::spawn(async move { tx3_pool.commit_direct_tier1_batch(W, E, &big_batch).await });

    // Wait until Tx3 is queued on the exclusive advisory deletion fence.
    tokio::time::timeout(std::time::Duration::from_secs(4), async {
        loop {
            let waiting: i64 = observer
                .query_one(
                    "SELECT count(*) FROM pg_stat_activity WHERE datname=current_database()
                     AND usename=current_user AND wait_event_type='Lock'
                     AND query LIKE '%hiroute.observation_query.fence%'",
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            if waiting >= 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("Tx3 must queue on the advisory deletion fence before touching meta tuple lock");

    // Unblock Tx2 so it reaches ingest::refresh (FOR NO KEY UPDATE), then release Tx1.
    stream_blocker.rollback().await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    tx1.commit().await.unwrap();

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tx2.await.unwrap().unwrap();
        tx3.await.unwrap().unwrap();
    })
    .await
    .expect("exclusive fence queued before Tx2 projection must not deadlock");

    let row = observer
        .query_one(
            "SELECT revision, (SELECT count(*) FROM tier1_event WHERE workspace=$1)
             FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2",
            &[&W, &E],
        )
        .await
        .unwrap();
    assert_eq!((row.get::<_, i64>(0), row.get::<_, i64>(1)), (2, 34));
}

#[path = "tier1_postgres/shadow.rs"]
mod shadow;
