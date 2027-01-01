//! Numeric reconciliation keeps one immutable E across bounded source groups.
use super::*;

fn epoch() -> String {
    format!(
        "numeric-batch-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}

fn reconcile(store: &PgObservationStore) -> Result<u64, ObservationQueryError> {
    store.run_retention(
        &ObservationPrincipalV1::local_user(WorkspaceId::default()),
        2,
    )
}

async fn state(
    db: &hiroute_management_storage::PgSession,
    epoch: &str,
) -> (i64, i64, i64, i64, bool) {
    let row=db.query_one("SELECT numeric_revision,
        (SELECT count(*) FROM observation_query_numeric_dirty WHERE workspace=$1 AND control_epoch=$2),
        (SELECT count(*) FROM observation_query_numeric_version WHERE workspace=$1 AND control_epoch=$2),
        (SELECT count(*) FROM observation_query_numeric_version WHERE workspace=$1 AND control_epoch=$2 AND superseded_at IS NULL),
        COALESCE((SELECT running FROM observation_query_numeric_progress WHERE workspace=$1 AND control_epoch=$2),false)
        FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2", &[&WorkspaceId::DEFAULT,&epoch]).await.unwrap();
    (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires isolated PG16.16"]
async fn numeric_reconcile_keeps_fifo_target_and_one_revision_across_groups() {
    let epoch = epoch();
    let (pg, config) = fixture().await;
    let store = PgObservationStore::open(
        config,
        epoch.clone(),
        Arc::new(DigestAuthority::new([66; 32])),
    )
    .unwrap();
    let db = pg.get().await.unwrap();
    // Minimal synthetic request projections isolate the numeric owner. Large
    // whitespace in valid JSON exercises the single-source fallback as well.
    db.execute(
        "INSERT INTO observation_query_meta(workspace,control_epoch) VALUES($1,$2)",
        &[&WorkspaceId::DEFAULT, &epoch],
    )
    .await
    .unwrap();
    db.execute("INSERT INTO observation_query_legacy_session(workspace,control_epoch,session_id,agent_id,correlation,started_at_ms,updated_at_ms,facts_completeness,content_completeness)
        VALUES($1,$2,'numeric-session','','unproven',1,1,'unknown','unknown')", &[&WorkspaceId::DEFAULT,&epoch]).await.unwrap();
    db.execute("INSERT INTO observation_query_request(workspace,control_epoch,request_id,session_id,turn_id,facts_completeness,started_at_ms,updated_at_ms,summary,timeline_facts)
        SELECT $1,$2,'numeric-'||n,'numeric-session','numeric-turn','unknown',1,1,'{}',
          CASE WHEN n=3 THEN repeat(' ',300000)||'[]' ELSE '[]' END
        FROM generate_series(1,205) n ORDER BY n", &[&WorkspaceId::DEFAULT,&epoch]).await.unwrap();
    let work = store.clone();
    assert_eq!(
        tokio::task::spawn_blocking(move || reconcile(&work))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    assert_eq!(state(&db, &epoch).await, (1, 5, 200, 200, true));
    // Arrivals after the retained target wait for the next target, even when a
    // bounded pass has unused capacity after draining the old target.
    db.execute("INSERT INTO observation_query_request(workspace,control_epoch,request_id,session_id,turn_id,facts_completeness,started_at_ms,updated_at_ms,summary)
        VALUES($1,$2,'numeric-late','numeric-session','numeric-turn','unknown',1,1,'{}')", &[&WorkspaceId::DEFAULT,&epoch]).await.unwrap();
    let work = store.clone();
    assert_eq!(
        tokio::task::spawn_blocking(move || reconcile(&work))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    assert_eq!(state(&db, &epoch).await, (2, 1, 205, 205, false));
    let work = store.clone();
    tokio::task::spawn_blocking(move || reconcile(&work))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state(&db, &epoch).await, (3, 0, 206, 206, false));
    // Unchanged items are acknowledged without an E or version advance.
    db.execute(
        "INSERT INTO observation_query_numeric_dirty(workspace,control_epoch,request_id)
        SELECT workspace,control_epoch,request_id FROM observation_query_request
        WHERE workspace=$1 AND control_epoch=$2 ORDER BY request_id",
        &[&WorkspaceId::DEFAULT, &epoch],
    )
    .await
    .unwrap();
    for _ in 0..2 {
        let work = store.clone();
        tokio::task::spawn_blocking(move || reconcile(&work))
            .await
            .unwrap()
            .unwrap();
    }
    assert_eq!(state(&db, &epoch).await, (3, 0, 206, 206, false));
    db.execute("UPDATE observation_query_request SET started_at_ms=2 WHERE workspace=$1 AND control_epoch=$2 AND request_id IN('numeric-1','numeric-2','numeric-3')", &[&WorkspaceId::DEFAULT,&epoch]).await.unwrap();
    let work = store.clone();
    tokio::task::spawn_blocking(move || reconcile(&work))
        .await
        .unwrap()
        .unwrap();
    let row=db.query_one("SELECT numeric_revision,
        (SELECT count(*) FROM observation_query_numeric_version WHERE workspace=$1 AND control_epoch=$2 AND superseded_at=4),
        (SELECT count(*) FROM observation_query_numeric_version WHERE workspace=$1 AND control_epoch=$2 AND e=4 AND superseded_at IS NULL)
        FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2", &[&WorkspaceId::DEFAULT,&epoch]).await.unwrap();
    assert_eq!(
        (
            row.get::<_, i64>(0),
            row.get::<_, i64>(1),
            row.get::<_, i64>(2)
        ),
        (4, 3, 3)
    );
    assert_eq!(state(&db, &epoch).await, (4, 0, 209, 206, false));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires isolated PG16.16"]
async fn numeric_reconcile_rolls_back_prior_group_when_later_source_is_corrupt_or_missing() {
    let epoch = epoch();
    let (pg, config) = fixture().await;
    let store = PgObservationStore::open(
        config,
        epoch.clone(),
        Arc::new(DigestAuthority::new([67; 32])),
    )
    .unwrap();
    let db = pg.get().await.unwrap();
    db.execute(
        "INSERT INTO observation_query_meta(workspace,control_epoch) VALUES($1,$2)",
        &[&WorkspaceId::DEFAULT, &epoch],
    )
    .await
    .unwrap();
    db.execute("INSERT INTO observation_query_legacy_session(workspace,control_epoch,session_id,agent_id,correlation,started_at_ms,updated_at_ms,facts_completeness,content_completeness)
        VALUES($1,$2,'numeric-session','','unproven',1,1,'unknown','unknown')", &[&WorkspaceId::DEFAULT,&epoch]).await.unwrap();
    db.execute("INSERT INTO observation_query_request(workspace,control_epoch,request_id,session_id,turn_id,facts_completeness,started_at_ms,updated_at_ms,summary,billing)
        SELECT $1,$2,'rollback-'||n,'numeric-session','numeric-turn','unknown',1,1,'{}',CASE WHEN n=17 THEN 'corrupt' END
        FROM generate_series(1,17) n ORDER BY n", &[&WorkspaceId::DEFAULT,&epoch]).await.unwrap();
    let work = store.clone();
    assert!(
        tokio::task::spawn_blocking(move || reconcile(&work))
            .await
            .unwrap()
            .is_err()
    );
    assert_eq!(state(&db, &epoch).await, (0, 17, 0, 0, false));
    db.execute("UPDATE observation_query_request SET billing=NULL,session_id=CASE WHEN request_id='rollback-17' THEN 'missing-session' ELSE session_id END WHERE workspace=$1 AND control_epoch=$2", &[&WorkspaceId::DEFAULT,&epoch]).await.unwrap();
    let work = store.clone();
    assert!(
        tokio::task::spawn_blocking(move || reconcile(&work))
            .await
            .unwrap()
            .is_err()
    );
    assert_eq!(state(&db, &epoch).await, (0, 17, 0, 0, false));
    db.execute("UPDATE observation_query_request SET session_id='numeric-session' WHERE workspace=$1 AND control_epoch=$2", &[&WorkspaceId::DEFAULT,&epoch]).await.unwrap();
    let work = store.clone();
    tokio::task::spawn_blocking(move || reconcile(&work))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state(&db, &epoch).await, (1, 0, 17, 17, false));
}
