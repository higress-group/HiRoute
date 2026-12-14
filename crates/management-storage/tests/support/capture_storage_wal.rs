//! Reuse the production Gateway usage fixture with a late terminal on its WAL.
use super::*;
use hiroute_control_protocol::v1::{
    BundleVersion, ReportUsageBatchRequest, UsageRecord, UsageStream,
};
use hiroute_management_storage::tier1::BilledAttempt;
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

async fn commit(pool: &PgPool, epoch: &str, id: &str, records: &[UsageRecord], through: u64) {
    let ack = pool
        .commit_tier1_batch(
            WorkspaceId::DEFAULT,
            epoch,
            &ReportUsageBatchRequest {
                instance: None,
                control_epoch: epoch.into(),
                batch_id: id.into(),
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
async fn capture_storage_automatic_expiry_preserves_late_wal_billing_terminal_and_exact_replay() {
    let (pool, store, _, epoch) = setup("late-wal").await;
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
        "wal-expired",
        "wal-message",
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
        content_id: "wal-expired".into(),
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
        1,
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
        "replay changed the retained WAL records"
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
            "wal-expired",
            "wal-message",
            ConversationContentDirectionV2::RequestInput,
            "expired capture",
            now + DAY,
            &authority,
        )
        .await,
        Err(ObservationQueryError::StalePreview)
    ));
}
