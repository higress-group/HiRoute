//! Reuse the production Gateway usage fixture with a late direct terminal receipt.
use super::*;
use hiroute_control_protocol::v1::{
    BundleVersion, ReportUsageBatchRequest, UsageRecord, UsageStream,
};
use hiroute_management_storage::tier1::{BilledAttempt, ReportError};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

fn record(epoch: &str, body: &Value) -> UsageRecord {
    let envelope = serde_json::to_vec(body).unwrap();
    UsageRecord {
        producer_epoch: body["producer"]["producer_epoch"].as_str().unwrap().into(),
        sequence: body["sequence"].as_u64().unwrap(),
        event_id: body["event_id"].as_str().unwrap().into(),
        request_id: body["correlation"]["request_id"].as_str().unwrap().into(),
        stream: UsageStream::ExecutionFact as i32,
        bundle_version: Some(BundleVersion {
            workspace_id: WorkspaceId::DEFAULT.into(),
            control_epoch: epoch.into(),
            bundle_revision: 1,
            bundle_sha256: vec![7; 32],
        }),
        envelope_schema: body["schema_version"].as_str().unwrap().into(),
        envelope_sha256: Sha256::digest(&envelope).to_vec(),
        envelope,
    }
}

async fn commit(pool: &PgPool, epoch: &str, _id: &str, records: &[UsageRecord], through: u64) {
    let ack = pool
        .commit_direct_tier1_batch(
            WorkspaceId::DEFAULT,
            epoch,
            &ReportUsageBatchRequest {
                instance: None,
                control_epoch: epoch.into(),
                batch_id: hiroute_management_storage::tier1::content_addressed_batch_id(
                    WorkspaceId::DEFAULT,
                    epoch,
                    records,
                ),
                records: records.to_vec(),
            },
        )
        .await
        .unwrap();
    assert_eq!(ack.committed.len(), 1);
    assert_eq!(ack.committed[0].through_sequence, through);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an exclusive owned native PostgreSQL fixture"]
async fn reordered_raw_history_keeps_the_start_bundle_and_first_receipt() {
    let (pool, _, _, epoch) = setup("reordered-direct").await;
    let workspace = WorkspaceId::DEFAULT;
    let facts: Vec<Value> = serde_json::from_str(include_str!(
        "../../../management-rpc/tests/fixtures/usage_execution.json"
    ))
    .unwrap();
    let start = record(&epoch, &facts[0]);
    let request = start.request_id.as_str();
    let mut usage = record(&epoch, &facts[1]);
    usage.bundle_version.as_mut().unwrap().bundle_revision = 2;
    let mut terminal = facts[1].clone();
    terminal.as_object_mut().unwrap().remove("attempt_id");
    terminal["event_id"] = json!("usage-event-4");
    terminal["sequence"] = json!(4);
    terminal["occurred_at_unix_nanos"] =
        json!(terminal["occurred_at_unix_nanos"].as_u64().unwrap() + 1_000_000);
    terminal["fact"] = json!({
        "kind": "request_finished", "outcome": "accepted", "attempts_started": 1,
        "attempts_finished": 1, "accepted_attempt_ordinal": 1, "facts_completeness": "partial",
    });
    let db = pool.get().await.unwrap();
    let projection = async || {
        db.query_one(
            "SELECT receipt,receipt_id,summary::jsonb->>'receipt_id',billing
             FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",
            &[&workspace, &epoch, &request],
        ).await.unwrap()
    };
    commit(&pool, &epoch, "start", std::slice::from_ref(&start), 1).await;
    let pending = projection().await;
    for column in 0..3 {
        assert!(pending.get::<_, Option<String>>(column).is_none());
    }
    // Claiming completeness with a missing route and finished attempt is corrupt.
    let mut invalid_terminal = terminal.clone();
    invalid_terminal["fact"]["facts_completeness"] = json!("complete");
    let invalid = [record(&epoch, &invalid_terminal)];
    let report = ReportUsageBatchRequest {
        batch_id: hiroute_management_storage::tier1::content_addressed_batch_id(
            workspace, &epoch, &invalid,
        ),
        control_epoch: epoch.clone(),
        records: invalid.into(),
        ..Default::default()
    };
    assert!(matches!(
        pool.commit_direct_tier1_batch(workspace, &epoch, &report)
            .await,
        Err(ReportError::DataLoss)
    ));
    // A retry at the same event identity succeeds with the corrected bytes.
    commit(&pool, &epoch, "terminal", &[record(&epoch, &terminal)], 4).await;
    let first = projection().await;
    let frozen: String = first.get(0);
    let receipt: RoutingReceiptV1 = serde_json::from_str(&frozen).unwrap();
    assert_eq!(receipt.ordered_facts.len(), 2);
    assert_eq!(first.get::<_, String>(1), request);
    assert_eq!(first.get::<_, String>(2), request);

    // Simulate historical SQL order differing from the logical envelope sequence.
    // Move the stored start after the incoming usage without changing either payload.
    let moved = db
        .execute(
            "UPDATE tier1_event SET sequence=3
         WHERE workspace=$1 AND control_epoch=$2 AND event_id=$3",
            &[&workspace, &epoch, &start.event_id],
        )
        .await
        .unwrap();
    assert_eq!(moved, 1);
    commit(&pool, &epoch, "late-usage", &[usage], 4).await;
    let raw = pool
        .tier1_request_records(workspace, &epoch, request)
        .await
        .unwrap();
    assert_eq!(
        raw.iter().map(|r| r.sequence).collect::<Vec<_>>(),
        [2, 1, 4]
    );
    let after = projection().await;
    assert_eq!(after.get::<_, String>(0), frozen);
    assert_eq!(after.get::<_, String>(1), request);
    assert_eq!(after.get::<_, String>(2), request);
    let billed = pool
        .tier1_request_billing(workspace, &epoch, request)
        .await
        .unwrap();
    assert_eq!(billed.len(), 1);
    assert_eq!(billed[0].bundle_revision, 1);
    assert_eq!(billed[0].usage.input, Some(3));
    assert_eq!(
        after.get::<_, String>(3),
        serde_json::to_string(&billed).unwrap()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an exclusive owned native PostgreSQL fixture"]
async fn content_only_erasure_settles_late_usage_and_terminal_once() {
    let (pool, store, _, epoch) = setup("content-only-late-direct").await;
    let workspace = WorkspaceId::default();
    let facts: Vec<Value> = serde_json::from_str(include_str!(
        "../../../management-rpc/tests/fixtures/usage_execution.json"
    ))
    .unwrap();
    let start = record(&epoch, &facts[0]);
    let usage = record(&epoch, &facts[1]);
    let mut terminal = facts[1].clone();
    terminal.as_object_mut().unwrap().remove("attempt_id");
    terminal["event_id"] = json!("usage-event-4");
    terminal["sequence"] = json!(4);
    let terminal_nanos = terminal["occurred_at_unix_nanos"].as_u64().unwrap() + 1_000_000;
    terminal["occurred_at_unix_nanos"] = json!(terminal_nanos);
    terminal["fact"] = json!({
        "kind": "request_finished",
        "outcome": "accepted",
        "attempts_started": 1,
        "attempts_finished": 1,
        "accepted_attempt_ordinal": 1,
        "facts_completeness": "partial",
    });
    let terminal = record(&epoch, &terminal);
    let now = i64::try_from(terminal_nanos / 1_000_000).unwrap() + 100;
    let request = LogicalRequestId::parse(&start.request_id).unwrap();
    let reader = reader(&workspace, now);
    let owner = ObservationPrincipalV1::local_user(workspace.clone());
    let mut spec = SessionDeletionSpecV1 {
        workspace_id: workspace.clone(),
        session_id: SessionId::parse(facts[0]["correlation"]["conversation_id"].as_str().unwrap())
            .unwrap(),
        data_class: DeletionDataClass::ContentOnly,
        delete_rollups: false,
    };
    let authority = Arc::new(DigestAuthority::new([73; 32]));
    let content = ObservationContentQueryV2 {
        request_id: request.clone(),
        content_id: "direct-erased".into(),
        cursor: None,
        anchor_offset: None,
    };
    commit(&pool, &epoch, "start", std::slice::from_ref(&start), 1).await;
    pool.put_observation_text(
        &workspace,
        &epoch,
        &request,
        &content.content_id,
        "direct-message",
        ConversationContentDirectionV2::RequestInput,
        "synthetic erased body",
        now + DAY,
        &authority,
    )
    .await
    .unwrap();
    assert_eq!(
        store
            .observed_content_page(&reader, &content, now)
            .unwrap()
            .chunks[0]
            .text,
        "synthetic erased body"
    );
    let before = store.observed_valuation(&reader, &request, now).unwrap();
    assert!(!before.terminal_observed);
    assert!(before.amounts.is_empty());
    let preview = store
        .preview_session_deletion_v2(&owner, &spec, now)
        .unwrap();
    store
        .apply_session_deletion_v2(&owner, &preview, &preview.change_digest, now)
        .unwrap();
    assert!(
        pool.tier1_request_records(workspace.as_str(), &epoch, request.as_str())
            .await
            .unwrap()
            .is_empty()
    );

    // Terminal and usage arrive with a sequence gap. Concurrent identical delivery
    // still settles one frame, even when its position is below the ACK watermark.
    commit(
        &pool,
        &epoch,
        "terminal",
        std::slice::from_ref(&terminal),
        4,
    )
    .await;
    assert!(
        store
            .observed_valuation(&reader, &request, now)
            .unwrap()
            .terminal_observed
    );
    let usage_slice = std::slice::from_ref(&usage);
    tokio::join!(
        commit(&pool, &epoch, "usage", usage_slice, 4),
        commit(&pool, &epoch, "concurrent-retry", usage_slice, 4),
    );

    // An attempt first reported after the tombstone carries no authority to
    // extend billing or restore its fields, even with a pre-delete timestamp.
    let mut unrelated = facts[0].clone();
    unrelated["event_id"] = json!("usage-event-3");
    unrelated["sequence"] = json!(3);
    unrelated["attempt_id"] = json!("unwitnessed-attempt");
    unrelated["fact"]["ordinal"] = json!(2);
    unrelated["fact"]["credential_ref"] = json!("synthetic-late-credential");
    let unrelated = record(&epoch, &unrelated);
    commit(
        &pool,
        &epoch,
        "unwitnessed-start",
        std::slice::from_ref(&unrelated),
        4,
    )
    .await;

    let mut unwitnessed_usage = facts[1].clone();
    unwitnessed_usage["sequence"] = json!(5);
    unwitnessed_usage["event_id"] = json!("usage-event-5");
    unwitnessed_usage["attempt_id"] = json!("unwitnessed-attempt");
    unwitnessed_usage["fact"]["ordinal"] = json!(2);
    let unwitnessed_usage = record(&epoch, &unwitnessed_usage);
    commit(&pool, &epoch, "unwitnessed-usage", &[unwitnessed_usage], 5).await;

    // First observation of a different old request in the deleted session still
    // installs a fence and cannot create a new request projection.
    let mut unseen = facts[0].clone();
    unseen["correlation"]["request_id"] = json!("first-seen-after-erasure");
    unseen["sequence"] = json!(6);
    unseen["event_id"] = json!("usage-event-6");
    let unseen = record(&epoch, &unseen);
    commit(&pool, &epoch, "unseen", std::slice::from_ref(&unseen), 6).await;
    let unseen_id = LogicalRequestId::parse(&unseen.request_id).unwrap();
    assert_eq!(
        store
            .observed_valuation(&reader, &unseen_id, now)
            .unwrap_err(),
        ObservationQueryError::NotFound
    );

    drop(store);
    let store =
        PgObservationStore::from_pool(pool.clone(), epoch.clone(), authority.clone()).unwrap();
    commit(
        &pool,
        &epoch,
        "reopen-retry",
        &[start, usage.clone(), terminal],
        6,
    )
    .await;
    let mut conflict = usage.clone();
    conflict.bundle_version.as_mut().unwrap().bundle_revision += 1;
    let records = vec![conflict];
    let conflicting_batch = ReportUsageBatchRequest {
        control_epoch: epoch.clone(),
        batch_id: hiroute_management_storage::tier1::content_addressed_batch_id(
            workspace.as_str(),
            &epoch,
            &records,
        ),
        records,
        ..Default::default()
    };
    assert!(matches!(
        pool.commit_direct_tier1_batch(workspace.as_str(), &epoch, &conflicting_batch)
            .await,
        Err(ReportError::DataLoss)
    ));
    let settled = store.observed_valuation(&reader, &request, now).unwrap();
    assert!(settled.terminal_observed);
    assert_eq!(settled.input_revision, before.input_revision + 2);
    assert_eq!(settled.settled_revision, Some(settled.input_revision));
    assert_eq!(settled.amounts.len(), 1);
    assert_eq!(settled.amounts[0].known_sum_micros, Some(7));
    let billed = pool
        .tier1_request_billing(workspace.as_str(), &epoch, request.as_str())
        .await
        .unwrap();
    assert_eq!(billed.len(), 1);
    assert_eq!(
        billed[0].valuation.as_ref().unwrap().known_sum_micros,
        Some(7)
    );
    let safe = store
        .observed_facts(
            &reader,
            &ObservationFactsQueryV2 {
                request_id: request.clone(),
                limit: 10,
                cursor: None,
                include_routing_observations: false,
                include_failure_evidence: false,
            },
            now,
        )
        .unwrap()
        .facts;
    assert_eq!(safe.len(), 3);
    assert!(safe.iter().all(|f| f.sensitive_fields_deleted));
    assert_eq!(
        store
            .observed_content_page(&reader, &content, now)
            .unwrap_err(),
        ObservationQueryError::NotFound
    );
    assert_eq!(
        pool.put_observation_text(
            &workspace,
            &epoch,
            &request,
            &content.content_id,
            "direct-message",
            ConversationContentDirectionV2::RequestInput,
            "synthetic erased body",
            now + DAY,
            &authority,
        )
        .await
        .unwrap_err(),
        ObservationQueryError::StalePreview
    );
    let db = pool.get().await.unwrap();
    let row = db
        .query_one(
            "SELECT finished_at_ms, accepted_ordinal, receipt IS NULL, timeline_facts,
            (SELECT count(*) FROM tier1_event WHERE workspace=$1 AND control_epoch=$2
             AND octet_length(record)=0 AND retired_digest IS NOT NULL),
            receipt_id IS NULL AND (summary::jsonb->>'receipt_id') IS NULL
         FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",
            &[&workspace.as_str(), &epoch, &request.as_str()],
        )
        .await
        .unwrap();
    assert_eq!(
        row.get::<_, i64>(0),
        i64::try_from(terminal_nanos / 1_000_000).unwrap()
    );
    assert_eq!(row.get::<_, i32>(1), 1);
    assert!(row.get::<_, bool>(2));
    assert!(
        !row.get::<_, String>(3)
            .contains("synthetic-late-credential")
    );
    assert_eq!(row.get::<_, i64>(4), 6);
    assert!(row.get::<_, bool>(5));
    drop(db);

    spec.data_class = DeletionDataClass::FactsAndContent;
    spec.delete_rollups = true;
    let preview = store
        .preview_session_deletion_v2(&owner, &spec, now)
        .unwrap();
    store
        .apply_session_deletion_v2(&owner, &preview, &preview.change_digest, now)
        .unwrap();
    let mut after_full = facts[1].clone();
    after_full["sequence"] = json!(7);
    after_full["event_id"] = json!("usage-event-7");
    after_full["fact"]["input_tokens"] = json!(100);
    let after_full = record(&epoch, &after_full);
    commit(
        &pool,
        &epoch,
        "after-full",
        std::slice::from_ref(&after_full),
        7,
    )
    .await;
    commit(&pool, &epoch, "after-full-retry", &[usage, after_full], 7).await;
    assert_eq!(
        store
            .observed_valuation(&reader, &request, now)
            .unwrap_err(),
        ObservationQueryError::NotFound
    );
    assert!(
        pool.tier1_request_billing(workspace.as_str(), &epoch, request.as_str())
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        pool.tier1_request_records(workspace.as_str(), &epoch, request.as_str())
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an exclusive owned native PostgreSQL fixture"]
async fn capture_storage_automatic_expiry_preserves_late_direct_billing_terminal_and_exact_replay()
{
    let (pool, store, _, epoch) = setup("late-direct").await;
    let workspace = WorkspaceId::default();
    let facts: Vec<Value> = serde_json::from_str(include_str!(
        "../../../management-rpc/tests/fixtures/usage_execution.json"
    ))
    .unwrap();
    assert_eq!(facts.len(), 2);
    let start = record(&epoch, &facts[0]);
    let usage = record(&epoch, &facts[1]);
    let mut terminal = facts[1].clone();
    terminal.as_object_mut().unwrap().remove("attempt_id");
    terminal["event_id"] = json!("usage-event-3");
    terminal["sequence"] = json!(3);
    let terminal_nanos = terminal["occurred_at_unix_nanos"].as_u64().unwrap() + 1_000_000;
    terminal["occurred_at_unix_nanos"] = json!(terminal_nanos);
    terminal["fact"] = json!({
        "kind": "request_finished",
        "outcome": "accepted",
        "attempts_started": 1,
        "attempts_finished": 1,
        "accepted_attempt_ordinal": 1,
        "facts_completeness": "partial",
    });
    let terminal = record(&epoch, &terminal);
    let request = LogicalRequestId::parse(&start.request_id).unwrap();
    let started =
        i64::try_from(facts[0]["occurred_at_unix_nanos"].as_u64().unwrap() / 1_000_000).unwrap();
    let now = started + DAY;
    let reader = reader(&workspace, now);
    let owner = ObservationPrincipalV1::local_user(workspace.clone());
    commit(&pool, &epoch, "start", std::slice::from_ref(&start), 1).await;
    let before = pool
        .tier1_request_billing(workspace.as_str(), &epoch, request.as_str())
        .await
        .unwrap();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].usage.input, None);

    let authority = DigestAuthority::new([73; 32]);
    pool.put_observation_text(
        &workspace,
        &epoch,
        &request,
        "direct-expired",
        "direct-message",
        ConversationContentDirectionV2::RequestInput,
        "expired capture",
        now,
        &authority,
    )
    .await
    .unwrap();
    assert!(
        store
            .capture_storage_status(&reader, now)
            .unwrap()
            .cleanup_pending
    );
    assert_eq!(store.run_retention(&owner, now).unwrap(), 0);
    assert!(
        !store
            .capture_storage_status(&reader, now)
            .unwrap()
            .cleanup_pending
    );

    let query = ObservationContentQueryV2 {
        request_id: request.clone(),
        content_id: "direct-expired".into(),
        cursor: None,
        anchor_offset: None,
    };
    assert!(matches!(
        store.observed_content_page(&reader, &query, now),
        Err(ObservationQueryError::NotFound)
    ));
    commit(
        &pool,
        &epoch,
        "late-terminal",
        std::slice::from_ref(&terminal),
        3,
    )
    .await;
    commit(&pool, &epoch, "late-usage", std::slice::from_ref(&usage), 3).await;
    let db = pool.get().await.unwrap();
    let projection = async || {
        db.query_one(
            "SELECT finished_at_ms,outcome,billing,
                (SELECT count(*) FROM observation_query_tombstone
                 WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3),
                (SELECT count(*) FROM observation_query_execution_delivery
                 WHERE workspace=$1 AND control_epoch=$2),receipt_id
             FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",
            &[&workspace.as_str(), &epoch, &request.as_str()],
        ).await.unwrap()
    };
    let projected = projection().await;
    let finish = projected.get::<_, Option<i64>>(0).unwrap();
    assert_eq!(finish, i64::try_from(terminal_nanos / 1_000_000).unwrap());
    assert_eq!(projected.get::<_, String>(1), "accepted");
    let billing = projected.get::<_, String>(2);
    let billed: Vec<BilledAttempt> = serde_json::from_str(&billing).unwrap();
    assert_eq!(billed.len(), 1);
    assert_eq!(billed[0].usage.input, Some(3));
    assert_eq!(billed[0].usage.output, Some(2));
    assert!(billed[0].valuation.is_some());
    assert_eq!(projected.get::<_, i64>(3), 0);
    assert_eq!(projected.get::<_, i64>(4), 3);
    assert_eq!(projected.get::<_, String>(5), request.as_str());
    let valuation = store.observed_valuation(&reader, &request, now).unwrap();
    assert!(valuation.terminal_observed);
    assert_eq!(valuation.input_revision, 3);

    let records = [start, usage, terminal];
    commit(&pool, &epoch, "full-replay", &records, 3).await;
    let retained = pool
        .tier1_request_records(workspace.as_str(), &epoch, request.as_str())
        .await
        .unwrap();
    assert!(
        retained == records,
        "replay changed the retained direct usage records"
    );
    let replayed = projection().await;
    assert_eq!(replayed.get::<_, i64>(0), finish);
    assert_eq!(replayed.get::<_, String>(2), billing);
    assert_eq!(replayed.get::<_, i64>(4), 3);
    assert_eq!(replayed.get::<_, String>(5), request.as_str());
    assert!(matches!(
        pool.put_observation_text(
            &workspace,
            &epoch,
            &request,
            "direct-expired",
            "direct-message",
            ConversationContentDirectionV2::RequestInput,
            "expired capture",
            now + DAY,
            &authority,
        )
        .await,
        Err(ObservationQueryError::StalePreview)
    ));
}
