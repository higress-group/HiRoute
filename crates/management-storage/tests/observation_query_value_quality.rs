//! PG production reads compared with an isolated local SQLite semantic oracle.
//! The SQLite store exists only in this test; PgObservationStore never opens it.
use hiroute_control_protocol::v1::{
    BundleVersion, ReportUsageBatchRequest, UsageRecord, UsageStream,
};
use hiroute_domain::*;
use hiroute_integrations::gateway::project_execution_payload;
use hiroute_management_storage::{PgConfig, PgPool, observation_query::PgObservationStore};
use hiroute_observation::{
    DigestAuthority, LocalObservationStore,
    writer::{IngestOutcome, ObservationCommitPort},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, sync::Arc};

#[path = "observation_query_value_quality/api.rs"]
mod api;

#[derive(serde::Deserialize)]
struct Captured {
    epoch: String,
    sequence: u64,
    id: String,
    request: String,
    version: CapturedVersion,
    schema: String,
    digest: Vec<u8>,
    body: Vec<u8>,
}
#[derive(serde::Deserialize)]
struct CapturedVersion {
    workspace_id: String,
    control_epoch: String,
    bundle_revision: u64,
    bundle_sha256: Vec<u8>,
}
fn captured() -> Vec<Captured> {
    serde_json::from_slice(
        &std::fs::read(
            std::env::var("HIROUTE_WAL_CAPTURE").expect("actual captured ordinary Gateway WAL"),
        )
        .unwrap(),
    )
    .unwrap()
}
fn config(role: &str) -> PgConfig {
    let manifest: Value = serde_json::from_slice(
        &std::fs::read(std::env::var("HIROUTE_PG_FIXTURE_MANIFEST").unwrap()).unwrap(),
    )
    .unwrap();
    assert!(
        std::path::Path::new(manifest["root"].as_str().unwrap())
            .join(".hiroute-management-pg-fixture")
            .is_file()
    );
    serde_json::from_slice(&std::fs::read(manifest["configs"][role].as_str().unwrap()).unwrap())
        .unwrap()
}
fn epoch(label: &str) -> String {
    format!(
        "value-quality-{label}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}
async fn setup() -> PgPool {
    let migration = PgPool::open(config("migrate")).await.unwrap();
    migration.bootstrap("hiroute_runtime").await.unwrap();
    migration.install_tier1_schema().await.unwrap();
    migration.install_observation_query_schema().await.unwrap();
    PgPool::open(config("runtime")).await.unwrap()
}
async fn commit(
    pool: &PgPool,
    epoch: &str,
    records: Vec<UsageRecord>,
) -> hiroute_control_protocol::v1::ReportUsageBatchResponse {
    pool.commit_tier1_batch(
        WorkspaceId::DEFAULT,
        epoch,
        &ReportUsageBatchRequest {
            instance: None,
            control_epoch: epoch.into(),
            batch_id: "value-quality".into(),
            records,
        },
    )
    .await
    .unwrap()
}
fn local_reader(now: i64) -> ObservationReaderContext {
    ObservationReaderContext::local_user(
        WorkspaceId::default(),
        "value-quality-reader".into(),
        1,
        now + 100_000,
        false,
        false,
    )
    .unwrap()
}
fn accept(local: &LocalObservationStore, record: &UsageRecord) {
    let fact = project_execution_payload(&record.envelope).unwrap();
    let outcome = local.ingest_fact(&fact, &[]).unwrap();
    assert!(
        matches!(outcome, IngestOutcome::Ack(_)),
        "local semantic oracle rejected request {} sequence {}: {:?}",
        record.request_id,
        record.sequence,
        outcome
    );
}
fn replay_record(c: Captured, epoch: &str) -> UsageRecord {
    assert_eq!(c.version.workspace_id, WorkspaceId::DEFAULT);
    assert!(!c.version.control_epoch.is_empty());
    UsageRecord {
        producer_epoch: c.epoch,
        sequence: c.sequence,
        event_id: c.id,
        request_id: c.request,
        stream: UsageStream::ExecutionFact as i32,
        bundle_version: Some(BundleVersion {
            workspace_id: c.version.workspace_id,
            control_epoch: epoch.into(),
            bundle_revision: c.version.bundle_revision,
            bundle_sha256: c.version.bundle_sha256,
        }),
        envelope_schema: c.schema,
        envelope_sha256: c.digest,
        envelope: c.body,
    }
}

#[test]
#[ignore = "requires owned PostgreSQL and original ordinary Gateway WAL capture"]
fn real_pg_value_report_matches_local_recorded_amount_usage_cache_semantics() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let pool = setup().await;
        let epoch = epoch("amounts");
        let authority = DigestAuthority::new([45; 32]);
        let temporary = tempfile::tempdir().unwrap();
        let local = LocalObservationStore::open(temporary.path().join("oracle"), authority.clone())
            .unwrap();
        let records = captured()
            .into_iter()
            .map(|c| replay_record(c, &epoch))
            .collect::<Vec<_>>();
        assert!(!records.is_empty());
        let now = records
            .iter()
            .map(|r| {
                project_execution_payload(&r.envelope)
                    .unwrap()
                    .occurred_at_unix_nanos
                    / 1_000_000
            })
            .max()
            .unwrap() as i64
            + 1;
        let comparison_prices = api::api_prices(&records);
        let comparison_from = records
            .iter()
            .map(|r| {
                project_execution_payload(&r.envelope)
                    .unwrap()
                    .occurred_at_ms()
                    .unwrap()
            })
            .min()
            .unwrap();
        let committed = commit(&pool, &epoch, records.clone()).await;
        let visible = records
            .iter()
            .filter(|record| {
                committed.committed.iter().any(|watermark| {
                    watermark.producer_epoch == record.producer_epoch
                        && watermark.stream == record.stream
                        && record.sequence <= watermark.through_sequence
                })
            })
            .collect::<Vec<_>>();
        assert_eq!(
            visible.len(),
            48,
            "the retained capture has one unresolved hole; records beyond it stay quarantined"
        );
        for record in visible {
            accept(&local, record);
        }
        while local.settle_pending_valuations(200).unwrap() > 0 {}
        let pg = PgObservationStore::open(config("runtime"), epoch.clone(), Arc::new(authority))
            .unwrap();
        let reader = local_reader(now);
        let query = ObservationValueQueryV2 {
            from_ms: 0,
            to_ms: now + 1,
            session_id: None,
            plan_id: None,
            currency: None,
        };
        let actual = pg
            .observed_value_report(&reader, &query, ValueGroupByV1::None, now)
            .unwrap();
        let expected = local
            .observed_value_report(&reader, &query, ValueGroupByV1::None, now)
            .unwrap();
        assert_eq!(
            actual, expected,
            "PG uses the same request-pinned rates and reported-only usage as the local oracle"
        );
        assert_eq!(
            actual
                .summary
                .usage
                .iter()
                .find(|u| u.metric == "input")
                .unwrap()
                .known_sum,
            Some(9)
        );
        assert_eq!(
            actual
                .summary
                .usage
                .iter()
                .find(|u| u.metric == "output")
                .unwrap()
                .known_sum,
            Some(6)
        );
        assert!(!actual.summary.amounts.is_empty());
        api::compare_reports(
            &pg,
            &local,
            &reader,
            &comparison_prices,
            comparison_from,
            now,
        );
        let day = now / 86_400_000 * 86_400_000;
        let day_query = ObservationValueQueryV2 {
            from_ms: day,
            to_ms: day + 86_400_000,
            ..query.clone()
        };
        assert_eq!(
            pg.observed_value_report(&reader, &day_query, ValueGroupByV1::Day, now)
                .unwrap(),
            local
                .observed_value_report(&reader, &day_query, ValueGroupByV1::Day, now)
                .unwrap()
        );
        let missing_currency = ObservationValueQueryV2 {
            currency: Some("JPY".into()),
            ..query.clone()
        };
        let unknown = pg
            .observed_value_report(&reader, &missing_currency, ValueGroupByV1::None, now)
            .unwrap();
        assert!(unknown.summary.amounts.is_empty());
        assert_eq!(unknown.summary.usage, actual.summary.usage);
        let denied = ObservationReaderContext::run_scoped(
            WorkspaceId::default(),
            "other-run".into(),
            1,
            now + 100_000,
            BTreeSet::from(["unrelated-run".into()]),
            false,
            false,
        )
        .unwrap();
        let private = pg
            .observed_value_report(&denied, &query, ValueGroupByV1::None, now)
            .unwrap();
        assert!(private.summary.amounts.is_empty());
        assert!(private.summary.usage.iter().all(|u| u.known_sum.is_none()));
        let timeout = reader
            .clone()
            .with_query_deadline(std::time::Instant::now());
        assert_eq!(
            pg.observed_value_report(&timeout, &query, ValueGroupByV1::None, now)
                .unwrap_err(),
            ObservationQueryError::ReadTimeout
        );
        let reopened = PgObservationStore::open(
            config("runtime"),
            epoch,
            Arc::new(DigestAuthority::new([45; 32])),
        )
        .unwrap();
        assert_eq!(
            reopened
                .observed_value_report(&reader, &query, ValueGroupByV1::None, now)
                .unwrap(),
            actual
        );
    });
}
fn quality_record(
    template: &Captured,
    epoch: &str,
    sequence: u64,
    request: &str,
    fact: ExecutionFactV1,
    at: u64,
) -> UsageRecord {
    let mut body: Value = serde_json::from_slice(&template.body).unwrap();
    body["sequence"] = json!(sequence);
    body["event_id"] = json!(format!("quality-event-{sequence}"));
    body["producer"]["producer_epoch"] = json!(format!("producer-{epoch}"));
    body["producer"]["stream_id"] = json!(format!("stream-{epoch}"));
    body["correlation"]["conversation_id"] = json!("quality-session");
    body["correlation"]["turn_id"] = json!(format!("quality-turn-{request}"));
    body["correlation"]["request_id"] = json!(request);
    body["attempt_id"] = Value::Null;
    body["occurred_at_unix_nanos"] = json!(at * 1_000_000);
    body["fact"] = serde_json::to_value(fact).unwrap();
    let envelope = serde_json::to_vec(&body).unwrap();
    project_execution_payload(&envelope).unwrap();
    UsageRecord {
        producer_epoch: format!("producer-{epoch}"),
        sequence,
        event_id: format!("quality-event-{sequence}"),
        request_id: request.into(),
        stream: UsageStream::ExecutionFact as i32,
        bundle_version: Some(BundleVersion {
            workspace_id: WorkspaceId::DEFAULT.into(),
            control_epoch: epoch.into(),
            bundle_revision: template.version.bundle_revision,
            bundle_sha256: template.version.bundle_sha256.clone(),
        }),
        envelope_schema: template.schema.clone(),
        envelope_sha256: Sha256::digest(&envelope).to_vec(),
        envelope,
    }
}
fn stage(index: u64, group: ExecutionGroupV1) -> ExecutionFactV1 {
    ExecutionFactV1::AgentTurnFinished {
        history_membership: None,
        opening_cause: None,
        branch_execution: Some(BranchExecutionV1 {
            policy: BranchExecutionPolicyV1 {
                name: "Recorded writing branch".into(),
                extension: None,
                floor_millis: Some(500),
                criteria_digest: None,
            },
            group,
            candidate_index: 0,
        }),
        agent_turn_id: format!("quality-turn-{index}"),
        segment_id: format!("quality-stage-{index}"),
        ordinal: index + 1,
        plan_id: AgentPlanId::parse("legacy/enterprise-smoke").unwrap(),
        plan_revision: 1,
        selected_branch_id: "writing".into(),
        executed_branch_id: Some("writing".into()),
        model_configuration_id: Some("model/quality".into()),
        profile_digest: Some(ObservedProfileDigestV1::from(CanonicalDigest::of_bytes(
            b"quality-profile",
        ))),
        attribution: AgentTurnAttributionV1::Single,
        started_at_ms: 1000 + index * 100,
        finished_at_ms: 1010 + index * 100,
        status: AgentTurnStatusV1::Completed,
        history_partial: false,
        first_request_id: Some(
            LogicalRequestId::parse(format!("quality-request-{index}")).unwrap(),
        ),
        last_request_id: Some(LogicalRequestId::parse(format!("quality-request-{index}")).unwrap()),
    }
}
fn assessment(index: u64, score: f64, partial: bool) -> ExecutionFactV1 {
    ExecutionFactV1::BranchAssessmentRecorded {
        history_membership: None,
        segment_id: format!("quality-stage-{index}"),
        plan_id: AgentPlanId::parse("legacy/enterprise-smoke").unwrap(),
        plan_revision: 1,
        model_configuration_id: "model/quality".into(),
        profile_digest: ObservedProfileDigestV1::from(CanonicalDigest::of_bytes(
            b"quality-profile",
        )),
        trigger_request_id: LogicalRequestId::parse(format!("quality-request-{index}")).unwrap(),
        target_from_turn_id: TurnId::parse(format!("quality-turn-{index}")).unwrap(),
        target_through_turn_id: TurnId::parse(format!("quality-turn-{index}")).unwrap(),
        target_from_ordinal: index + 1,
        target_through_ordinal: index + 1,
        assessed_at_ms: 1020 + index * 100,
        score,
        partial,
        reason: Some("Recorded assessment".into()),
    }
}
#[test]
#[ignore = "requires owned PostgreSQL and original ordinary Gateway WAL capture"]
fn real_pg_quality_matches_local_full_summary_filters_cursor_and_epoch_fences() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async{
        let pool=setup().await;let epoch=epoch("quality");let authority=DigestAuthority::new([46;32]);let temporary=tempfile::tempdir().unwrap();let local=LocalObservationStore::open(temporary.path().join("oracle"),authority.clone()).unwrap();let template=captured().remove(0);
        let mut records=Vec::new();for(index,group,score,partial)in[(0,ExecutionGroupV1::Regular,0.4,false),(1,ExecutionGroupV1::Primary,0.9,true),(2,ExecutionGroupV1::Regular,0.8,false)]{let request=format!("quality-request-{index}");records.push(quality_record(&template,&epoch,index*2+1,&request,stage(index,group),1010+index*100));records.push(quality_record(&template,&epoch,index*2+2,&request,assessment(index,score,partial),1020+index*100));}
        for record in &records{accept(&local,record);}commit(&pool,&epoch,records).await;
        let pg=PgObservationStore::open(config("runtime"),epoch.clone(),Arc::new(authority)).unwrap();let reader=local_reader(5000);let query:PlanQualitySamplesQuery=serde_json::from_value(json!({"plan_id":"legacy/enterprise-smoke","limit":1,"include_routing_observations":true})).unwrap();
        let actual=pg.observed_plan_quality_samples(&reader,&query,5000).unwrap();let expected=local.observed_plan_quality_samples(&reader,&query,5000).unwrap();
        for lean in [false,true] {
            let trust_query=TrustPopulationQueryV1{active_revision:1,plan_id:"legacy/enterprise-smoke".into(),branch_id:None,revision:None,from_ms:Some(1150),to_ms:Some(1300)};
            let (actual_trust,expected_trust)=if lean{(pg.observed_trust_suggestion_population(&reader,&trust_query,5000).unwrap(),local.observed_trust_suggestion_population(&reader,&trust_query,5000).unwrap())}else{(pg.observed_trust_population(&reader,&trust_query,5000).unwrap(),local.observed_trust_population(&reader,&trust_query,5000).unwrap())};
            assert_eq!(trust_shape(&actual_trust),trust_shape(&expected_trust));assert_eq!(actual_trust.active_stages.len(),3,"active revision retains its complete population outside the report time window");assert_eq!(actual_trust.stages.len(),1);
        }
assert_eq!(actual.samples,expected.samples);assert_eq!(actual.summary,expected.summary);assert_eq!(actual.routing_observations,expected.routing_observations);assert_eq!(actual.summary.scored_stage_count,2);assert_eq!(actual.summary.unrated_stage_count,1);assert!(actual.next_cursor.is_some());
        let next=PlanQualitySamplesQuery{cursor:actual.next_cursor.clone(),..query.clone()};let page=pg.observed_plan_quality_samples(&reader,&next,5000).unwrap();assert_ne!(page.samples[0].segment_id,actual.samples[0].segment_id);assert_eq!(page.summary,actual.summary);
        let filtered=PlanQualitySamplesQuery{score_gt:Some(0.5),limit:200,..query.clone()};let page=pg.observed_plan_quality_samples(&reader,&filtered,5000).unwrap();assert_eq!(page.samples.len(),1);assert_eq!(page.summary,actual.summary);assert_eq!(page.samples,local.observed_plan_quality_samples(&reader,&filtered,5000).unwrap().samples);
        let unrated=PlanQualitySamplesQuery{unrated_only:true,limit:200,..query.clone()};assert_eq!(pg.observed_plan_quality_samples(&reader,&unrated,5000).unwrap().samples,local.observed_plan_quality_samples(&reader,&unrated,5000).unwrap().samples);
        let competence=PlanQualitySamplesQuery{competence:Some(PlanCompetenceFilter::MeetsFloor),..query.clone()};assert_eq!(pg.observed_plan_quality_samples(&reader,&competence,5000).unwrap().samples.len(),1);
        let wrong=PlanQualitySamplesQuery{score_gt:Some(0.2),..next.clone()};assert_eq!(pg.observed_plan_quality_samples(&reader,&wrong,5000).unwrap_err(),ObservationQueryError::StalePreview);
        let other_epoch=format!("other-{epoch}");let db=pool.get().await.unwrap();db.execute("INSERT INTO observation_query_meta(workspace,control_epoch,revision,visibility,quality_revision) SELECT workspace,$3,revision,visibility,quality_revision FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2",&[&WorkspaceId::DEFAULT,&epoch,&other_epoch]).await.unwrap();drop(db);let other=PgObservationStore::open(config("runtime"),other_epoch,Arc::new(DigestAuthority::new([46;32]))).unwrap();assert_eq!(other.observed_plan_quality_samples(&reader,&next,5000).unwrap_err(),ObservationQueryError::StalePreview);
        let denied=ObservationReaderContext::run_scoped(WorkspaceId::default(),"unrelated".into(),1,10000,BTreeSet::from(["other-run".into()]),false,false).unwrap();assert!(pg.observed_plan_quality_samples(&denied,&query,5000).unwrap().samples.is_empty());
        let db=pool.get().await.unwrap();db.execute("UPDATE observation_query_meta SET revision=revision+1 WHERE workspace=$1 AND control_epoch=$2",&[&WorkspaceId::DEFAULT,&epoch]).await.unwrap();drop(db);
        assert!(pg.observed_plan_quality_samples(&reader,&next,5000).is_ok(),"ordinary usage ingestion cannot invalidate the unchanged stage population");
        let db=pool.get().await.unwrap();db.execute("UPDATE observation_query_meta SET quality_revision=quality_revision+1 WHERE workspace=$1 AND control_epoch=$2",&[&WorkspaceId::DEFAULT,&epoch]).await.unwrap();drop(db);assert_eq!(pg.observed_plan_quality_samples(&reader,&next,5000).unwrap_err(),ObservationQueryError::StalePreview);
        let fresh=pg.observed_plan_quality_samples(&reader,&query,5000).unwrap();let fresh_next=PlanQualitySamplesQuery{cursor:fresh.next_cursor,..query.clone()};
        let db=pool.get().await.unwrap();db.execute("UPDATE observation_query_meta SET visibility=visibility+1 WHERE workspace=$1 AND control_epoch=$2",&[&WorkspaceId::DEFAULT,&epoch]).await.unwrap();drop(db);assert_eq!(pg.observed_plan_quality_samples(&reader,&fresh_next,5000).unwrap_err(),ObservationQueryError::StalePreview);
    });
}

fn trust_shape(population: &TrustPopulationV1) -> Value {
    let stages = |rows: &[TrustObservedStageV1]| {
        rows.iter().map(|s|json!({"sample":s.sample,"executor":s.executor,"later":s.has_later_turn,"durations":s.request_durations_ms,"rates":s.output_tokens_per_second})).collect::<Vec<_>>()
    };
    json!({"active":stages(&population.active_stages),"stages":stages(&population.stages),"from":population.from_ms,"to":population.to_ms,"retained":population.retained_from_ms})
}
fn relation_record(
    epoch: &str,
    sequence: u64,
    request: &str,
    run: &str,
) -> (UsageRecord, RunObservationLink) {
    let link = RunObservationLink {
        workspace_id: WorkspaceId::default(),
        request_id: LogicalRequestId::parse(request).unwrap(),
        task_id: "quality-task".into(),
        run_id: run.into(),
        producer_epoch: format!("relations-{epoch}"),
        source_event_id: format!("relation-event-{sequence}"),
        plan_id: "legacy/enterprise-smoke".into(),
        plan_revision: "1".into(),
        publication_ref: "quality-publication".into(),
        harness_id: "quality-harness".into(),
        protocol_kind: "responses".into(),
        native_session_id: None,
        native_turn_id: None,
        parent_context_ref: None,
        continued_from_run_id: None,
    };
    let envelope = serde_json::to_vec(&link).unwrap();
    (
        UsageRecord {
            producer_epoch: link.producer_epoch.clone(),
            sequence,
            event_id: link.source_event_id.clone(),
            request_id: request.into(),
            stream: UsageStream::RunRelation as i32,
            bundle_version: Some(BundleVersion {
                workspace_id: WorkspaceId::DEFAULT.into(),
                control_epoch: epoch.into(),
                bundle_revision: 1,
                bundle_sha256: vec![7; 32],
            }),
            envelope_schema: "hiroute.domain.run-observation-link/v1".into(),
            envelope_sha256: Sha256::digest(&envelope).to_vec(),
            envelope,
        },
        link,
    )
}
#[test]
#[ignore = "requires owned PostgreSQL and original ordinary Gateway WAL capture"]
fn real_pg_quality_owner_authorizes_later_run_stage_and_assessment_without_root_payload() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let pool = setup().await;
        let epoch = epoch("run-owner");
        let temporary = tempfile::tempdir().unwrap();
        let authority = DigestAuthority::new([47; 32]);
        let local = LocalObservationStore::open(temporary.path().join("oracle"), authority.clone())
            .unwrap();
        let capture = captured();
        let template = capture
            .iter()
            .find(|r| {
                matches!(
                    project_execution_payload(&r.body).unwrap().fact,
                    ExecutionFactV1::RouteDecision(_)
                )
            })
            .unwrap();
        let root = project_execution_payload(&template.body).unwrap().fact;
        let initial = quality_record(template, &epoch, 1, "quality-root", root, 900);
        let mut finished = stage(0, ExecutionGroupV1::Regular);
        if let ExecutionFactV1::AgentTurnFinished {
            first_request_id,
            last_request_id,
            ..
        } = &mut finished
        {
            *first_request_id = Some(LogicalRequestId::parse("quality-root").unwrap());
            *last_request_id = Some(LogicalRequestId::parse("quality-later").unwrap());
        }
        let mut scored = assessment(0, 0.7, false);
        if let ExecutionFactV1::BranchAssessmentRecorded {
            trigger_request_id, ..
        } = &mut scored
        {
            *trigger_request_id = LogicalRequestId::parse("quality-later").unwrap();
        }
        let later = quality_record(template, &epoch, 2, "quality-later", finished, 1010);
        let grade = quality_record(template, &epoch, 3, "quality-later", scored, 1020);
        for r in [&initial, &later, &grade] {
            accept(&local, r);
        }
        let (root_relation, root_link) = relation_record(&epoch, 1, "quality-root", "root-run");
        let (later_relation, later_link) = relation_record(&epoch, 2, "quality-later", "later-run");
        local.link_observed_request(&root_link).unwrap();
        local.link_observed_request(&later_link).unwrap();
        commit(
            &pool,
            &epoch,
            vec![initial, later, grade, root_relation, later_relation],
        )
        .await;
        let pg = PgObservationStore::open(config("runtime"), epoch, Arc::new(authority)).unwrap();
        let query: PlanQualitySamplesQuery =
            serde_json::from_value(json!({"plan_id":"legacy/enterprise-smoke","limit":200}))
                .unwrap();
        let reader = ObservationReaderContext::run_scoped(
            WorkspaceId::default(),
            "root-owner".into(),
            1,
            10000,
            BTreeSet::from(["root-run".into()]),
            false,
            false,
        )
        .unwrap();
        let actual = pg
            .observed_plan_quality_samples(&reader, &query, 5000)
            .unwrap();
        let expected = local
            .observed_plan_quality_samples(&reader, &query, 5000)
            .unwrap();
        assert_eq!(actual.samples, expected.samples);
        assert_eq!(actual.summary, expected.summary);
        assert_eq!(
            actual.samples.len(),
            1,
            "the root request has no finished/assessment payload of its own"
        );
        assert_eq!(actual.samples[0].run_id.as_deref(), Some("root-run"));
        assert_eq!(actual.samples[0].assessment.as_ref().unwrap().score, 0.7);
        assert!(
            actual.samples[0]
                .assessment
                .as_ref()
                .unwrap()
                .evidence_available
        );
        assert_eq!(actual.summary.scored_stage_count, 1);
        let later_reader = ObservationReaderContext::run_scoped(
            WorkspaceId::default(),
            "later-member".into(),
            1,
            10000,
            BTreeSet::from(["later-run".into()]),
            false,
            false,
        )
        .unwrap();
        assert!(
            pg.observed_plan_quality_samples(&later_reader, &query, 5000)
                .unwrap()
                .samples
                .is_empty(),
            "a later stage member cannot replace its recorded root run authority"
        );
    });
}
#[test]
#[ignore = "requires owned PostgreSQL and original ordinary Gateway WAL capture"]
fn real_pg_value_projection_numeric_boundary_fixture_preserves_u64_without_wrapping() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async{
        let pool=setup().await;let epoch=epoch("numeric-boundary");let records=captured().into_iter().map(|r|replay_record(r,&epoch)).collect::<Vec<_>>();commit(&pool,&epoch,records).await;
        let db=pool.get().await.unwrap();let rows=db.query("SELECT request_id,valuation FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 ORDER BY id LIMIT 3",&[&WorkspaceId::DEFAULT,&epoch]).await.unwrap();assert_eq!(rows.len(),3);
        let ids=rows.iter().map(|r|r.get::<_,String>(0)).collect::<Vec<_>>();let originals=rows.iter().map(|r|serde_json::from_str::<ObservationValuationSummaryV2>(&r.get::<_,String>(1)).unwrap()).collect::<Vec<_>>();
        db.execute("DELETE FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND NOT request_id=ANY($3::text[])",&[&WorkspaceId::DEFAULT,&epoch,&ids]).await.unwrap();drop(db);
        let pg=PgObservationStore::open(config("runtime"),epoch.clone(),Arc::new(DigestAuthority::new([48;32]))).unwrap();let query=ObservationValueQueryV2{from_ms:0,to_ms:i64::MAX,session_id:None,plan_id:None,currency:Some("USD".into())};let reader=local_reader(5000);
        // This controlled projection fixture isolates aggregate numeric storage bounds;
        // normal raw-WAL pricing equivalence is exercised by the separate production case.
        for (values,expected) in [([i64::MAX as u64,1,0],Some(9_223_372_036_854_775_808)),([i64::MAX as u64,i64::MAX as u64,0],Some(u64::MAX-1)),([i64::MAX as u64,i64::MAX as u64,1],Some(u64::MAX)),([i64::MAX as u64,i64::MAX as u64,2],None)]{
            let db=pool.get().await.unwrap();for ((id,original),amount)in ids.iter().zip(&originals).zip(values){let mut value=original.clone();value.pending=false;value.terminal_observed=true;value.facts_partial=false;value.unknown_attempt_count=Some(0);value.amounts=vec![ObservationValuationAmountV2{currency:"USD".into(),valuation_kind:PriceValuationKindV1::UsageEstimate,known_sum_micros:Some(amount),coverage:ObservationMetricCoverageV2::Complete,missing_attempt_count:0}];db.execute("UPDATE observation_query_request SET valuation=$4,traffic_kind='normal' WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",&[&WorkspaceId::DEFAULT,&epoch,id,&serde_json::to_string(&value).unwrap()]).await.unwrap();}drop(db);
            let summary=pg.observed_value_totals(&reader,&query,5000).unwrap();assert_eq!(summary.amounts.len(),1);assert_eq!(summary.amounts[0].known_sum_micros,expected);if expected.is_none(){assert_eq!(summary.amounts[0].coverage,ObservationMetricCoverageV2::Unknown);}
        }
    });
}
