//! Two real transactions and the public first-E read, with the erase admission
//! prefix paused after its historical lock. No model/epoch promotion is claimed.
use crate::{
    PgConfig, PgPool,
    observation_query::{PgObservationStore, ingest, retention},
    repository::PgControlRepository,
    snapshot::{PgGatewaySnapshots, SnapshotProtectionKey},
    tier1::BilledAttempt,
};
use hiroute_domain::*;
use hiroute_observation::{DigestAuthority, valuation::ReportedAttemptUsage};
use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

fn config(role: &str) -> PgConfig {
    let path = std::env::var("HIROUTE_PG_FIXTURE_MANIFEST").expect("exclusive native PG fixture");
    let value: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let root = Path::new(value["root"].as_str().unwrap());
    assert_eq!(value["backend"], "native");
    assert_eq!(value["provisioned"], true);
    assert_eq!(
        std::fs::read_to_string(root.join(".hiroute-management-pg-fixture"))
            .unwrap()
            .trim(),
        "hiroute-management-pg-fixture-1"
    );
    serde_json::from_slice(&std::fs::read(value["configs"][role].as_str().unwrap()).unwrap())
        .unwrap()
}

async fn seed(db: &crate::PgSession, w: &WorkspaceId, epoch: &str, id: &str) {
    let value = ObservationValuationSummaryV2 {
        schema: "hiroute.observation.valuation-summary/v2".into(),
        request_id: LogicalRequestId::parse(id).unwrap(),
        input_revision: 1,
        settled_revision: Some(1),
        pending: false,
        terminal_observed: true,
        facts_partial: false,
        unknown_attempt_count: Some(0),
        amounts: vec![ObservationValuationAmountV2 {
            currency: "USD".into(),
            valuation_kind: PriceValuationKindV1::UsageEstimate,
            known_sum_micros: Some(1),
            coverage: ObservationMetricCoverageV2::Complete,
            missing_attempt_count: 0,
        }],
    };
    let billing = vec![BilledAttempt {
        attempt_id: format!("attempt-{id}"),
        model: "lock-model".into(),
        ordinal: 0,
        bundle_revision: 1,
        publication_revision: "seeded-lock-v1".into(),
        usage: ReportedAttemptUsage {
            input: Some(1),
            output: Some(0),
            cache_read: Some(0),
            cache_write: Some(0),
            reasoning: Some(0),
        },
        valuation: None,
        pricing: None,
    }];
    db.execute(
        "INSERT INTO observation_query_meta(workspace,control_epoch) VALUES($1,$2)",
        &[&w.as_str(), &epoch],
    )
    .await
    .unwrap();
    db.execute("INSERT INTO observation_query_legacy_session(workspace,control_epoch,session_id,agent_id,correlation,started_at_ms,updated_at_ms,facts_completeness,content_completeness) VALUES($1,$2,'lock-session','lock-agent','agent_supplied',1000,1000,'complete','unknown')",&[&w.as_str(),&epoch]).await.unwrap();
    db.execute("INSERT INTO observation_query_request(workspace,control_epoch,request_id,session_id,turn_id,facts_completeness,started_at_ms,updated_at_ms,finished_at_ms,outcome,accepted_ordinal,native_model,summary,valuation,billing,traffic_kind) VALUES($1,$2,$3,'lock-session','lock-turn','complete',1000,1000,1001,'success',0,'lock-model','{}',$4,$5,'normal')",&[&w.as_str(),&epoch,&id,&serde_json::to_string(&value).unwrap(),&serde_json::to_string(&billing).unwrap()]).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires fresh exclusive owned PostgreSQL16 fixture; concurrent lock-order component"]
async fn recovered_first_pin_waits_old_without_blocking_current_erase() {
    let migrate = PgPool::open(config("migrate")).await.unwrap();
    migrate
        .bootstrap_control_repository("hiroute_runtime")
        .await
        .unwrap();
    migrate
        .bootstrap_gateway_sync("hiroute_runtime")
        .await
        .unwrap();
    migrate.install_tier1_schema().await.unwrap();
    migrate.install_observation_query_schema().await.unwrap();
    let workspace = WorkspaceId::parse(format!(
        "analysis-lock-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
    .unwrap();
    let snapshot = PgGatewaySnapshots::open(
        PgControlRepository::open(config("runtime"), workspace.clone()).unwrap(),
        SnapshotProtectionKey::new(ProtectedSecret::new(vec![94; 32]).unwrap()).unwrap(),
    )
    .unwrap();
    let old = snapshot.initialize_workspace().unwrap();
    let current = format!("current-lock-{old}");
    let runtime = PgPool::open(config("runtime")).await.unwrap();
    {
        let db = migrate.get().await.unwrap();
        seed(&db, &workspace, &old, "lock-old").await;
    }
    {
        let mut db = runtime.get().await.unwrap();
        let tx = db.transaction().await.unwrap();
        crate::observation_query::analysis::numeric::reconcile(
            &tx,
            &workspace.to_string(),
            &old,
            200,
            2000,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }
    {
        let db = migrate.get().await.unwrap();
        db.execute("INSERT INTO gateway_control_epochs(workspace_id,control_epoch,previous_control_epoch,recovery_id,recovery_ready) VALUES($1,$2,$3,'lock-recovery',true)",&[&workspace.as_str(),&current,&old]).await.unwrap();
        db.execute(
            "UPDATE gateway_sync_workspaces SET control_epoch=$2 WHERE workspace_id=$1",
            &[&workspace.as_str(), &current],
        )
        .await
        .unwrap();
        db.execute("UPDATE gateway_control_epochs SET recovery_ready=false WHERE workspace_id=$1 AND control_epoch=$2",&[&workspace.as_str(),&old]).await.unwrap();
        db.batch_execute("CREATE TABLE hiroute.observation_recovery_lineage(workspace text NOT NULL,control_epoch text NOT NULL,recovery_id text NOT NULL,checkpoint_control_epoch text NOT NULL,checkpoint_inventory_sha256 text NOT NULL,read_epochs text[] NOT NULL,PRIMARY KEY(workspace,control_epoch)); REVOKE ALL ON hiroute.observation_recovery_lineage FROM PUBLIC,hiroute_runtime; GRANT SELECT ON hiroute.observation_recovery_lineage TO hiroute_runtime").await.unwrap();
        db.execute("INSERT INTO hiroute.observation_recovery_lineage VALUES($1,$2,'lock-recovery',$3,repeat('c',64),$4)",&[&workspace.as_str(),&current,&old,&vec![old.clone(),current.clone()]]).await.unwrap();
        seed(&db, &workspace, &current, "lock-current").await;
    }
    {
        let mut db = runtime.get().await.unwrap();
        let tx = db.transaction().await.unwrap();
        crate::observation_query::analysis::numeric::reconcile(
            &tx,
            &workspace.to_string(),
            &current,
            200,
            2000,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }
    let mut store = PgObservationStore::open(
        config("runtime"),
        current.clone(),
        Arc::new(DigestAuthority::new([95; 32])),
    )
    .unwrap();
    store.bind_recovery_reads(&workspace).unwrap();
    let reader = ObservationReaderContext::local_user(
        workspace.clone(),
        "lock-reader".into(),
        1,
        8_000_000,
        false,
        false,
    )
    .unwrap();
    let range = AnalysisTimeRangeV1 {
        requested_from_ms: 0,
        requested_to_ms: 2000,
        effective_from_ms: 0,
        effective_to_ms: 2000,
        from_utc_offset_seconds: 0,
        to_utc_offset_seconds: 0,
        clipped_for_retention: false,
    };
    let page = store
        .observation_analysis(
            &reader,
            &ObservationAnalysisQueryV1::new(AnalysisViewV1::Conversations),
            Some(&range),
            None,
            2000,
        )
        .unwrap();
    let mut query = ObservationAnalysisQueryV1::new(AnalysisViewV1::CostRanking);
    query.analysis_scope = page.analysis_scope;
    query.basis = Some(AnalysisCostBasisV1::Recorded);
    query.currency = Some("USD".into());
    query.valuation_kind = Some(PriceValuationKindV1::UsageEstimate);
    let mut db = runtime.get().await.unwrap();
    let tx = db.transaction().await.unwrap();
    ingest::lock(&tx, workspace.as_str(), &old).await.unwrap();
    let blocker: i32 = tx
        .query_one("SELECT pg_backend_pid()", &[])
        .await
        .unwrap()
        .get(0);
    let observer = runtime.get().await.unwrap();
    let old_e: i64 = observer.query_one(
        "SELECT numeric_revision FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2",
        &[&workspace.as_str(), &old],
    ).await.unwrap().get(0);
    let pending_store = store.clone();
    let pending_reader = reader.clone();
    let pending_query = query.clone();
    let first = std::thread::spawn(move || {
        pending_store.observation_analysis(&pending_reader, &pending_query, None, None, 2000)
    });
    let deadline = Instant::now() + Duration::from_millis(400);
    loop {
        let blocked:bool=observer.query_one("SELECT EXISTS(SELECT 1 FROM pg_stat_activity a WHERE $1=ANY(pg_blocking_pids(a.pid)))",&[&blocker]).await.unwrap().get(0);
        if blocked {
            break;
        }
        if Instant::now() >= deadline {
            tx.rollback().await.unwrap();
            let result = first.join().unwrap();
            panic!("first pin never waited at the historical admission point: {result:?}");
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    // NOWAIT is only the test's cycle detector. Under the old current-first
    // reader, this is 55P03 while that reader waits on our historical row.
    let available=tx.query_one("SELECT revision FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2 FOR UPDATE NOWAIT",&[&workspace.as_str(),&current]).await;
    if let Err(error) = available {
        tx.rollback().await.unwrap();
        let result = first.join().unwrap();
        panic!("waiting first pin blocked the next trusted erase lock: {error}; reader={result:?}");
    }
    ingest::lock(&tx, workspace.as_str(), &current)
        .await
        .unwrap();
    let spec = SessionDeletionSpecV1 {
        workspace_id: workspace.clone(),
        session_id: SessionId::parse("lock-session").unwrap(),
        data_class: DeletionDataClass::ContentOnly,
        delete_rollups: false,
    };
    retention::erase_session_in(&tx, &spec, &current, 2000, 2000)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let first = first.join().unwrap();
    assert!(
        matches!(&first, Err(ObservationQueryError::StalePreview)),
        "a visibility change during admission must not return the old point: {first:?}"
    );
    let pending = store
        .observation_analysis(&reader, &query, None, None, 2000)
        .unwrap();
    assert!(pending.numeric_watermark.is_none());
    let progress = pending
        .progress
        .expect("authorized erasure queued current numeric work");
    assert_eq!(progress.status, "pending");
    assert_eq!(progress.processed_requests, 1);
    assert_eq!(progress.total_requests, 2);
    // Content-only scrubbing updates timeline_facts and legitimately enqueues
    // the current request again. Only the ordinary current maintenance owner
    // acknowledges that work; the read never repairs a historical namespace.
    let maintenance = db.transaction().await.unwrap();
    assert_eq!(
        crate::observation_query::analysis::numeric::reconcile(
            &maintenance,
            workspace.as_str(),
            &current,
            200,
            2000,
        )
        .await
        .unwrap(),
        1
    );
    maintenance.commit().await.unwrap();
    let retained_old_e: i64 = observer.query_one(
        "SELECT numeric_revision FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2",
        &[&workspace.as_str(), &old],
    ).await.unwrap().get(0);
    assert_eq!(
        retained_old_e, old_e,
        "current maintenance cannot advance historical E"
    );
    let fresh = store
        .observation_analysis(&reader, &query, None, None, 2000)
        .unwrap();
    assert_eq!(
        fresh
            .costs
            .iter()
            .filter_map(|row| row.known_sum_micros)
            .sum::<u64>(),
        2
    );
    assert!(fresh.numeric_watermark.is_some());
}
