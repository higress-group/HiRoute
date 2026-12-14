//! Transaction-scoped regression for the integrated PG schema. The host's
//! six-view test owns continuous-prefix ingest and cross-store comparison.
use super::*;
use crate::{PgConfig, PgPool};
use hiroute_domain::*;
use std::{fs, path::Path, time::SystemTime};

fn config(role: &str) -> PgConfig {
    let path = std::env::var("HIROUTE_PG_FIXTURE_MANIFEST").unwrap();
    let m: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert!(
        Path::new(m["root"].as_str().unwrap())
            .join(".hiroute-management-pg-fixture")
            .is_file()
    );
    serde_json::from_slice(&fs::read(m["configs"][role].as_str().unwrap()).unwrap()).unwrap()
}

fn scope(reader: &ObservationReaderContext, epoch: &str, now: i64) -> Scope {
    Scope {
        id: "scope-numeric".into(),
        binding: reader.analysis_scope_binding().unwrap(),
        workspace: reader.workspace().to_string(),
        epoch: epoch.into(),
        recovery: None,
        generation: 0,
        created_ms: now,
        expires_ms: now + 3_600_000,
        range: AnalysisTimeRangeV1 {
            requested_from_ms: now,
            requested_to_ms: now + 1,
            effective_from_ms: now,
            effective_to_ms: now + 1,
            from_utc_offset_seconds: 0,
            to_utc_offset_seconds: 0,
            clipped_for_retention: false,
        },
        r: 0,
        e: None,
        p: None,
        basis: None,
        currency: None,
        valuation_kind: None,
        reference: None,
        plan: None,
        agent: None,
        initial_session: None,
        initial_request: Some("req".into()),
        keyword_digest: None,
        used_edges: vec![],
        used_roots: vec![],
        source_count: 1,
        source_digest: String::new(),
        source_watermark: 0,
        source_revision: None,
        index_partial: false,
    }
}

fn valuation(amount: u64) -> String {
    serde_json::to_string(&ObservationValuationSummaryV2 {
        schema: "hiroute.observation.valuation-summary/v2".into(),
        request_id: LogicalRequestId::parse("req").unwrap(),
        input_revision: 1,
        settled_revision: Some(1),
        pending: false,
        terminal_observed: true,
        facts_partial: false,
        unknown_attempt_count: Some(0),
        amounts: vec![ObservationValuationAmountV2 {
            currency: "USD".into(),
            valuation_kind: PriceValuationKindV1::UsageEstimate,
            known_sum_micros: Some(amount),
            coverage: ObservationMetricCoverageV2::Complete,
            missing_attempt_count: 0,
        }],
    })
    .unwrap()
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL fixture with integrated observation/analysis schema"]
async fn pg_numeric_freeze_reconcile_context_and_erasure() {
    let migration = PgPool::open(config("migrate")).await.unwrap();
    migration.bootstrap("hiroute_runtime").await.unwrap();
    migration.install_tier1_schema().await.unwrap();
    migration.install_observation_query_schema().await.unwrap();
    let pool = PgPool::open(config("runtime")).await.unwrap();
    let mut db = pool.get().await.unwrap();
    let tx = db.transaction().await.unwrap();
    let elapsed = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap();
    let now = i64::try_from(elapsed.as_millis()).unwrap();
    let epoch = format!("numeric-test-{}", elapsed.as_nanos());
    let reader = ObservationReaderContext::local_user(
        WorkspaceId::default(),
        "numeric".into(),
        1,
        now + 7_200_000,
        false,
        false,
    )
    .unwrap();
    let mut s = scope(&reader, &epoch, now);
    let w = reader.workspace().as_str();
    crate::observation_query::ingest::lock(&tx, w, &epoch)
        .await
        .unwrap();
    tx.execute("INSERT INTO observation_query_legacy_session VALUES($1,$2,'session','agent','unproven',$3,$3,'complete','unknown',NULL)",&[&w,&epoch,&now]).await.unwrap();
    for (request, at) in [("earlier", now - 5), ("req", now)] {
        let value = (request == "req").then(|| valuation(0));
        s.source_watermark=tx.query_one("INSERT INTO observation_query_request
             (workspace,control_epoch,request_id,session_id,turn_id,started_at_ms,updated_at_ms,
              facts_completeness,summary,valuation,billing,traffic_kind,timeline_facts)
             VALUES ($1,$2,$3,'session','turn',$4,$4,'complete','{}',$5,'[]','normal','[]') RETURNING id",
             &[&w,&epoch,&request,&at,&value]).await.unwrap().get(0);
    }
    tx.execute("INSERT INTO observation_analysis_scope(workspace,control_epoch,id,body,generation,created_ms,expires_ms)
         VALUES ($1,$2,$3,'{}',0,$4,$5)",&[&w,&epoch,&s.id,&now,&s.expires_ms]).await.unwrap();
    tx.execute("INSERT INTO observation_analysis_member(workspace,control_epoch,scope_id,session_id,anchor_id,edge_versions)
         VALUES ($1,$2,$3,'session','anchor','[]')",&[&w,&epoch,&s.id]).await.unwrap();
    tx.execute(
        "INSERT INTO observation_analysis_source VALUES($1,$2,$3,'req','session',$4)",
        &[&w, &epoch, &s.id, &now],
    )
    .await
    .unwrap();
    let q = ObservationAnalysisQueryV1::new(AnalysisViewV1::CostRanking);
    // Queue age and scope creation are not evidence that reconciliation began.
    tx.execute("UPDATE observation_query_numeric_dirty SET queued_ms=$3 WHERE workspace=$1 AND control_epoch=$2",&[&w,&epoch,&now.saturating_sub(60_000)]).await.unwrap();
    let pending = read(&tx, &reader, &epoch, &s, &q, now)
        .await
        .unwrap()
        .progress
        .unwrap();
    assert_eq!((pending.total_requests, pending.processed_requests), (1, 0));
    assert_eq!(pending.status, "pending");
    assert_eq!((pending.started_at_ms, pending.last_progress_at_ms), (0, 0));
    assert_eq!(
        pending.reason.as_deref(),
        Some("reconciliation_not_started")
    );
    let mut routing = ObservationAnalysisQueryV1::new(AnalysisViewV1::Switches);
    routing.request_id = Some("req".into());
    let context = read(&tx, &reader, &epoch, &s, &routing, now).await.unwrap();
    assert!(context.progress.is_none());
    assert_eq!(
        context
            .rows
            .iter()
            .map(|r| r.request_id.as_str())
            .collect::<Vec<_>>(),
        ["earlier", "req"]
    );
    let queued_sequence:i64=tx.query_one("SELECT queue_sequence FROM observation_query_numeric_dirty WHERE workspace=$1 AND control_epoch=$2 AND request_id='req'",&[&w,&epoch]).await.unwrap().get(0);
    for amount in [7, 0] {
        tx.execute("UPDATE observation_query_request SET valuation=$3 WHERE workspace=$1 AND control_epoch=$2 AND request_id='req'",&[&w,&epoch,&valuation(amount)]).await.unwrap();
    }
    assert_eq!(tx.query_one("SELECT queue_sequence FROM observation_query_numeric_dirty WHERE workspace=$1 AND control_epoch=$2 AND request_id='req'",&[&w,&epoch]).await.unwrap().get::<_,i64>(0),queued_sequence,"updates while already dirty do not restart the queue target");
    // The caller's cutoff/event time is intentionally ancient. Durable job
    // times must come from the actual database processing event instead.
    assert_eq!(reconcile(&tx, w, &epoch, 1, 1).await.unwrap(), 1);
    let active = read(&tx, &reader, &epoch, &s, &q, now)
        .await
        .unwrap()
        .progress
        .unwrap();
    let actual=tx.query_one("SELECT target_sequence,started_ms,last_progress_ms,running FROM observation_query_numeric_progress WHERE workspace=$1 AND control_epoch=$2",&[&w,&epoch]).await.unwrap();
    let target: i64 = actual.get(0);
    assert_eq!(target, queued_sequence);
    assert!(actual.get::<_, bool>(3));
    assert!(active.started_at_ms > 1);
    assert_eq!(active.started_at_ms, actual.get::<_, i64>(1));
    assert_eq!(active.last_progress_at_ms, actual.get::<_, i64>(2));
    assert!(active.last_progress_at_ms >= active.started_at_ms);
    tx.execute("UPDATE observation_query_numeric_dirty SET queued_ms=$3 WHERE workspace=$1 AND control_epoch=$2",&[&w,&epoch,&(i64::MAX/2)]).await.unwrap();
    let stalled = read(
        &tx,
        &reader,
        &epoch,
        &s,
        &q,
        active.last_progress_at_ms + 10_000,
    )
    .await
    .unwrap()
    .progress
    .unwrap();
    assert_eq!(stalled.status, "stalled");
    assert_eq!(stalled.started_at_ms, active.started_at_ms);
    assert_eq!(stalled.last_progress_at_ms, active.last_progress_at_ms);
    assert_eq!(stalled.target_ref, active.target_ref);
    // Reopening a connection must reuse the persisted active job clocks,
    // rather than synthesizing new progress from scope creation or queue age.
    tx.commit().await.unwrap();
    drop(db);
    let reopened = PgPool::open(config("runtime")).await.unwrap();
    let mut db = reopened.get().await.unwrap();
    let tx = db.transaction().await.unwrap();
    let after_restart = read(&tx, &reader, &epoch, &s, &q, now)
        .await
        .unwrap()
        .progress
        .unwrap();
    assert_eq!(
        (
            after_restart.started_at_ms,
            after_restart.last_progress_at_ms
        ),
        (active.started_at_ms, active.last_progress_at_ms)
    );
    assert_eq!(after_restart.target_ref, active.target_ref);
    // A new notification outside the active target cannot move that target or
    // prevent this scope's existing covered input from becoming ready.
    tx.execute("UPDATE observation_query_request SET timeline_facts=timeline_facts WHERE workspace=$1 AND control_epoch=$2 AND request_id='earlier'",&[&w,&epoch]).await.unwrap();
    assert_eq!(reconcile(&tx, w, &epoch, 200, 1).await.unwrap(), 1);
    assert_eq!(tx.query_one("SELECT COUNT(*) FROM observation_query_numeric_dirty WHERE workspace=$1 AND control_epoch=$2",&[&w,&epoch]).await.unwrap().get::<_,i64>(0),1);
    let first = read(&tx, &reader, &epoch, &s, &q, now).await.unwrap();
    assert!(first.progress.is_none());
    assert_eq!(first.rows.len(), 1);
    assert_eq!(first.rows[0].anchor_id, "anchor");
    assert_eq!(first.rows[0].recorded[0].known_sum_micros, Some(0));
    let mut pinned = s.clone();
    pinned.e = Some(first.watermark);
    tx.execute("UPDATE observation_query_request SET valuation=$3 WHERE workspace=$1 AND control_epoch=$2 AND request_id='req'",
        &[&w,&epoch,&valuation(u64::MAX)]).await.unwrap();
    let restarted = read(&tx, &reader, &epoch, &s, &q, now)
        .await
        .unwrap()
        .progress
        .unwrap();
    assert_eq!(
        (restarted.started_at_ms, restarted.last_progress_at_ms),
        (0, 0),
        "a completed old job cannot lend timestamps to a new dirty generation"
    );
    assert_eq!(
        restarted.reason.as_deref(),
        Some("reconciliation_not_started")
    );

    assert_eq!(
        read(&tx, &reader, &epoch, &pinned, &q, now)
            .await
            .unwrap()
            .rows[0]
            .recorded[0]
            .known_sum_micros,
        Some(0)
    );
    reconcile(&tx, w, &epoch, 200, now).await.unwrap();
    let second = read(&tx, &reader, &epoch, &s, &q, now).await.unwrap();
    assert!(second.watermark > first.watermark);
    assert_eq!(second.rows[0].recorded[0].known_sum_micros, Some(u64::MAX));
    // Content-only deletion keeps the live accounting source; replay of its
    // unchanged numeric fields acknowledges work without making a new E.
    tx.execute(
        "UPDATE observation_query_request SET timeline_facts='[]',content_completeness='deleted'
        WHERE workspace=$1 AND control_epoch=$2 AND request_id='req'",
        &[&w, &epoch],
    )
    .await
    .unwrap();
    assert_eq!(reconcile(&tx, w, &epoch, 1, now).await.unwrap(), 1);
    assert_eq!(
        read(&tx, &reader, &epoch, &s, &q, now)
            .await
            .unwrap()
            .watermark,
        second.watermark
    );
    assert_eq!(release(&tx, w, &epoch, pinned.e).await.unwrap(), 0);
    assert_eq!(
        read(&tx, &reader, &epoch, &pinned, &q, now)
            .await
            .unwrap()
            .rows[0]
            .recorded[0]
            .known_sum_micros,
        Some(0)
    );
    assert_eq!(
        release(&tx, w, &epoch, Some(second.watermark))
            .await
            .unwrap(),
        1
    );
    assert!(matches!(
        read(&tx, &reader, "other", &s, &q, now).await,
        Err(Error::StalePreview)
    ));
    tx.execute("DELETE FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND request_id='req'", &[&w,&epoch]).await.unwrap();
    assert!(matches!(
        read(&tx, &reader, &epoch, &pinned, &q, now).await,
        Err(Error::StalePreview)
    ));
    let count:i64=tx.query_one("SELECT count(*) FROM observation_query_numeric_version WHERE workspace=$1 AND control_epoch=$2 AND request_id='req'",&[&w,&epoch]).await.unwrap().get(0);
    assert_eq!(count, 0);
    tx.execute(
        "DELETE FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2",
        &[&w, &epoch],
    )
    .await
    .unwrap();
    tx.execute(
        "DELETE FROM observation_analysis_scope WHERE workspace=$1 AND control_epoch=$2",
        &[&w, &epoch],
    )
    .await
    .unwrap();
    tx.execute(
        "DELETE FROM observation_query_legacy_session WHERE workspace=$1 AND control_epoch=$2",
        &[&w, &epoch],
    )
    .await
    .unwrap();
    tx.execute(
        "DELETE FROM observation_query_numeric_progress WHERE workspace=$1 AND control_epoch=$2",
        &[&w, &epoch],
    )
    .await
    .unwrap();
    tx.execute(
        "DELETE FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2",
        &[&w, &epoch],
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
}
