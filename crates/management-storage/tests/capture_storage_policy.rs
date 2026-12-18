//! Policy changes use real PostgreSQL row locks, retained bytes and reader fences.
#[allow(dead_code)]
#[path = "repository/common.rs"]
mod common;
#[path = "support/capture_storage_expiry.rs"]
mod expiry;
#[path = "support/upstream_wire_receive.rs"]
mod upstream_wire_receive;
#[path = "support/capture_storage_wal.rs"]
mod wal;

use hiroute_domain::*;
use hiroute_management_storage::{PgPool, observation_query::PgObservationStore};
use hiroute_observation::DigestAuthority;
use std::sync::Arc;

const MIB: u64 = 1024 * 1024;
const DAY: i64 = 86_400_000;

async fn setup(name: &str) -> (PgPool, PgObservationStore, WorkspaceId, String) {
    let fixture = common::Fixture::load_native();
    fixture.control("start");
    let migrate = PgPool::open(fixture.config("migrate")).await.unwrap();
    migrate
        .bootstrap_gateway_sync("hiroute_runtime")
        .await
        .unwrap();
    migrate.install_tier1_schema().await.unwrap();
    migrate.install_observation_query_schema().await.unwrap();
    let pool = PgPool::open(fixture.config("runtime")).await.unwrap();
    let workspace = common::workspace();
    let epoch = format!("capture-storage-{name}-{workspace}");
    let store = PgObservationStore::from_pool(
        pool.clone(),
        epoch.clone(),
        Arc::new(DigestAuthority::new([73; 32])),
    )
    .unwrap();
    (pool, store, workspace, epoch)
}

fn reader(workspace: &WorkspaceId, now: i64) -> ObservationReaderContext {
    ObservationReaderContext::local_user(
        workspace.clone(),
        "capture-storage-owner".into(),
        0,
        now + DAY,
        true,
        false,
    )
    .unwrap()
}

async fn request(
    pool: &PgPool,
    workspace: &WorkspaceId,
    epoch: &str,
    id: &str,
    started: i64,
    body: &[u8],
) {
    let db = pool.get().await.unwrap();
    db.execute("INSERT INTO observation_query_request(workspace,control_epoch,request_id,session_id,turn_id,facts_completeness,started_at_ms,updated_at_ms,summary) VALUES($1,$2,$3,'capture-storage-session','capture-turn','complete',$4,$4,'{}')", &[&workspace.as_str(),&epoch,&id,&started]).await.unwrap();
    db.execute("INSERT INTO observation_upstream_wire(workspace,control_epoch,request_id,attempt_ordinal,capture_id,digest,source_bundle,body,expires_at_ms) VALUES($1,$2,$3,1,$3,$4,''::bytea,$5,$6)", &[&workspace.as_str(),&epoch,&id,&CanonicalDigest::of_bytes(body).as_str(),&body,&(started+7*DAY)]).await.unwrap();
}

fn legacy_upload(id: &str, bytes: &[u8]) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "schema_version": "hiroute.upstream-wire-capture/v1",
        "request_id": id,
        "attempt_ordinal": 1,
        "upstream_protocol": "responses",
        "profile_digest": "test-profile",
        "streaming": true,
        "request": {"bytes": bytes, "observed_bytes": bytes.len(), "complete": true, "truncated": false},
        "response": {"bytes": [0, 128, 255], "observed_bytes": 700, "complete": false, "truncated": true},
        "response_status": 200,
    })).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an exclusive owned native PostgreSQL fixture"]
async fn capture_storage_capacity_changes_are_persistent_conflict_checked_and_non_destructive() {
    let (pool, store, workspace, epoch) = setup("capacity").await;
    let now = 3 * DAY;
    let reader = reader(&workspace, now);
    let principal = ObservationPrincipalV1::local_user(workspace.clone());
    let initial = store.capture_storage_status(&reader, now).unwrap();
    assert_eq!(initial.capacity_bytes, 512 * MIB);
    assert_eq!(initial.retention_days, 7);
    assert!(matches!(
        store.set_capture_storage_policy(
            &reader,
            &ObservationPrincipalV1::facts_only(workspace.clone()),
            0,
            MIB,
            7,
            now
        ),
        Err(ObservationQueryError::Unauthorized)
    ));
    assert!(matches!(
        store.set_capture_storage_policy(&reader, &principal, 0, MIB - 1, 7, now),
        Err(ObservationQueryError::InvalidQuery)
    ));
    let configured = store
        .set_capture_storage_policy(&reader, &principal, 0, 2 * MIB, 7, now)
        .unwrap();
    assert_eq!(configured.revision, 1);
    let body = vec![17; (MIB + 8) as usize];
    request(
        &pool,
        &workspace,
        &epoch,
        "capture-storage-retained",
        now,
        &body,
    )
    .await;
    let reduced = store
        .set_capture_storage_policy(&reader, &principal, 1, MIB, 7, now)
        .unwrap();
    assert_eq!(reduced.retained_bytes, MIB + 8);
    assert_eq!(
        serde_json::to_value(reduced.capacity_state).unwrap(),
        "blocked"
    );
    assert!(matches!(
        store.set_capture_storage_policy(&reader, &principal, 1, 3 * MIB, 7, now),
        Err(ObservationQueryError::RevisionConflict)
    ));
    let reopened = PgObservationStore::from_pool(
        pool.clone(),
        epoch.clone(),
        Arc::new(DigestAuthority::new([73; 32])),
    )
    .unwrap();
    assert_eq!(
        reopened
            .capture_storage_status(&reader, now)
            .unwrap()
            .capacity_bytes,
        MIB
    );
    let db = pool.get().await.unwrap();
    let error = db.execute("INSERT INTO observation_upstream_wire(workspace,control_epoch,request_id,attempt_ordinal,capture_id,digest,source_bundle,body,expires_at_ms) VALUES($1,$2,'capture-storage-retained',2,'capacity-second','unused',''::bytea,'x'::bytea,$3)", &[&workspace.as_str(),&epoch,&(now+DAY)]).await.unwrap_err();
    assert_eq!(
        error.as_db_error().unwrap().constraint(),
        Some("observation_tier2_retained_capacity")
    );
    let raised = store
        .set_capture_storage_policy(&reader, &principal, 2, 2 * MIB, 7, now)
        .unwrap();
    assert_eq!(raised.retained_bytes, MIB + 8);
    assert_eq!(
        serde_json::to_value(raised.capacity_state).unwrap(),
        "available"
    );
    // The largest capacity that leaves at most 10% free at this retained size.
    let near_capacity = raised.retained_bytes * 10 / 9;
    let mut revision = raised.revision;
    for (capacity, expected) in [
        (near_capacity + 1, "available"),
        (near_capacity, "near_capacity"),
        (raised.retained_bytes, "blocked"),
    ] {
        let status = store
            .set_capture_storage_policy(&reader, &principal, revision, capacity, 7, now)
            .unwrap();
        assert_eq!(status.retained_bytes, raised.retained_bytes);
        assert_eq!(
            serde_json::to_value(status.capacity_state).unwrap(),
            expected
        );
        revision = status.revision;
    }
    db.execute(
        "DELETE FROM observation_upstream_wire WHERE workspace=$1 AND control_epoch=$2",
        &[&workspace.as_str(), &epoch],
    )
    .await
    .unwrap();
    assert_eq!(
        store
            .capture_storage_status(&reader, now)
            .unwrap()
            .retained_bytes,
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an exclusive owned native PostgreSQL fixture"]
async fn capture_storage_shortened_retention_hides_immediately_never_revives_and_cleans_in_batches()
{
    let (pool, store, workspace, epoch) = setup("retention").await;
    let now = 4 * DAY;
    let reader = reader(&workspace, now);
    let principal = ObservationPrincipalV1::local_user(workspace.clone());
    let legacy_size = legacy_upload("capture-retention-00", &[]).len() as u64;
    for index in 0..65 {
        let id = format!("capture-retention-{index:02}");
        request(
            &pool,
            &workspace,
            &epoch,
            &id,
            now - 2 * DAY,
            &legacy_upload(&id, &[]),
        )
        .await;
    }
    let extra_body = b"second physical attempt on first request";
    let db = pool.get().await.unwrap();
    db.execute(
        "INSERT INTO observation_upstream_wire(workspace,control_epoch,request_id,attempt_ordinal,
             capture_id,digest,source_bundle,body,expires_at_ms)
         VALUES($1,$2,'capture-retention-00',2,'extra-attempt','unused',''::bytea,$3,$4)",
        &[&workspace.as_str(), &epoch, &&extra_body[..], &(now + DAY)],
    )
    .await
    .unwrap();
    drop(db);
    let id = LogicalRequestId::parse("capture-retention-00").unwrap();
    assert_eq!(
        store
            .upstream_wire_captures(&reader, &id, None, 1, now)
            .unwrap()
            .attempts
            .len(),
        1
    );
    let shortened = store
        .set_capture_storage_policy(&reader, &principal, 0, MIB, 1, now)
        .unwrap();
    assert!(shortened.cleanup_pending);
    assert!(
        store
            .upstream_wire_captures(&reader, &id, None, 1, now)
            .unwrap()
            .attempts
            .is_empty()
    );
    let raised = store
        .set_capture_storage_policy(&reader, &principal, 1, MIB, 7, now)
        .unwrap();
    assert!(raised.cleanup_pending);
    assert!(
        store
            .upstream_wire_captures(&reader, &id, None, 1, now)
            .unwrap()
            .attempts
            .is_empty(),
        "expired content must stay hidden when retention is raised before physical cleanup"
    );
    assert!(matches!(
        store.cleanup_capture_storage(&reader, &principal, 1, now),
        Err(ObservationQueryError::RevisionConflict)
    ));
    let first = store
        .cleanup_capture_storage(&reader, &principal, 2, now)
        .unwrap();
    assert!(first.cleanup_pending);
    assert_eq!(first.retained_bytes, legacy_size);
    assert_eq!(
        first.last_cleanup_bytes,
        64 * legacy_size + extra_body.len() as u64
    );
    let final_pass = store
        .cleanup_capture_storage(&reader, &principal, 2, now)
        .unwrap();
    assert!(!final_pass.cleanup_pending);
    assert_eq!(final_pass.retained_bytes, 0);
    let db = pool.get().await.unwrap();
    let facts: i64 = db.query_one("SELECT count(*) FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2", &[&workspace.as_str(),&epoch]).await.unwrap().get(0);
    assert_eq!(facts, 65, "capture retention preserves request facts");
    let deleted: i64 = db.query_one("SELECT count(*) FROM observation_query_tombstone WHERE workspace=$1 AND control_epoch=$2 AND content_only", &[&workspace.as_str(),&epoch]).await.unwrap().get(0);
    assert_eq!(
        deleted, 0,
        "policy expiry must leave all Tier 1 requests writable"
    );
    let reserved: i64 = db.query_one("SELECT count(*) FROM observation_capture_expired_wire WHERE workspace=$1 AND control_epoch=$2", &[&workspace.as_str(),&epoch]).await.unwrap().get(0);
    assert_eq!(
        reserved, 66,
        "late uploads remain fenced at the attempt coordinate"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an exclusive owned native PostgreSQL fixture"]
async fn capture_storage_longer_policy_preserves_and_cleans_original_capture_deadlines() {
    let (pool, store, workspace, epoch) = setup("original-deadline").await;
    let started = 4 * DAY;
    let expires = started + DAY;
    let owner = ObservationPrincipalV1::local_user(workspace.clone());
    let original_reader = reader(&workspace, started);
    store
        .set_capture_storage_policy(&original_reader, &owner, 0, MIB, 1, started)
        .unwrap();
    for id in [
        "deadline-wire",
        "deadline-tier2",
        "deadline-content",
        "deadline-stage",
    ] {
        request(
            &pool,
            &workspace,
            &epoch,
            id,
            started,
            &legacy_upload(id, &[]),
        )
        .await;
    }
    let db = pool.get().await.unwrap();
    // These represent rows originally admitted under the one-day policy. Each
    // source is isolated so a sibling source cannot accidentally select it.
    db.execute("UPDATE observation_upstream_wire SET expires_at_ms=$3 WHERE workspace=$1 AND control_epoch=$2", &[&workspace.as_str(),&epoch,&expires]).await.unwrap();
    db.execute("DELETE FROM observation_upstream_wire WHERE workspace=$1 AND control_epoch=$2 AND request_id IN ('deadline-tier2','deadline-content','deadline-stage')", &[&workspace.as_str(),&epoch]).await.unwrap();
    db.execute("INSERT INTO observation_tier2_capture(workspace,control_epoch,request_id,direction,fork_id,producer_id,producer_epoch,stream_id,begin_sequence,metadata,bundle,expires_at_ms) VALUES($1,$2,'deadline-tier2','request_input','deadline-fork','deadline-producer','deadline-epoch','deadline-stream',1,'{}',''::bytea,$3)", &[&workspace.as_str(),&epoch,&expires]).await.unwrap();
    db.execute("INSERT INTO observation_tier2_part(workspace,control_epoch,request_id,content_id,metadata,expires_at_ms) VALUES($1,$2,'deadline-tier2','deadline-part','{}',$3),($1,$2,'deadline-stage','stage-only','{}',$3)", &[&workspace.as_str(),&epoch,&expires]).await.unwrap();
    db.execute("INSERT INTO observation_tier2_chunk(workspace,control_epoch,request_id,content_id,ordinal,body,sha256) VALUES($1,$2,'deadline-tier2','deadline-part',0,'xx'::bytea,'fixture'),($1,$2,'deadline-stage','stage-only',0,'yyy'::bytea,'fixture')", &[&workspace.as_str(),&epoch]).await.unwrap();
    db.execute("INSERT INTO observation_query_content(workspace,control_epoch,request_id,content_id,page,expires_at_ms) VALUES($1,$2,'deadline-content','deadline-content-part','{}',$3)", &[&workspace.as_str(),&epoch,&expires]).await.unwrap();
    drop(db);
    let wire_request = LogicalRequestId::parse("deadline-wire").unwrap();
    assert_eq!(
        store
            .upstream_wire_captures(&original_reader, &wire_request, None, 1, started)
            .unwrap()
            .attempts
            .len(),
        1
    );
    let extended = store
        .set_capture_storage_policy(&original_reader, &owner, 1, MIB, 7, started + DAY / 2)
        .unwrap();
    assert!(!extended.cleanup_pending);
    let after = expires + 1;
    let renewed_reader = reader(&workspace, after);
    let expired = store
        .capture_storage_status(&renewed_reader, after)
        .unwrap();
    assert!(
        expired.cleanup_pending,
        "the original row deadlines expire before the longer current policy"
    );
    let accounted_bytes = legacy_upload("deadline-wire", &[]).len() as u64 + 5;
    assert_eq!(expired.retained_bytes, accounted_bytes);
    assert!(
        store
            .upstream_wire_captures(&renewed_reader, &wire_request, None, 1, after)
            .unwrap()
            .attempts
            .is_empty()
    );
    let cleaned = store
        .cleanup_capture_storage(&renewed_reader, &owner, 2, after)
        .unwrap();
    assert!(!cleaned.cleanup_pending);
    assert_eq!(cleaned.retained_bytes, 0);
    assert_eq!(cleaned.last_cleanup_bytes, accounted_bytes);
    let db = pool.get().await.unwrap();
    let counts = db.query_one("SELECT (SELECT count(*) FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2),(SELECT count(*) FROM observation_query_tombstone WHERE workspace=$1 AND control_epoch=$2 AND content_only),(SELECT count(*) FROM observation_tier2_capture WHERE workspace=$1 AND control_epoch=$2),(SELECT count(*) FROM observation_query_content WHERE workspace=$1 AND control_epoch=$2)", &[&workspace.as_str(),&epoch]).await.unwrap();
    assert_eq!(counts.get::<_, i64>(0), 4);
    assert_eq!(counts.get::<_, i64>(1), 0);
    assert_eq!(counts.get::<_, i64>(2), 0);
    assert_eq!(counts.get::<_, i64>(3), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an exclusive owned native PostgreSQL fixture"]
async fn upstream_wire_compaction_preserves_read_and_reclaims_only_the_stored_delta() {
    let (pool, store, workspace, epoch) = setup("wire-compaction").await;
    let now = 4 * DAY;
    let reader = reader(&workspace, now);
    let owner = ObservationPrincipalV1::local_user(workspace.clone());
    let id = LogicalRequestId::parse("wire-compaction-target").unwrap();
    let other = "wire-compaction-legacy";
    let raw = vec![255; MIB as usize / 4];
    let upload = legacy_upload(id.as_str(), &raw);
    let other_upload = legacy_upload(other, &[]);
    request(&pool, &workspace, &epoch, id.as_str(), now, &upload).await;
    request(&pool, &workspace, &epoch, other, now, &other_upload).await;
    let original = store
        .upstream_wire_captures(&reader, &id, None, 1, now)
        .unwrap()
        .attempts
        .remove(0);
    let original_charge = (upload.len() + other_upload.len()) as u64;
    assert!(original_charge > MIB);
    assert_eq!(
        store
            .set_capture_storage_policy(&reader, &owner, 0, MIB, 7, now)
            .unwrap()
            .retained_bytes,
        original_charge
    );
    assert!(matches!(
        store.compact_upstream_wire_capture(
            &reader,
            &ObservationPrincipalV1::facts_only(workspace.clone()),
            &id,
            1,
            now
        ),
        Err(ObservationQueryError::Unauthorized)
    ));

    let db = pool.get().await.unwrap();
    let snapshot = || async {
        db.query_one(
            "SELECT capture_id,digest,source_bundle,expires_at_ms,body FROM observation_upstream_wire
             WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND attempt_ordinal=1",
            &[&workspace.as_str(), &epoch, &id.as_str()],
        ).await.unwrap()
    };
    let before = snapshot().await;
    assert_eq!(before.get::<_, Vec<u8>>(4), upload);
    // Force the transactional accounting update to fail after the body UPDATE.
    let set_usage = |bytes: i64| {
        let db = &db;
        let workspace = &workspace;
        let epoch = &epoch;
        async move {
            db.execute(
                "UPDATE observation_tier2_usage SET retained_bytes=$3 WHERE workspace=$1 AND control_epoch=$2",
                &[&workspace.as_str(), &epoch, &bytes],
            ).await.unwrap()
        }
    };
    assert_eq!(set_usage(0).await, 1);
    assert!(matches!(
        store.compact_upstream_wire_capture(&reader, &owner, &id, 1, now),
        Err(ObservationQueryError::Corrupt)
    ));
    assert_eq!(snapshot().await.get::<_, Vec<u8>>(4), upload);
    assert_eq!(set_usage(original_charge as i64).await, 1);

    assert!(
        store
            .compact_upstream_wire_capture(&reader, &owner, &id, 1, now)
            .unwrap()
    );
    assert!(
        !store
            .compact_upstream_wire_capture(&reader, &owner, &id, 1, now)
            .unwrap()
    );

    let after = snapshot().await;
    for column in [0, 1] {
        assert_eq!(
            before.get::<_, String>(column),
            after.get::<_, String>(column)
        );
    }
    assert_eq!(before.get::<_, Vec<u8>>(2), after.get::<_, Vec<u8>>(2));
    assert_eq!(before.get::<_, i64>(3), after.get::<_, i64>(3));
    let stored_len = after.get::<_, Vec<u8>>(4).len();
    assert!(stored_len < raw.len());
    eprintln!(
        "wire capture fixture stored_bytes={stored_len} retained_raw_bytes={} upload_json_bytes={}",
        raw.len() + 3,
        upload.len(),
    );
    assert_eq!(
        store
            .capture_storage_status(&reader, now)
            .unwrap()
            .retained_bytes,
        (stored_len + other_upload.len()) as u64
    );
    let reopened = PgObservationStore::from_pool(
        pool.clone(),
        epoch.clone(),
        Arc::new(DigestAuthority::new([73; 32])),
    )
    .unwrap();
    let compacted = reopened
        .upstream_wire_captures(&reader, &id, None, 1, now)
        .unwrap()
        .attempts
        .remove(0);
    assert_eq!(compacted.capture_id, original.capture_id);
    assert_eq!(compacted.attempt_ordinal, original.attempt_ordinal);
    assert_eq!(compacted.payload, original.payload);
    let legacy = reopened
        .upstream_wire_captures(
            &reader,
            &LogicalRequestId::parse(other).unwrap(),
            None,
            1,
            now,
        )
        .unwrap()
        .attempts
        .remove(0);
    assert_eq!(
        legacy.payload,
        serde_json::from_slice::<serde_json::Value>(&other_upload).unwrap()
    );

    let expired = now + 7 * DAY;
    let renewed = self::reader(&workspace, expired);
    let cleaned = reopened
        .cleanup_capture_storage(&renewed, &owner, 1, expired)
        .unwrap();
    assert_eq!(cleaned.retained_bytes, 0);
    assert_eq!(
        cleaned.last_cleanup_bytes,
        (stored_len + other_upload.len()) as u64
    );
    assert!(
        !reopened
            .compact_upstream_wire_capture(&renewed, &owner, &id, 1, expired)
            .unwrap()
    );
}
