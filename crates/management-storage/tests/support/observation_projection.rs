//! Projection retries reuse safe facts while retaining all historical accounting.
use super::*;

fn nonce() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires isolated PG16.16 and the direct Gateway usage input"]
async fn incremental_projection_skips_old_fact_inserts_and_backfills_missing_facts() {
    let suffix = nonce();
    let epoch = format!("projection-incremental-{suffix}");
    let baseline = format!("projection-baseline-{suffix}");
    let (pg, _) = fixture().await;
    let mut input = records(&epoch);
    let request = input[0].request_id.clone();
    input.retain(|r| r.request_id == request);
    input.sort_by_key(|r| r.sequence);
    assert!(input.len() >= 4);
    let split = input.len() / 2;
    pg.commit_direct_tier1_batch(
        WorkspaceId::DEFAULT,
        &epoch,
        &batch(&epoch, input[..split].to_vec()),
    )
    .await
    .unwrap();
    let complete = input
        .iter()
        .cloned()
        .map(|mut r| {
            r.bundle_version.as_mut().unwrap().control_epoch = baseline.clone();
            r
        })
        .collect::<Vec<_>>();
    pg.commit_direct_tier1_batch(WorkspaceId::DEFAULT, &baseline, &batch(&baseline, complete))
        .await
        .unwrap();
    let manifest: Value = serde_json::from_slice(
        &std::fs::read(std::env::var("HIROUTE_PG_FIXTURE_MANIFEST").unwrap()).unwrap(),
    )
    .unwrap();
    let migrate: PgConfig = serde_json::from_slice(
        &std::fs::read(manifest["configs"]["migrate"].as_str().unwrap()).unwrap(),
    )
    .unwrap();
    let owner = PgPool::open(migrate).await.unwrap();
    let admin = owner.get().await.unwrap();
    // Simulate a previously retained Tier 1 fact whose projection is absent.
    let removed = admin.execute(
        "DELETE FROM observation_query_fact WHERE id=(SELECT min(id) FROM observation_query_fact WHERE workspace=$1 AND control_epoch=$2)",
        &[&WorkspaceId::DEFAULT,&epoch],
    ).await.unwrap();
    assert_eq!(removed, 1);
    // BEFORE INSERT executes even for INSERT .. ON CONFLICT DO NOTHING. This
    // makes the regression fail if a later batch retries any old safe-fact write.
    let guard = format!("projection_guard_{suffix}");
    admin.batch_execute(&format!(
        "CREATE FUNCTION hiroute.{guard}() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           IF NEW.control_epoch='{epoch}' AND EXISTS(
             SELECT 1 FROM observation_query_fact WHERE stream_id=NEW.stream_id AND sequence=NEW.sequence)
           THEN RAISE EXCEPTION 'redundant safe-fact insert'; END IF;
           RETURN NEW;
         END $$;
         CREATE TRIGGER {guard} BEFORE INSERT ON observation_query_fact
           FOR EACH ROW EXECUTE FUNCTION hiroute.{guard}()"
    )).await.unwrap();
    let result = pg
        .commit_direct_tier1_batch(
            WorkspaceId::DEFAULT,
            &epoch,
            &batch(&epoch, input[split..].to_vec()),
        )
        .await;
    admin
        .batch_execute(&format!(
            "DROP TRIGGER {guard} ON observation_query_fact; DROP FUNCTION hiroute.{guard}()"
        ))
        .await
        .unwrap();
    result.unwrap();
    let count: i64 = admin
        .query_one(
            "SELECT count(*) FROM observation_query_fact WHERE workspace=$1 AND control_epoch=$2",
            &[&WorkspaceId::DEFAULT, &epoch],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(count as usize, input.len());
    let same: bool = admin.query_one(
        "SELECT (a.summary,a.valuation,a.billing,a.timeline_facts,a.receipt,a.facts_completeness)
              IS NOT DISTINCT FROM
                (b.summary,b.valuation,b.billing,b.timeline_facts,b.receipt,b.facts_completeness)
         FROM observation_query_request a JOIN observation_query_request b
           ON a.workspace=b.workspace AND a.request_id=b.request_id
         WHERE a.workspace=$1 AND a.control_epoch=$2 AND b.control_epoch=$3 AND a.request_id=$4",
        &[&WorkspaceId::DEFAULT,&epoch,&baseline,&request],
    ).await.unwrap().get(0);
    assert!(
        same,
        "split batches must match the complete-history projection"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires isolated PG16.16 and the direct Gateway usage input"]
async fn historical_session_tombstone_blocks_projection_after_a_fresh_late_record() {
    use sha2::{Digest, Sha256};
    let epoch = format!("projection-historical-session-{}", nonce());
    let (pg, _) = fixture().await;
    let mut input = records(&epoch);
    let request = input[0].request_id.clone();
    input.retain(|r| r.request_id == request);
    input.sort_by_key(|r| r.sequence);
    let first = &input[0];
    let fact = project_execution_payload(&first.envelope).unwrap();
    let cutoff = fact.occurred_at_ms().unwrap();
    let session = fact.correlation.conversation_id.to_string();
    pg.commit_direct_tier1_batch(
        WorkspaceId::DEFAULT,
        &epoch,
        &batch(&epoch, vec![first.clone()]),
    )
    .await
    .unwrap();
    let manifest: Value = serde_json::from_slice(
        &std::fs::read(std::env::var("HIROUTE_PG_FIXTURE_MANIFEST").unwrap()).unwrap(),
    )
    .unwrap();
    let migrate: PgConfig = serde_json::from_slice(
        &std::fs::read(manifest["configs"]["migrate"].as_str().unwrap()).unwrap(),
    )
    .unwrap();
    let owner = PgPool::open(migrate).await.unwrap();
    let admin = owner.get().await.unwrap();
    // Simulate Tier 1 history predating the query indexes and a session
    // deletion that has not yet encountered this request's retained raw event.
    admin
        .execute(
            "DELETE FROM observation_query_fact WHERE workspace=$1 AND control_epoch=$2",
            &[&WorkspaceId::DEFAULT, &epoch],
        )
        .await
        .unwrap();
    admin
        .execute(
            "DELETE FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2",
            &[&WorkspaceId::DEFAULT, &epoch],
        )
        .await
        .unwrap();
    admin.execute(
        "INSERT INTO observation_query_session_tombstone(workspace,control_epoch,session_id,content_only,delete_rollups,deleted_at_ms,through_ms)
         VALUES($1,$2,$3,false,false,$4,$4)",
        &[&WorkspaceId::DEFAULT,&epoch,&session,&cutoff],
    ).await.unwrap();
    let mut fresh = input.last().unwrap().clone();
    assert_ne!(fresh.sequence, first.sequence);
    let mut body: Value = serde_json::from_slice(&fresh.envelope).unwrap();
    body["occurred_at_unix_nanos"] = serde_json::json!((cutoff as u64 + 1000) * 1_000_000);
    fresh.envelope = serde_json::to_vec(&body).unwrap();
    fresh.envelope_sha256 = Sha256::digest(&fresh.envelope).to_vec();
    // This event itself is beyond the session cutoff. The retained old event
    // must still trigger erasure before the combined history is projected.
    pg.commit_direct_tier1_batch(WorkspaceId::DEFAULT, &epoch, &batch(&epoch, vec![fresh]))
        .await
        .unwrap();
    let row = admin.query_one(
        "SELECT (SELECT count(*) FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2),
                (SELECT count(*) FROM observation_query_fact WHERE workspace=$1 AND control_epoch=$2),
                (SELECT count(*) FROM observation_query_tombstone WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3),
                COALESCE(sum(octet_length(e.record)),0)::bigint
         FROM tier1_event e JOIN tier1_stream s ON s.id=e.stream_id
         WHERE s.workspace=$1 AND s.control_epoch=$2 AND e.request_id=$3",
        &[&WorkspaceId::DEFAULT,&epoch,&request],
    ).await.unwrap();
    assert_eq!(row.get::<_, i64>(0), 0);
    assert_eq!(row.get::<_, i64>(1), 0);
    assert_eq!(row.get::<_, i64>(2), 1);
    assert_eq!(row.get::<_, i64>(3), 0);
}

/// Two concurrent producers deliver separate requests for the same session.
/// Every committed transaction must contribute exactly once to the shared
/// revision and leave the numeric and session projections consistent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires isolated PG16.16 and the direct Gateway usage input"]
async fn concurrent_same_session_batches_publish_consistent_receipts() {
    let epoch = format!("shared-session-{}", nonce());
    let (pg, _) = fixture().await;
    let original = records(&epoch);
    let source = &original[0].request_id;
    let start = project_execution_payload(&original[0].envelope)
        .unwrap()
        .occurred_at_ms()
        .unwrap();
    let ws = WorkspaceId::DEFAULT;
    let make = |index: i64| {
        let request = format!("shared-{index}");
        let items =
            observation_replay::new_request(&original, source, &request, start + 1000 * index);
        assert!(items.len() <= 32);
        batch(&epoch, items)
    };
    let count = 24;
    let mut events = 0_i64;
    for i in (0..count).step_by(2) {
        let a = make(i);
        let b = make(i + 1);
        events += (a.records.len() + b.records.len()) as i64;
        let (one, two) = tokio::join!(
            pg.commit_direct_tier1_batch(ws, &epoch, &a),
            pg.commit_direct_tier1_batch(ws, &epoch, &b),
        );
        assert_eq!(one.unwrap().batch_id, a.batch_id);
        assert_eq!(two.unwrap().batch_id, b.batch_id);
    }
    let db = pg.get().await.unwrap();
    let row = db.query_one(
        "SELECT revision,
         (SELECT count(receipt_id) FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2),
         (SELECT count(*) FROM observation_query_legacy_session WHERE workspace=$1 AND control_epoch=$2 AND facts_completeness='complete'),
         (SELECT count(*) FROM observation_query_fact WHERE workspace=$1 AND control_epoch=$2),
         (SELECT count(*) FROM observation_query_numeric_dirty WHERE workspace=$1 AND control_epoch=$2),
         (SELECT count(*) FROM observation_query_numeric_version WHERE workspace=$1 AND control_epoch=$2 AND superseded_at IS NULL)
         FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2",
         &[&ws,&epoch],
    ).await.unwrap();
    for (column, expected) in [count, count, 1, events, 0, count].into_iter().enumerate() {
        assert_eq!(row.get::<_, i64>(column), expected, "column {column}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires isolated PG16.16 and the direct Gateway usage input"]
async fn staged_facts_wait_without_writing_request_rows_or_leaking_to_readers() {
    use std::time::Duration;
    let epoch = format!("prepared-{}", nonce());
    let (_, mut config) = fixture().await;
    config.pool_max_size = 4;
    config.statement_timeout_ms = 10000;
    let pool = PgPool::open(config).await.unwrap();
    let ws = WorkspaceId::DEFAULT;
    let observer = pool.get().await.unwrap();
    observer
        .execute(
            "INSERT INTO observation_query_meta(workspace,control_epoch) VALUES($1,$2)",
            &[&ws, &epoch],
        )
        .await
        .unwrap();
    let mut blocker = pool.get().await.unwrap();
    let gate = blocker.transaction().await.unwrap();
    gate.query_one(
        "SELECT revision FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2 FOR NO KEY UPDATE",
        &[&ws,&epoch],
    ).await.unwrap();
    let input = records(&epoch);
    let first = &input[0];
    let start = project_execution_payload(&first.envelope)
        .unwrap()
        .occurred_at_ms()
        .unwrap();
    let mut writers = Vec::new();
    for id in ["preparing-a", "preparing-b"] {
        let batch = batch(
            &epoch,
            observation_replay::new_request(&input, &first.request_id, id, start),
        );
        let pool = pool.clone();
        let epoch = epoch.clone();
        writers.push(tokio::spawn(async move {
            pool.commit_direct_tier1_batch(ws, &epoch, &batch).await
        }));
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let row=observer.query_one(
                "SELECT count(*), count(*) FILTER (WHERE EXISTS(
                     SELECT 1 FROM pg_locks l WHERE l.pid=a.pid AND l.granted
                       AND l.relation='observation_query_request'::regclass AND l.mode='RowExclusiveLock'))
                 FROM pg_stat_activity a WHERE a.datname=current_database() AND a.usename=current_user
                   AND a.wait_event_type='Lock' AND a.query LIKE '%observation_query_meta%FOR NO KEY UPDATE%'
                   AND EXISTS(SELECT 1 FROM pg_locks l WHERE l.pid=a.pid AND l.granted
                     AND l.relation='observation_query_fact'::regclass AND l.mode='RowExclusiveLock')",
                &[],
            ).await.unwrap();
            if row.get::<_,i64>(0)==2 {
                assert_eq!(row.get::<_,i64>(1),0,"no request IDs or numeric triggers before publication");
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }).await.expect("both writers must stage facts before waiting for the metadata row");
    let row = observer.query_one(
        "SELECT revision,(SELECT count(*) FROM observation_query_fact WHERE workspace=$1 AND control_epoch=$2),
         (SELECT count(*) FROM tier1_event WHERE workspace=$1 AND control_epoch=$2)
         FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2",
        &[&ws,&epoch],
    ).await.unwrap();
    for col in 0..3 {
        assert_eq!(row.get::<_, i64>(col), 0);
    }
    gate.commit().await.unwrap();
    for writer in writers {
        writer.await.unwrap().unwrap();
    }
    let row=observer.query_one(
        "SELECT revision,(SELECT count(receipt_id) FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2)
         FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2", &[&ws,&epoch],
    ).await.unwrap();
    assert_eq!((row.get::<_, i64>(0), row.get::<_, i64>(1)), (2, 2));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires isolated PG16.16 and the direct Gateway usage input"]
async fn projection_flushes_keep_one_revision_and_roll_back_on_a_late_conflict() {
    let epoch = format!("flush-{}", nonce());
    let (pool, _) = fixture().await;
    let original = records(&epoch);
    let source = &original[0].request_id;
    let first = project_execution_payload(&original[0].envelope).unwrap();
    let start = first.occurred_at_ms().unwrap();
    let other = original
        .iter()
        .find(|record| {
            project_execution_payload(&record.envelope)
                .unwrap()
                .correlation
                .conversation_id
                != first.correlation.conversation_id
        })
        .unwrap();
    let other_session = project_execution_payload(&other.envelope)
        .unwrap()
        .correlation
        .conversation_id
        .to_string();
    let ws = WorkspaceId::DEFAULT;
    let db = pool.get().await.unwrap();
    // The first 32 requests are written before the last session conflicts.
    // They must still belong to the same transaction as the failing update.
    let input = (0..33)
        .flat_map(|i| {
            let src = if i == 32 { &other.request_id } else { source };
            observation_replay::new_request(
                &original,
                src,
                &format!("flush-{i:02}"),
                start + i * 1000,
            )
        })
        .collect();
    let report = batch(&epoch, input);
    db.execute(
        "INSERT INTO observation_query_legacy_session(workspace,control_epoch,session_id,agent_id,correlation,started_at_ms,updated_at_ms,facts_completeness,content_completeness)
         VALUES($1,$2,$3,'','incompatible',1,1,'unknown','unknown')",
        &[&ws,&epoch,&other_session],
    ).await.unwrap();
    assert!(matches!(
        pool.commit_direct_tier1_batch(ws, &epoch, &report).await,
        Err(hiroute_management_storage::tier1::ReportError::DataLoss)
    ));
    let row=db.query_one(
        "SELECT (SELECT count(*) FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2),
                (SELECT count(*) FROM tier1_event WHERE workspace=$1 AND control_epoch=$2),
                (SELECT count(*) FROM observation_query_numeric_dirty WHERE workspace=$1 AND control_epoch=$2)",
        &[&ws,&epoch],
    ).await.unwrap();
    for i in 0..3 {
        assert_eq!(row.get::<_, i64>(i), 0);
    }
    db.execute("DELETE FROM observation_query_legacy_session WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3",
               &[&ws,&epoch,&other_session]).await.unwrap();
    pool.commit_direct_tier1_batch(ws, &epoch, &report)
        .await
        .unwrap();
    let row=db.query_one(
        "SELECT revision,numeric_revision,
                (SELECT array_agg(request_id ORDER BY id) FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND receipt_id IS NOT NULL),
                (SELECT count(*) FROM observation_query_numeric_version WHERE workspace=$1 AND control_epoch=$2 AND e=1)
         FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2", &[&ws,&epoch],
    ).await.unwrap();
    assert_eq!(
        (
            row.get::<_, i64>(0),
            row.get::<_, i64>(1),
            row.get::<_, i64>(3)
        ),
        (1, 1, 33)
    );
    assert_eq!(
        row.get::<_, Vec<String>>(2),
        (0..33).map(|i| format!("flush-{i:02}")).collect::<Vec<_>>()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires isolated PG16.16 and the direct Gateway usage input"]
async fn oversized_projection_flush_does_not_reject_valid_history() {
    use sha2::{Digest, Sha256};
    let epoch = format!("large-projection-{}", nonce());
    let (_, mut config) = fixture().await;
    config.statement_timeout_ms = 15000;
    let pg = PgPool::open(config).await.unwrap();
    let input = records(&epoch);
    let first = &input[0];
    let start = project_execution_payload(&first.envelope)
        .unwrap()
        .occurred_at_ms()
        .unwrap();
    let mut rows = observation_replay::new_request(&input, &first.request_id, "large-a", start);
    let sample = rows
        .iter()
        .find(|r| {
            matches!(
                project_execution_payload(&r.envelope).unwrap().fact,
                ExecutionFactV1::RuntimeState { .. }
            )
        })
        .unwrap()
        .clone();
    let bytes = serde_json::to_vec(&project_execution_payload(&sample.envelope).unwrap())
        .unwrap()
        .len();
    let terminal = rows.pop().unwrap();
    assert!(matches!(
        project_execution_payload(&terminal.envelope).unwrap().fact,
        ExecutionFactV1::RequestFinished { .. }
    ));
    for mut row in std::iter::repeat_n(sample, 4 * 1024 * 1024 / bytes + 64).chain([terminal]) {
        row.sequence = rows.len() as u64 + 1;
        row.event_id = format!("large-event-{}", row.sequence);
        let mut body: Value = serde_json::from_slice(&row.envelope).unwrap();
        body["sequence"] = row.sequence.into();
        body["event_id"] = row.event_id.clone().into();
        row.envelope = serde_json::to_vec(&body).unwrap();
        row.envelope_sha256 = Sha256::digest(&row.envelope).to_vec();
        rows.push(row);
    }
    rows.extend(observation_replay::new_request(
        &input,
        &first.request_id,
        "large-b",
        start + 1000,
    ));
    let ws = WorkspaceId::DEFAULT;
    pg.commit_direct_tier1_batch(ws, &epoch, &batch(&epoch, rows))
        .await
        .unwrap();
    let row=pg.get().await.unwrap().query_one(
        "SELECT count(receipt_id),max(octet_length(timeline_facts)),array_agg(request_id ORDER BY id)
         FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2", &[&ws,&epoch],
    ).await.unwrap();
    assert_eq!(row.get::<_, i64>(0), 2);
    assert!(row.get::<_, i32>(1) > 4 * 1024 * 1024);
    assert_eq!(row.get::<_, Vec<String>>(2), ["large-a", "large-b"]);
}
