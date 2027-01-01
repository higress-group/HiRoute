//! Single-epoch inputs for content visibility and retained analysis regressions.
use super::common::Fixture;
use hiroute_domain::*;
use hiroute_management_storage::tier1::BilledAttempt;
use hiroute_observation::valuation::ReportedAttemptUsage;
use serde_json::json;

pub(super) fn literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}
fn quote(
    workspace: &WorkspaceId,
    model: &str,
    cache_rate: u64,
    kind: PriceValuationKindV1,
) -> FrozenPriceQuoteV1 {
    let mut value = FrozenPriceQuoteV1 {
        generation_ref: None,
        exact_target: PriceTargetV1 {
            workspace_id: workspace.clone(),
            source_id: "analysis-source".into(),
            source_identity_digest: CanonicalDigest::of_bytes(b"analysis-source"),
            model_identity: PriceModelIdentityV1::CatalogModel(model.into()),
            currency: "USD".into(),
            valuation_kind: kind,
        },
        actual_source_ref: "analysis-source".into(),
        actual_offer_ref: None,
        reference_model_offer_ref: None,
        valuation_kind: kind,
        currency: "USD".into(),
        unit: PriceUnitV1::MicrosPerMillionTokens,
        rates: TokenRatesV1 {
            input_uncached: TokenRateV1::known(1_000_000),
            output: TokenRateV1::known(1_000_000),
            cache_read: TokenRateV1::known(cache_rate),
            cache_write: TokenRateV1::known(1_000_000),
        },
        origin: PriceOriginV1::Manual,
        applied_override_refs: vec![],
        selected_rule_refs: vec![],
        attempt_execution_at: 1,
        applied_schedule: None,
        billing_context: PriceBillingContextV1::StandardTokens,
        unknown_reasons: vec![],
        quote_digest: CanonicalDigest::of_bytes(b"placeholder"),
    };
    value.quote_digest = value.computed_digest().unwrap();
    value
}

#[allow(clippy::too_many_arguments)]
fn seed_value(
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

#[allow(clippy::too_many_arguments)]
pub(super) fn request(
    f: &Fixture,
    w: &WorkspaceId,
    e: &str,
    id: &str,
    at: i64,
    amount: u64,
    input: u64,
    read: u64,
    model: &str,
    ordinal: u64,
) {
    seed_value(
        f,
        w,
        e,
        id,
        "seed-session",
        at,
        amount,
        input,
        read,
        "analysis-run",
    );
    let mut q = quote(
        w,
        model,
        if id == "old-a" {
            6_000_000
        } else if id == "current-a" {
            1_100_000
        } else {
            1_000_000
        },
        PriceValuationKindV1::UsageEstimate,
    );
    q.attempt_execution_at = at / 1000;
    q.quote_digest = q.computed_digest().unwrap();
    let pricing = ExecutionPricingEvidenceV1 {
        schema_version: EXECUTION_PRICING_SCHEMA_V1.into(),
        request_generation: None,
        captured_at_ms: at,
        attempt_execution_at_ms: at,
        quote: Some(q),
        reference_quote: None,
        unknown_reason: None,
        usage_semantics: UsageSemanticsV1 {
            frame_kind: UsageFrameKindV1::Cumulative,
            input: InputUsageMeaningV1::IncludesExclusiveCache,
            output: OutputUsageMeaningV1::IncludesReasoning,
            cache_buckets_exclusive: true,
        },
    };
    pricing.validate().unwrap();
    let billed = vec![BilledAttempt {
        attempt_id: format!("attempt-{id}"),
        model: model.into(),
        ordinal: 0,
        bundle_revision: 1,
        publication_revision: "seeded-pinned-v1".into(),
        usage: ReportedAttemptUsage {
            input: Some(input),
            output: Some(2),
            cache_read: Some(read),
            cache_write: Some(0),
            reasoning: Some(0),
        },
        valuation: None,
        pricing: Some(pricing),
    }];
    let turn = format!("turn-{id}");
    let state = json!({"agent_turn_id":turn,"ordinal":ordinal,"producer_epoch":format!("producer-{e}"),"partial":false,"membership_conflict":false,"branch_id":"economy","segment_id":null,"first_request_id":id,"last_request_id":id,"membership_revision":1,"admission_digest":CanonicalDigest::of_bytes(id.as_bytes()).to_string()});
    f.operator_sql(&format!("INSERT INTO hiroute.observation_query_legacy_session(workspace,control_epoch,session_id,agent_id,correlation,started_at_ms,updated_at_ms,facts_completeness,content_completeness) VALUES({},{},{},'analysis-agent','agent_supplied',{at},{at},'complete','unknown') ON CONFLICT DO NOTHING; UPDATE hiroute.observation_query_request SET turn_id={},native_model={},agent_id='analysis-agent',accepted_ordinal=0,finished_at_ms={},outcome='success',billing={} WHERE workspace={} AND control_epoch={} AND request_id={}; INSERT INTO hiroute.observation_query_turn_member(workspace,control_epoch,request_id,state) VALUES({},{},{},{});",literal(w.as_str()),literal(e),literal("seed-session"),literal(&turn),literal(model),at+10,literal(&serde_json::to_string(&billed).unwrap()),literal(w.as_str()),literal(e),literal(id),literal(w.as_str()),literal(e),literal(id),literal(&state.to_string())));
}
