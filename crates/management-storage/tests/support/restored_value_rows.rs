//! Explicit checkpoint/current fixtures for the native value-reader component.
use super::common::Fixture;
use hiroute_domain::*;
use hiroute_management_storage::tier1::BilledAttempt;
use hiroute_observation::valuation::ReportedAttemptUsage;
use serde_json::json;

pub(super) fn literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

pub(super) fn lineage(fixture: &Fixture, workspace: &WorkspaceId, old: &str, current: &str) {
    let w = literal(workspace.as_str());
    let old = literal(old);
    let current = literal(current);
    fixture.operator_sql(&format!("INSERT INTO hiroute.gateway_control_epochs(workspace_id,control_epoch,previous_control_epoch,recovery_id,recovery_ready) VALUES({w},{current},{old},'value-read-recovery',true); UPDATE hiroute.gateway_sync_workspaces SET control_epoch={current} WHERE workspace_id={w}; CREATE TABLE IF NOT EXISTS hiroute.observation_recovery_lineage(workspace text NOT NULL,control_epoch text NOT NULL,recovery_id text NOT NULL,checkpoint_control_epoch text NOT NULL,checkpoint_inventory_sha256 text NOT NULL,read_epochs text[] NOT NULL,PRIMARY KEY(workspace,control_epoch)); REVOKE ALL ON hiroute.observation_recovery_lineage FROM PUBLIC,hiroute_runtime; GRANT SELECT ON hiroute.observation_recovery_lineage TO hiroute_runtime; INSERT INTO hiroute.observation_recovery_lineage VALUES({w},{current},'value-read-recovery',{old},repeat('a',64),ARRAY[{old},{current}]); INSERT INTO hiroute.observation_query_meta(workspace,control_epoch) VALUES({w},{old}),({w},{current});"));
}

#[allow(clippy::too_many_arguments)]
pub(super) fn request(
    fixture: &Fixture,
    workspace: &WorkspaceId,
    epoch: &str,
    request: &str,
    session: &str,
    time: i64,
    amount: u64,
    input: u64,
    read: u64,
    run: &str,
) {
    let value = ObservationValuationSummaryV2 {
        schema: "hiroute.observation.valuation-summary/v2".into(),
        request_id: LogicalRequestId::parse(request).unwrap(),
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
    };
    let billed = vec![BilledAttempt {
        attempt_id: format!("attempt-{request}"),
        model: "value-model".into(),
        ordinal: 0,
        bundle_revision: 1,
        publication_revision: "retained-v1".into(),
        usage: ReportedAttemptUsage {
            input: Some(input),
            output: Some(2),
            cache_read: Some(read),
            cache_write: Some(0),
            reasoning: Some(0),
        },
        valuation: None,
        pricing: None,
    }];
    fixture.operator_sql(&format!("INSERT INTO hiroute.observation_query_request(workspace,control_epoch,request_id,session_id,turn_id,plan_id,facts_completeness,started_at_ms,updated_at_ms,summary,valuation,billing,traffic_kind) VALUES({},{},{},{},'value-turn','value-plan','complete',{time},{time},'{{}}',{},{} ,'normal'); INSERT INTO hiroute.observation_query_relation(workspace,control_epoch,request_id,body,scope_digest,run_id) VALUES({},{},{},'{{}}','seeded-component',{});",
        literal(workspace.as_str()),literal(epoch),literal(request),literal(session),literal(&serde_json::to_string(&value).unwrap()),literal(&serde_json::to_string(&billed).unwrap()),literal(workspace.as_str()),literal(epoch),literal(request),literal(run)));
}

pub(super) fn archived(
    fixture: &Fixture,
    workspace: &WorkspaceId,
    epoch: &str,
    session: &str,
    day: i64,
    amount: u64,
) {
    let sum = |known: Option<u64>| json!({"known":known,"missing":0,"overflow":false});
    let aggregate = json!({"pending":0,"provisional":0,"unknown":0,"excluded":0,"normal_pending":0,
        "normal_provisional":0,"unvalued":0,"amounts":{"USD":{"usage_estimate":sum(Some(amount))}},
        "usage":[sum(None),sum(None),sum(None),sum(None),sum(None)],
        "cache":{"read":0,"input":0,"eligible":0,"total":0,"zero":0,"missing":0,"invalid":0,"overflow":false}});
    fixture.operator_sql(&format!("INSERT INTO hiroute.observation_query_archive(workspace,control_epoch,session_id,day,plan_id,aggregate) VALUES({},{},{},{day},'value-plan',{})",literal(workspace.as_str()),literal(epoch),literal(session),literal(&aggregate.to_string())));
}

pub(super) fn tombstone(
    fixture: &Fixture,
    workspace: &WorkspaceId,
    epoch: &str,
    session: &str,
    content: bool,
    rollups: bool,
    now: i64,
) {
    fixture.operator_sql(&format!("INSERT INTO hiroute.observation_query_session_tombstone(workspace,control_epoch,session_id,content_only,delete_rollups,deleted_at_ms,through_ms) VALUES({},{},{},{content},{rollups},{now},{now}) ON CONFLICT(workspace,control_epoch,session_id) DO UPDATE SET content_only=excluded.content_only,delete_rollups=excluded.delete_rollups; UPDATE hiroute.observation_query_meta SET visibility=visibility+1 WHERE workspace={} AND control_epoch={}",literal(workspace.as_str()),literal(epoch),literal(session),literal(workspace.as_str()),literal(epoch)));
}

pub(super) fn remove_duplicate(
    fixture: &Fixture,
    workspace: &WorkspaceId,
    epoch: &str,
    request: &str,
) {
    for table in ["observation_query_relation", "observation_query_request"] {
        fixture.operator_sql(&format!(
            "DELETE FROM hiroute.{table} WHERE workspace={} AND control_epoch={} AND request_id={}",
            literal(workspace.as_str()),
            literal(epoch),
            literal(request)
        ));
    }
}

pub(super) fn fingerprint(fixture: &Fixture, workspace: &WorkspaceId, epoch: &str) -> String {
    fixture.runtime().block_on(async {
        let pool = hiroute_management_storage::PgPool::open(fixture.config("runtime")).await.unwrap();
        let db = pool.get().await.unwrap();
        let raw: String = db.query_one("SELECT jsonb_build_object('requests',(SELECT jsonb_agg(to_jsonb(r) ORDER BY request_id) FROM observation_query_request r WHERE workspace=$1 AND control_epoch=$2),'archives',(SELECT jsonb_agg(to_jsonb(a) ORDER BY id) FROM observation_query_archive a WHERE workspace=$1 AND control_epoch=$2))::text", &[&workspace.as_str(), &epoch]).await.unwrap().get(0);
        CanonicalDigest::of_bytes(raw.as_bytes()).to_string()
    })
}
