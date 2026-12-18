//! Component PG scenarios use admitted contract fixtures and a Local semantic oracle.
use super::*;
use crate::{PgConfig, PgPool};
use hiroute_control_protocol::v1::{
    BundleVersion, ReportUsageBatchRequest, UsageRecord, UsageStream,
};
use hiroute_integrations::gateway::project_execution_payload;
use hiroute_observation::{
    DigestAuthority, LocalObservationStore,
    writer::{IngestOutcome, ObservationCommitPort},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
#[derive(serde::Deserialize)]
struct Captured {
    version: CapturedVersion,
    schema: String,
    body: Vec<u8>,
}

#[derive(serde::Deserialize)]
struct CapturedVersion {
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

fn membership(ids: &[&str], revision: u64) -> HistoryMembershipV1 {
    HistoryMembershipV1 {
        version: 1,
        branch_id: "writing".into(),
        revision,
        request_ids: ids.iter().map(|id| (*id).into()).collect(),
        clipped: false,
        relation: HistoryRelationV1::Root,
        source_unverified: false,
        association_unverified: false,
        capture_partial: false,
    }
}
fn transition(id: &str) -> AnalysisTransitionV1 {
    AnalysisTransitionV1 {
        kind: AnalysisTransitionKindV1::InitialSelection,
        session_id: "quality-session".into(),
        request_id: id.into(),
        previous_session_id: None,
        previous_request_id: None,
        at_ms: 1000,
        previous_model: None,
        model: AnalysisModelV1::default(),
        model_changed: None,
        reasoning_changed: None,
        completeness: "complete".into(),
        receipt_id: None,
        reason: None,
        decision_failure: None,
    }
}
async fn page(
    pool: &PgPool,
    epoch: &str,
    ids: &[&str],
    failure: bool,
) -> Vec<AnalysisTransitionV1> {
    let mut db = pool.get().await.unwrap();
    let tx = db.transaction().await.unwrap();
    let mut values = ids.iter().map(|id| transition(id)).collect::<Vec<_>>();
    hydrate(&tx, &local_reader(5000), epoch, &mut values, failure, 5000)
        .await
        .unwrap();
    values
}
fn oracle(local: &LocalObservationStore) -> Vec<AnalysisTransitionV1> {
    let mut query = ObservationAnalysisQueryV1::new(AnalysisViewV1::Routing);
    query.session_id = Some("quality-session".into());
    query.include_decision_failure = true;
    let range = AnalysisTimeRangeV1 {
        requested_from_ms: 0,
        requested_to_ms: 5001,
        effective_from_ms: 0,
        effective_to_ms: 5001,
        from_utc_offset_seconds: 0,
        to_utc_offset_seconds: 0,
        clipped_for_retention: false,
    };
    local
        .observation_analysis(&local_reader(5000), &query, Some(&range), None, 5000)
        .unwrap()
        .transitions
}
fn same_reasons(actual: &[AnalysisTransitionV1], expected: &[AnalysisTransitionV1]) {
    for value in actual {
        let expected = expected
            .iter()
            .find(|row| row.request_id == value.request_id)
            .unwrap_or_else(|| panic!("Local routing oracle lacks {}", value.request_id));
        assert_eq!(
            serde_json::to_value(&value.reason).unwrap(),
            serde_json::to_value(&expected.reason).unwrap()
        );
        assert_eq!(value.decision_failure, expected.decision_failure);
    }
}
#[test]
#[ignore = "requires owned PostgreSQL and original ordinary Gateway WAL capture"]
fn real_pg_reasons_match_local_membership_assessment_replay_and_narrow_hydration() {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
        let pool = setup().await;
        let epoch = epoch("reasons-membership");
        let dir = tempfile::tempdir().unwrap();
        let local = LocalObservationStore::open(dir.path().join("oracle"), DigestAuthority::new([89;32])).unwrap();
        let capture = captured();
        let template = capture.iter().find(|record| matches!(project_execution_payload(&record.body).unwrap().fact, ExecutionFactV1::RouteDecision(_))).unwrap();
        let route = project_execution_payload(&template.body).unwrap().fact;
        let mut records = (0..3).map(|index| quality_record(template, &epoch, index + 1, &format!("quality-request-{index}"), route.clone(), 900 + index * 10)).collect::<Vec<_>>();
        let mut finished = stage(0, ExecutionGroupV1::Regular);
        if let ExecutionFactV1::AgentTurnFinished {history_membership, last_request_id, ..} = &mut finished {
            *history_membership = Some(membership(&["quality-request-0", "quality-request-1"], 1));
            *last_request_id = Some(LogicalRequestId::parse("quality-request-1").unwrap());
        }
        let mut scored = assessment(0, 0.7, false);
        if let ExecutionFactV1::BranchAssessmentRecorded {history_membership, ..} = &mut scored {
            *history_membership = Some(membership(&["quality-request-0"], 1));
        }
        records.push(quality_record(template, &epoch, 4, "quality-request-0", finished.clone(), 1010));
        records.push(quality_record(template, &epoch, 5, "quality-request-0", scored, 1020));
        for record in &records {accept(&local, record);}
        commit(&pool, &epoch, records.clone()).await;
        let ids = ["quality-request-0", "quality-request-1", "quality-request-2"];
        let values = page(&pool, &epoch, &ids, true).await;
        same_reasons(&values, &oracle(&local));
        assert!(values[0].reason.as_ref().unwrap().assessment.as_ref().unwrap().partial);
        assert!(values[1].reason.as_ref().unwrap().assessment.is_none());
        assert!(values[2].reason.is_none(), "a route alone cannot invent a stage");
        // A later revision adds membership; replaying the prior event must not restore its ordering/state.
        let mut expanded = membership(&["quality-request-2"], 2);
        expanded.request_ids.extend((0..256).map(|index| format!("uncaptured-history-{index}")));
        if let ExecutionFactV1::AgentTurnFinished {history_membership, started_at_ms, ..} = &mut finished {
            *history_membership = Some(expanded);
            *started_at_ms = 900;
        }
        let revision = quality_record(template, &epoch, 6, "quality-request-0", finished, 1030);
        accept(&local, &revision);
        commit(&pool, &epoch, vec![revision.clone()]).await;
        let mut db = pool.get().await.unwrap();
        let tx = db.transaction().await.unwrap();
        let facts = records.iter().chain(std::iter::once(&revision)).map(|record| project_execution_payload(&record.envelope).unwrap()).collect::<Vec<_>>();
        project(&tx, WorkspaceId::DEFAULT, &epoch, &facts).await.unwrap();
        let members = tx.query("SELECT request_id,first_at_ms FROM observation_analysis_reason_member WHERE workspace=$1 AND control_epoch=$2 ORDER BY request_id", &[&WorkspaceId::DEFAULT, &epoch]).await.unwrap();
        assert!(members.iter().all(|row| row.get::<_,i64>(1) == 900), "retained members follow a newly observed earlier stage start");
        let indexed = members.iter().map(|row| row.get::<_,String>(0)).collect::<BTreeSet<_>>();
        assert_eq!(indexed.len(), 259, "valid history membership has no 128-request cap");
        assert!(ids.iter().all(|id| indexed.contains(*id)));
        tx.commit().await.unwrap(); drop(db);
        same_reasons(&page(&pool, &epoch, &ids, true).await, &oracle(&local));
        // Unrelated corrupt stage envelopes sharing the same request are not hydrated.
        let db = pool.get().await.unwrap();
        db.execute("UPDATE observation_query_request SET quality=(quality::jsonb || '[{\"fact\":{\"kind\":\"agent_turn_finished\",\"segment_id\":\"unrelated-corrupt-stage\"}}]'::jsonb)::text WHERE workspace=$1 AND control_epoch=$2 AND request_id='quality-request-0'", &[&WorkspaceId::DEFAULT, &epoch]).await.unwrap();
        drop(db);
        same_reasons(&page(&pool, &epoch, &ids, true).await, &oracle(&local));
    });
}
fn failed_route(mut fact: ExecutionFactV1) -> ExecutionFactV1 {
    let ExecutionFactV1::RouteDecision(route) = &mut fact else {
        panic!("route fixture")
    };
    route.complexity = Some(BranchDecisionV1 {
        extension_reason: None,
        decision_protocol: Some(DecisionProtocolV1::LocalRules),
        routing_observation: None,
        policy: None,
        competence_trigger: None,
        execution_group: ExecutionGroupV1::Regular,
        simple_probability: None,
        simple_threshold_millis: None,
        selection_reason: ModelGroupReasonV1::Heuristic,
        strategy_id: "hiroute-complexity-v1".into(),
        schema_version: "hiroute-route-strategy-v1".into(),
        payload_digest: CanonicalDigest::of_bytes(b"failure-fixture"),
        branch_id: "writing".into(),
        complexity_score: Some(4),
        threshold: Some(3),
        decision_source: ComplexityDecisionSourceV1::BuiltinRules,
        reason_codes: vec![ComplexityReasonCodeV1::MultiConstraint],
        matched_user_phrase_ids: vec![],
        fallback_used: true,
        classification_duration_micros: Some(125),
        fallback_reason: Some(ClassifierFallbackReasonV1::Timeout),
    });
    route.decision_failure = Some(DecisionFallbackEvidenceV1 {
        service: None,
        failure: DecisionFailureV1 {
            kind: DecisionFailureKindV1::Timeout,
            http_status: None,
        },
        source: ComplexityDecisionSourceV1::BuiltinRules,
    });
    fact
}
#[test]
#[ignore = "requires owned PostgreSQL and original ordinary Gateway WAL capture"]
fn real_pg_reasons_legacy_order_failure_cardinality_and_retirement() {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
        let pool = setup().await;
        let epoch = epoch("reasons-legacy");
        let dir = tempfile::tempdir().unwrap();
        let local = LocalObservationStore::open(dir.path().join("oracle"), DigestAuthority::new([90;32])).unwrap();
        let capture = captured();
        let template = capture.iter().find(|record| matches!(project_execution_payload(&record.body).unwrap().fact, ExecutionFactV1::RouteDecision(_))).unwrap();
        let route = failed_route(project_execution_payload(&template.body).unwrap().fact);
        let records = vec![
            quality_record(template, &epoch, 1, "quality-request-0", route.clone(), 900),
            quality_record(template, &epoch, 2, "quality-request-1", route.clone(), 910),
            quality_record(template, &epoch, 3, "quality-request-2", route.clone(), 920),
            quality_record(template, &epoch, 4, "quality-request-0", stage(0, ExecutionGroupV1::Regular), 1010),
        ];
        for record in &records {accept(&local, record);}
        commit(&pool, &epoch, records.clone()).await;
        let ids = ["quality-request-0", "quality-request-1", "quality-request-2"];
        let values = page(&pool, &epoch, &ids, true).await;
        same_reasons(&values, &oracle(&local));
        assert!(values[0].reason.is_some());
        assert!(values[1].reason.is_none());
        assert!(values.iter().all(|row| row.decision_failure.is_some()));
        assert!(page(&pool, &epoch, &ids, false).await.iter().all(|row| row.decision_failure.is_none()));
        // A second route is invalid production input; the immutable Local
        // projection rejects it without consuming the next sequence.
        let duplicate = quality_record(template, &epoch, 5, "quality-request-1", route, 1030);
        let rejected = project_execution_payload(&duplicate.envelope).unwrap();
        let outcome = local.ingest_fact(&rejected, &[]).unwrap();
        let IngestOutcome::Nack(nack) = outcome else { panic!("a second route must be rejected") };
        assert!(matches!(nack.detail, ObservationNackDetailV1::ImmutableProjectionConflict {..}));
        assert_eq!(nack.expected_sequence, 5);
        same_reasons(&page(&pool, &epoch, &ids, true).await, &oracle(&local));
        // Inject one explicit corrupt-storage carrier to exercise the defensive
        // LIMIT 2 read; never pass this state off as a valid second route ingest.
        let rejected_body = encode(&rejected).unwrap();
        let rejected_digest = CanonicalDigest::of_bytes(rejected_body.as_bytes()).to_string();
        let rejected_size = i64::try_from(rejected_body.len()).unwrap();
        let db = pool.get().await.unwrap();
        assert_eq!(db.execute("INSERT INTO observation_analysis_reason_decision(workspace,control_epoch,request_id,event_key,session_id,digest,carrier_bytes,detail) SELECT workspace,control_epoch,request_id,'controlled-corrupt-route-carrier',session_id,$4,$5,detail FROM observation_analysis_reason_decision WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3", &[&WorkspaceId::DEFAULT, &epoch, &ids[1], &rejected_digest, &rejected_size]).await.unwrap(), 1);
        println!("controlled corrupt route carrier source digest: {rejected_digest}");
        drop(db);
        let values = page(&pool, &epoch, &ids, true).await;
        same_reasons(&[values[0].clone(), values[2].clone()], &oracle(&local));
        assert!(values[1].reason.is_none());
        assert!(values[1].decision_failure.is_none());
        let db = pool.get().await.unwrap();
        db.execute("DELETE FROM observation_analysis_reason_decision WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND event_key='controlled-corrupt-route-carrier'", &[&WorkspaceId::DEFAULT, &epoch, &ids[1]]).await.unwrap();
        drop(db);
        same_reasons(&page(&pool, &epoch, &ids, true).await, &oracle(&local));
        // Equal start times choose lexical segment order, regardless of arrival order.
        let mut tied = stage(1, ExecutionGroupV1::Regular);
        if let ExecutionFactV1::AgentTurnFinished {segment_id, started_at_ms, first_request_id, last_request_id, ..} = &mut tied {
            *segment_id = "a-tie".into(); *started_at_ms = 1000;
            *first_request_id = Some(LogicalRequestId::parse("quality-request-0").unwrap());
            *last_request_id = Some(LogicalRequestId::parse("quality-request-0").unwrap());
        }
        let tied_record = quality_record(template, &epoch, 5, "quality-request-0", tied, 1110);
        accept(&local, &tied_record);commit(&pool, &epoch, vec![tied_record]).await;
        let values = page(&pool, &epoch, &ids, true).await;
        same_reasons(&values, &oracle(&local));
        assert_eq!(values[0].reason.as_ref().unwrap().segment_id, "a-tie");
        let pg = crate::observation_query::PgObservationStore::open(config("runtime"), epoch.clone(), std::sync::Arc::new(DigestAuthority::new([90;32]))).unwrap();
        let query: PlanQualitySamplesQuery = serde_json::from_value(json!({"session_id":"quality-session","limit":200,"include_routing_observations":true})).unwrap();
        let full = pg.observed_plan_quality_samples(&local_reader(5000), &query, 5000).unwrap();
        assert_eq!(full.samples.len(), 2);
        for filtered in [PlanQualitySamplesQuery {segment_id: Some("a-tie".into()), ..query.clone()}, PlanQualitySamplesQuery {segment_ids: vec!["a-tie".into()], ..query.clone()}] {
            let actual = pg.observed_plan_quality_samples(&local_reader(5000), &filtered, 5000).unwrap();
            let expected = local.observed_plan_quality_samples(&local_reader(5000), &filtered, 5000).unwrap();
            assert_eq!(actual.samples, expected.samples);
            assert_eq!(actual.summary, expected.summary);
            assert_eq!(actual.summary, full.summary, "detail segment filters preserve the complete public summary");
            assert_eq!(actual.samples.len(), 1);
        }
        // A complete persistent turn membership admits legacy interior requests; partial does not.
        let state = hiroute_observation::query_v2::ProjectedTurnMember {
            agent_turn_id: "quality-turn-1".into(), ordinal: 2, producer_epoch: format!("producer-{epoch}"),
            partial: false, membership_conflict: false, branch_id: None,
            segment_id: Some("a-tie".into()), first_request_id: Some("quality-request-0".into()),
            last_request_id: Some("quality-request-0".into()), membership_revision: 0, admission_digest: None,
        };
        let mut db = pool.get().await.unwrap();let tx = db.transaction().await.unwrap();
        tx.execute("INSERT INTO observation_query_turn_member(workspace,control_epoch,request_id,state) VALUES($1,$2,$3,$4) ON CONFLICT(workspace,control_epoch,request_id) DO UPDATE SET state=excluded.state", &[&WorkspaceId::DEFAULT, &epoch, &ids[2], &encode(&state).unwrap()]).await.unwrap();
        assert_eq!(candidate(&tx, WorkspaceId::DEFAULT, &epoch, "quality-session", ids[2]).await.unwrap().unwrap().segment, "a-tie");
        let mut partial = state; partial.partial = true;
        tx.execute("UPDATE observation_query_turn_member SET state=$4 WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3", &[&WorkspaceId::DEFAULT, &epoch, &ids[2], &encode(&partial).unwrap()]).await.unwrap();
        assert!(candidate(&tx, WorkspaceId::DEFAULT, &epoch, "quality-session", ids[2]).await.unwrap().is_none());
        // Content retirement preserves stage metadata and permanently suppresses carrier replay.
        tx.execute("INSERT INTO observation_query_tombstone(workspace,control_epoch,request_id,session_id,content_only,delete_rollups,deleted_at_ms) VALUES($1,$2,$3,'quality-session',true,false,5000)", &[&WorkspaceId::DEFAULT,&epoch,&ids[0]]).await.unwrap();
        erase_request(&tx, WorkspaceId::DEFAULT, &epoch, ids[0], true).await.unwrap();
        project(&tx, WorkspaceId::DEFAULT, &epoch, &[project_execution_payload(&records[0].envelope).unwrap()]).await.unwrap();
        assert_eq!(tx.query_one("SELECT count(*) FROM observation_analysis_reason_decision WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3", &[&WorkspaceId::DEFAULT,&epoch,&ids[0]]).await.unwrap().get::<_,i64>(0),0);
        tx.commit().await.unwrap(); drop(db);
        let values = page(&pool,&epoch,&ids,true).await;
        assert!(values[0].reason.is_some()); assert!(values[0].reason.as_ref().unwrap().selection.is_none());
        assert!(values[0].decision_failure.is_none());
        // Removing the stage's retired last request removes the reason for all its members.
        let mut db = pool.get().await.unwrap(); let tx = db.transaction().await.unwrap();
        erase_request(&tx,WorkspaceId::DEFAULT,&epoch,ids[0],false).await.unwrap();
        tx.execute("DELETE FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3", &[&WorkspaceId::DEFAULT,&epoch,&ids[0]]).await.unwrap();
        assert!(candidate(&tx,WorkspaceId::DEFAULT,&epoch,"quality-session",ids[0]).await.unwrap().is_none());
        tx.commit().await.unwrap();
    });
}

#[test]
#[ignore = "requires owned PostgreSQL and original ordinary Gateway WAL capture"]
fn real_pg_same_revision_clipping_uses_stream_sequence_not_request_row_order() {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
        let pool = setup().await;
        let epoch = epoch("reasons-clipped-order");
        let capture = captured();
        let template = capture.iter().find(|record| matches!(project_execution_payload(&record.body).unwrap().fact, ExecutionFactV1::RouteDecision(_))).unwrap();
        let route = project_execution_payload(&template.body).unwrap().fact;
        let mut records = vec![quality_record(template, &epoch, 1, "quality-request-0", route, 900)];
        for (sequence, carrier, label) in [(2, "z-earlier-carrier", "earlier"), (3, "a-later-carrier", "later")] {
            let mut history = membership(&["quality-request-0"], 1);
            history.request_ids.extend((0..30_000).map(|index| format!("history-{label}-{index:05}-{}", "x".repeat(80))));
            history.validate().unwrap();
            let mut finished = stage(0, ExecutionGroupV1::Regular);
            if let ExecutionFactV1::AgentTurnFinished {history_membership, ..} = &mut finished {
                *history_membership = Some(history);
            }
            records.push(quality_record(template, &epoch, sequence, carrier, finished, 1010));
        }
        commit(&pool, &epoch, records).await;
        let mut db = pool.get().await.unwrap();let tx = db.transaction().await.unwrap();
        let row_order = tx.query("SELECT (f->>'sequence')::bigint FROM observation_query_request r CROSS JOIN LATERAL jsonb_array_elements(r.quality::jsonb) f WHERE r.workspace=$1 AND r.control_epoch=$2 AND f->'fact'->>'kind'='agent_turn_finished' ORDER BY r.id", &[&WorkspaceId::DEFAULT,&epoch]).await.unwrap();
        assert_eq!(row_order.iter().map(|row| row.get::<_,i64>(0)).collect::<Vec<_>>(), [3,2], "fixture reverses actual source order in request storage");
        let query: PlanQualitySamplesQuery = serde_json::from_value(json!({"session_id":"quality-session","segment_id":"quality-stage-0","limit":1})).unwrap();
        let (mut stages, _) = quality::load(&tx, &local_reader(5000), &epoch, &query, 5000).await.unwrap();
        let stage = stages.remove("quality-stage-0").unwrap();
        let reconstructed = stage.history.unwrap();
        assert!(reconstructed.clipped);
        assert!(reconstructed.request_ids.len() > 30_000);
        assert!(reconstructed.request_ids[1].starts_with("history-later-"), "latest same-revision membership establishes the retained prefix");
        let projected: HistoryMembershipV1 = decode(&tx.query_one("SELECT history FROM observation_analysis_reason_stage WHERE workspace=$1 AND control_epoch=$2 AND segment_id='quality-stage-0'", &[&WorkspaceId::DEFAULT,&epoch]).await.unwrap().get::<_,String>(0)).unwrap();
        assert_eq!(reconstructed, projected, "selected-stage hydration and ingestion agree despite reversed request order");
        let members = tx.query("SELECT request_id FROM observation_analysis_reason_member WHERE workspace=$1 AND control_epoch=$2 AND segment_id='quality-stage-0'", &[&WorkspaceId::DEFAULT,&epoch]).await.unwrap();
        assert_eq!(members.into_iter().map(|row|row.get::<_,String>(0)).collect::<BTreeSet<_>>(), projected.request_ids.iter().cloned().collect::<BTreeSet<_>>(), "clipped-away old members are removed and the complete new membership is indexed");
        let plan = tx.query("EXPLAIN (COSTS OFF) SELECT segment_id FROM observation_analysis_reason_member WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND segment_id='quality-stage-0'", &[&WorkspaceId::DEFAULT,&epoch,&projected.request_ids[1]]).await.unwrap().into_iter().map(|row|row.get::<_,String>(0)).collect::<Vec<_>>().join("\n");
        assert!(plan.contains("Index") && !plan.contains("Seq Scan"), "exact member lookup must use the index on the full-sized stage: {plan}");
        println!("reason membership point lookup plan: {plan}");
    });
}
