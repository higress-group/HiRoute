//! Seeded checkpoint/current inputs. Numeric versions are built by ordinary maintenance.
use super::{SESSION, common::Fixture, value_rows};
use hiroute_domain::*;
use hiroute_management_storage::{PgPool, tier1::BilledAttempt};
use hiroute_observation::valuation::ReportedAttemptUsage;
use serde_json::json;
pub(super) use value_rows::literal;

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

pub(super) fn prices(workspace: &WorkspaceId, now: i64) -> AnalysisPricesV1 {
    let mut values = Vec::new();
    for (binding, model) in [
        ("analysis-binding-a", "model-a"),
        ("analysis-binding-b", "model-b"),
        ("analysis-reference", "reference-model"),
    ] {
        let mut q = quote(
            workspace,
            model,
            1_000_000,
            PriceValuationKindV1::ApiEquivalent,
        );
        if binding == "analysis-reference" {
            q.rates = TokenRatesV1 {
                input_uncached: TokenRateV1::known(2_000_000),
                output: TokenRateV1::known(2_000_000),
                cache_read: TokenRateV1::known(2_000_000),
                cache_write: TokenRateV1::known(2_000_000),
            };
            q.quote_digest = q.computed_digest().unwrap();
        }
        values.push(ApiEquivalentPriceV1 {
            binding_id: binding.into(),
            execution_model_configuration_id: None,
            quote: q,
        });
    }
    AnalysisPricesV1 {
        generation_ref: "seeded-analysis-current-prices".into(),
        evaluated_at_ms: now,
        prices: values,
        reference_binding_id: Some("analysis-reference".into()),
    }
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
    value_rows::request(
        f,
        w,
        e,
        id,
        SESSION,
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
    f.operator_sql(&format!("INSERT INTO hiroute.observation_query_legacy_session(workspace,control_epoch,session_id,agent_id,correlation,started_at_ms,updated_at_ms,facts_completeness,content_completeness) VALUES({},{},{},'analysis-agent','agent_supplied',{at},{at},'complete','unknown') ON CONFLICT DO NOTHING; UPDATE hiroute.observation_query_request SET turn_id={},native_model={},agent_id='analysis-agent',accepted_ordinal=0,finished_at_ms={},outcome='success',billing={} WHERE workspace={} AND control_epoch={} AND request_id={}; INSERT INTO hiroute.observation_query_turn_member(workspace,control_epoch,request_id,state) VALUES({},{},{},{});",literal(w.as_str()),literal(e),literal(SESSION),literal(&turn),literal(model),at+10,literal(&serde_json::to_string(&billed).unwrap()),literal(w.as_str()),literal(e),literal(id),literal(w.as_str()),literal(e),literal(id),literal(&state.to_string())));
}

pub(super) fn activate(f: &Fixture, w: &WorkspaceId, old: &str, current: &str) {
    let w = literal(w.as_str());
    let old = literal(old);
    let current = literal(current);
    f.operator_sql(&format!("INSERT INTO hiroute.gateway_control_epochs(workspace_id,control_epoch,previous_control_epoch,recovery_id,recovery_ready) VALUES({w},{current},{old},'analysis-read-recovery',true); UPDATE hiroute.gateway_sync_workspaces SET control_epoch={current} WHERE workspace_id={w}; UPDATE hiroute.gateway_control_epochs SET recovery_ready=false WHERE workspace_id={w} AND control_epoch={old}; CREATE TABLE IF NOT EXISTS hiroute.observation_recovery_lineage(workspace text NOT NULL,control_epoch text NOT NULL,recovery_id text NOT NULL,checkpoint_control_epoch text NOT NULL,checkpoint_inventory_sha256 text NOT NULL,read_epochs text[] NOT NULL,PRIMARY KEY(workspace,control_epoch)); REVOKE ALL ON hiroute.observation_recovery_lineage FROM PUBLIC,hiroute_runtime; GRANT SELECT ON hiroute.observation_recovery_lineage TO hiroute_runtime; INSERT INTO hiroute.observation_recovery_lineage VALUES({w},{current},'analysis-read-recovery',{old},repeat('b',64),ARRAY[{old},{current}]); INSERT INTO hiroute.observation_query_meta(workspace,control_epoch) VALUES({w},{current});"));
}

pub(super) fn fingerprint(f: &Fixture, w: &WorkspaceId, e: &str) -> String {
    f.runtime().block_on(async{
        let pool=PgPool::open(f.config("runtime")).await.unwrap();let db=pool.get().await.unwrap();
        let mut values=Vec::new();
        for table in ["observation_query_request","observation_query_numeric_version","observation_query_meta","observation_query_content","observation_query_content_chunk"]{
            let raw:String=db.query_one(&format!("SELECT COALESCE(jsonb_agg(body ORDER BY body::text),'[]'::jsonb)::text FROM(SELECT to_jsonb(t) AS body FROM {table} t WHERE workspace=$1 AND control_epoch=$2) selected"),&[&w.as_str(),&e]).await.unwrap().get(0);values.push(raw);
        }
        CanonicalDigest::of(&values).unwrap().to_string()
    })
}

pub(super) fn advance_usage(f: &Fixture, w: &WorkspaceId, current: &str) {
    f.operator_sql(&format!("UPDATE hiroute.observation_query_request SET valuation=jsonb_set(jsonb_set(jsonb_set(valuation::jsonb,'{{input_revision}}','2'::jsonb),'{{settled_revision}}','2'::jsonb),'{{amounts,0,known_sum_micros}}','900'::jsonb)::text,billing=jsonb_set(jsonb_set(billing::jsonb,'{{0,usage,input}}','898'::jsonb),'{{0,usage,cache_read}}','0'::jsonb)::text WHERE workspace={} AND control_epoch={} AND request_id='current-a'",literal(w.as_str()),literal(current)));
}

pub(super) fn reason(f: &Fixture, w: &WorkspaceId, epoch: &str) {
    let detail = DecisionFallbackEvidenceV1 {
        service: Some(DecisionServiceRevisionV1 {
            id: "seeded-decision".into(),
            revision: 1,
        }),
        failure: DecisionFailureV1 {
            kind: DecisionFailureKindV1::AuthenticationRejected,
            http_status: Some(401),
        },
        source: ComplexityDecisionSourceV1::BuiltinRules,
    };
    let body = serde_json::to_string(&detail).unwrap();
    f.operator_sql(&format!("INSERT INTO hiroute.observation_analysis_reason_decision(workspace,control_epoch,request_id,event_key,session_id,digest,carrier_bytes,detail) VALUES({},{},'old-b','seeded-old-carrier',{},{},{},{})",literal(w.as_str()),literal(epoch),literal(SESSION),literal(CanonicalDigest::of_bytes(body.as_bytes()).as_str()),body.len(),literal(&body)));
}

pub(super) fn collision(f: &Fixture, w: &WorkspaceId, current: &str, old: &str) {
    request(
        f,
        w,
        current,
        "anchor-collision",
        3500,
        7,
        5,
        0,
        "model-a",
        3,
    );
    let identity = format!(
        "analysis-epoch-{}",
        CanonicalDigest::of(&("pg-analysis-epoch-group/v1", w.as_str(), old, SESSION))
            .unwrap()
            .as_str()
            .trim_start_matches("sha256:")
    );
    assert!(SessionId::parse(&identity).is_ok());
    f.operator_sql(&format!("INSERT INTO hiroute.observation_query_legacy_session(workspace,control_epoch,session_id,agent_id,correlation,started_at_ms,updated_at_ms,facts_completeness,content_completeness) SELECT workspace,control_epoch,{},agent_id,correlation,started_at_ms,updated_at_ms,facts_completeness,content_completeness FROM hiroute.observation_query_legacy_session WHERE workspace={} AND control_epoch={} AND session_id={}; UPDATE hiroute.observation_query_request SET session_id={} WHERE workspace={} AND control_epoch={} AND request_id='anchor-collision'",literal(&identity),literal(w.as_str()),literal(current),literal(SESSION),literal(&identity),literal(w.as_str()),literal(current)));
}

pub(super) fn remove_projection(f: &Fixture, w: &WorkspaceId, current: &str, id: &str) {
    f.operator_sql(&format!("DELETE FROM hiroute.observation_query_turn_member WHERE workspace={} AND control_epoch={} AND request_id={}",literal(w.as_str()),literal(current),literal(id)));
    value_rows::remove_duplicate(f, w, current, id);
}
