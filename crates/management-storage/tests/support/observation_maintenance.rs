use super::*;
use std::time::Duration;

async fn hold_writer_fence(tx: &deadpool_postgres::Transaction<'_>, epoch: &str) {
    tx.query_one(
        "SELECT pg_advisory_xact_lock_shared(
         hashtextextended(jsonb_build_array('hiroute.observation_query.fence', $1::text, $2::text)::text, 0))",
        &[&WorkspaceId::DEFAULT, &epoch],
    ).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires isolated PG16.16"]
async fn idle_retention_does_not_wait_for_a_direct_writer() {
    let epoch = format!(
        "maintenance-idle-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let (pg, config) = fixture().await;
    let store = PgObservationStore::open(
        config,
        epoch.clone(),
        Arc::new(DigestAuthority::new([33; 32])),
    )
    .unwrap();
    let mut db = pg.get().await.unwrap();
    let writer = db.transaction().await.unwrap();
    hold_writer_fence(&writer, &epoch).await;
    let task = tokio::task::spawn_blocking(move || {
        store.run_retention(
            &ObservationPrincipalV1::local_user(WorkspaceId::default()),
            1,
        )
    });
    let result = tokio::time::timeout(Duration::from_secs(3), task).await;
    writer.rollback().await.unwrap();
    assert_eq!(
        result
            .expect("idle maintenance queued behind writer")
            .unwrap()
            .unwrap(),
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires isolated PG16.16 and the direct Gateway usage input"]
async fn busy_scheduled_retention_yields_and_then_retires_due_requests() {
    let epoch = format!(
        "maintenance-busy-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let (pg, config) = fixture().await;
    let rows = records(&epoch);
    let now = rows
        .iter()
        .map(|row| {
            project_execution_payload(&row.envelope)
                .unwrap()
                .occurred_at_ms()
                .unwrap()
        })
        .max()
        .unwrap()
        + hiroute_observation::managed_text::RETENTION_MS
        + 1;
    pg.commit_direct_tier1_batch(WorkspaceId::DEFAULT, &epoch, &batch(&epoch, rows))
        .await
        .unwrap();
    let store = PgObservationStore::open(
        config,
        epoch.clone(),
        Arc::new(DigestAuthority::new([34; 32])),
    )
    .unwrap();
    let owner = ObservationPrincipalV1::local_user(WorkspaceId::default());
    let mut db = pg.get().await.unwrap();
    let writer = db.transaction().await.unwrap();
    hold_writer_fence(&writer, &epoch).await;
    let task_store = store.clone();
    let task_owner = owner.clone();
    let task = tokio::task::spawn_blocking(move || task_store.try_run_retention(&task_owner, now));
    let result = tokio::time::timeout(Duration::from_secs(3), task).await;
    // A skipped exclusive request must not sit ahead of subsequent writers.
    let mut next = pg.get().await.unwrap();
    let next_writer = next.transaction().await.unwrap();
    tokio::time::timeout(
        Duration::from_secs(3),
        hold_writer_fence(&next_writer, &epoch),
    )
    .await
    .unwrap();
    next_writer.rollback().await.unwrap();
    writer.rollback().await.unwrap();
    assert_eq!(
        result.expect("scheduled pass waited on writer").unwrap(),
        Err(ObservationQueryError::ReaderBusy)
    );
    let retired = tokio::task::spawn_blocking(move || store.run_retention(&owner, now))
        .await
        .unwrap()
        .unwrap();
    assert!(retired > 0);
    let remaining: i64 = db.query_one("SELECT count(*) FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2", &[&WorkspaceId::DEFAULT, &epoch]).await.unwrap().get(0);
    assert_eq!(remaining, 0);
}
