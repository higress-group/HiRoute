use super::common::Fixture;
use hiroute_control_protocol::billing::{
    AuthenticatedBillingEvent, BillingEvent, BillingKind, CallKind,
};
use hiroute_domain::KeySpendUsageV1;
use hiroute_management_storage::{PgPool, tier1::BillingShadowDisposition as D};

fn event(kind: BillingKind) -> AuthenticatedBillingEvent {
    let usage_complete = matches!(kind, BillingKind::Usage(_));
    AuthenticatedBillingEvent {
        version: 1,
        workspace_id: "shadow/test".into(),
        control_epoch: "epoch".into(),
        node_id: "a".repeat(64),
        process_epoch: "process".into(),
        node_generation: 1,
        bundle_revision: 1,
        event: BillingEvent {
            request_id: "shadow-request".into(),
            attempt_id: "shadow-attempt".into(),
            session_id: Some("shadow-session".into()),
            occurred_at_ms: 100,
            model: "test-model".into(),
            provider_id: "test-provider".into(),
            provider_request_id: None,
            usage_complete,
            key_id: None,
            reservation_id: None,
            pricing: None,
            call: CallKind::Model,
            kind,
        },
    }
}
fn encode(e: &AuthenticatedBillingEvent) -> Vec<u8> {
    serde_json::to_vec(e).unwrap()
}

#[tokio::test]
#[ignore = "requires an isolated, disposable PostgreSQL 16.16 fixture"]
async fn shadow_replay_pairing_scope_and_erasure() {
    let f = Fixture::load();
    let migration = PgPool::open(f.config("migrate")).await.unwrap();
    migration.bootstrap("hiroute_runtime").await.unwrap();
    migration.install_tier1_schema().await.unwrap();
    migration.install_tier1_schema().await.unwrap();
    migration.install_observation_query_schema().await.unwrap();
    let pool = PgPool::open(f.config("runtime")).await.unwrap();
    pool.get()
        .await
        .unwrap()
        .batch_execute(
            "DELETE FROM billing_shadow_receipt WHERE workspace='shadow/test';
         DELETE FROM billing_shadow_attempt WHERE workspace='shadow/test';
         DELETE FROM billing_shadow_quarantine WHERE workspace IN ('shadow/test','other/workspace');
         DELETE FROM observation_query_tombstone WHERE workspace='shadow/test';
         DELETE FROM observation_query_session_tombstone WHERE workspace='shadow/test';",
        )
        .await
        .unwrap();
    let usage = event(BillingKind::Usage(KeySpendUsageV1 {
        input_tokens: Some(10),
        output_tokens: Some(2),
        ..Default::default()
    }));
    let intent = event(BillingKind::Intent);
    assert_eq!(
        pool.commit_billing_shadow("shadow/test", "1-0", &encode(&usage))
            .await
            .unwrap(),
        D::Stored
    );
    let get = || pool.billing_shadow_attempts("shadow/test", "epoch", "shadow-request");
    assert_eq!(get().await.unwrap()[0].state, "awaiting_intent");
    assert_eq!(
        pool.commit_billing_shadow("shadow/test", "2-0", &encode(&intent))
            .await
            .unwrap(),
        D::Stored
    );
    assert_eq!(get().await.unwrap()[0].state, "usage_unvalued");
    assert!(get().await.unwrap()[0].valuation.is_none());
    for _ in 0..10 {
        assert_eq!(
            pool.commit_billing_shadow("shadow/test", "3-0", &encode(&usage))
                .await
                .unwrap(),
            D::Duplicate
        );
    }
    let mut conflict = usage.clone();
    conflict.event.model = "different-model".into();
    assert_eq!(
        pool.commit_billing_shadow("shadow/test", "4-0", &encode(&conflict))
            .await
            .unwrap(),
        D::Quarantined
    );
    assert_eq!(
        pool.commit_billing_shadow("other/workspace", "5-0", &encode(&usage))
            .await
            .unwrap(),
        D::Quarantined
    );
    assert_eq!(
        pool.commit_billing_shadow("shadow/test", "6-0", br#"{"secret":"never-persist-this"}"#)
            .await
            .unwrap(),
        D::Quarantined
    );
    let db = pool.get().await.unwrap();
    assert_eq!(
        db.query_one(
            "SELECT count(*) FROM billing_shadow_receipt WHERE workspace='shadow/test'",
            &[]
        )
        .await
        .unwrap()
        .get::<_, i64>(0),
        2
    );
    assert_eq!(
        db.query_one(
            "SELECT count(*) FROM tier1_event WHERE workspace='shadow/test'",
            &[]
        )
        .await
        .unwrap()
        .get::<_, i64>(0),
        0
    );
    // Content-only deletion leaves permitted content-free accounting evidence.
    db.execute("INSERT INTO observation_query_tombstone(workspace,control_epoch,request_id,session_id,content_only,delete_rollups,deleted_at_ms) VALUES('shadow/test','epoch','shadow-request','shadow-session',true,false,200)",&[]).await.unwrap();
    assert_eq!(
        pool.commit_billing_shadow("shadow/test", "7-0", &encode(&usage))
            .await
            .unwrap(),
        D::Duplicate
    );
    db.execute(
        "UPDATE observation_query_tombstone SET content_only=false WHERE workspace='shadow/test'",
        &[],
    )
    .await
    .unwrap();
    assert_eq!(
        pool.commit_billing_shadow("shadow/test", "8-0", &encode(&usage))
            .await
            .unwrap(),
        D::Erased
    );
    assert!(get().await.unwrap().is_empty());
    let mut retired_replay = intent.clone();
    retired_replay.event.request_id = "forged-new-request".into();
    retired_replay.event.kind = BillingKind::Unknown;
    assert_eq!(
        pool.commit_billing_shadow("shadow/test", "8-1", &encode(&retired_replay))
            .await
            .unwrap(),
        D::Erased
    );
    assert_eq!(db.query_one("SELECT count(*) FROM billing_shadow_receipt WHERE workspace='shadow/test' AND octet_length(payload)>0",&[]).await.unwrap().get::<_,i64>(0),0);
    // Even an unseen request in a previously erased session is rejected.
    db.execute("INSERT INTO observation_query_session_tombstone(workspace,control_epoch,session_id,through_ms,content_only,delete_rollups,deleted_at_ms) VALUES('shadow/test','epoch','erased-session',500,false,false,500)",&[]).await.unwrap();
    let mut late = intent.clone();
    late.event.request_id = "late".into();
    late.event.attempt_id = "late".into();
    late.event.session_id = Some("erased-session".into());
    assert_eq!(
        pool.commit_billing_shadow("shadow/test", "9-0", &encode(&late))
            .await
            .unwrap(),
        D::Erased
    );
    let mut unknown = intent.clone();
    unknown.event.request_id = "unknown-request".into();
    unknown.event.attempt_id = "unknown-attempt".into();
    unknown.event.session_id = None;
    assert_eq!(
        pool.commit_billing_shadow("shadow/test", "10-0", &encode(&unknown))
            .await
            .unwrap(),
        D::Stored
    );
    assert_eq!(
        pool.billing_shadow_attempts("shadow/test", "epoch", "unknown-request")
            .await
            .unwrap()[0]
            .state,
        "awaiting_result"
    );
    unknown.event.kind = BillingKind::Unknown;
    assert_eq!(
        pool.commit_billing_shadow("shadow/test", "11-0", &encode(&unknown))
            .await
            .unwrap(),
        D::Stored
    );
    assert_eq!(
        pool.billing_shadow_attempts("shadow/test", "epoch", "unknown-request")
            .await
            .unwrap()[0]
            .state,
        "unknown"
    );
    unknown.event.kind = BillingKind::Usage(KeySpendUsageV1 {
        input_tokens: Some(1),
        output_tokens: None,
        ..Default::default()
    });
    unknown.event.usage_complete = false;
    assert_eq!(
        pool.commit_billing_shadow("shadow/test", "12-0", &encode(&unknown))
            .await
            .unwrap(),
        D::Stored
    );
    assert_eq!(
        pool.billing_shadow_attempts("shadow/test", "epoch", "unknown-request")
            .await
            .unwrap()[0]
            .state,
        "incomplete_usage"
    );
    assert_eq!(
        pool.billing_shadow_pending("shadow/test", 4_102_444_800_000, 1)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        pool.billing_shadow_pending("shadow/test", 4_102_444_800_000, 1001)
            .await
            .is_err()
    );
    let mut concurrent = intent.clone();
    concurrent.event.request_id = "concurrent-request".into();
    concurrent.event.attempt_id = "concurrent-attempt".into();
    let bytes = encode(&concurrent);
    let (a, b) = tokio::join!(
        pool.commit_billing_shadow("shadow/test", "13-0", &bytes),
        pool.commit_billing_shadow("shadow/test", "14-0", &bytes)
    );
    let results = [a.unwrap(), b.unwrap()];
    assert!(results.contains(&D::Stored));
    assert!(results.contains(&D::Duplicate));
    let mut priced = intent.clone();
    priced.event.request_id = "priced-request".into();
    priced.event.attempt_id = "priced-attempt".into();
    priced.event.pricing = Some(pricing());
    assert_eq!(
        pool.commit_billing_shadow("shadow/test", "15-0", &encode(&priced))
            .await
            .unwrap(),
        D::Stored
    );
    priced.event.kind = BillingKind::Usage(KeySpendUsageV1 {
        input_tokens: Some(1000),
        output_tokens: Some(200),
        cache_read_tokens: Some(0),
        cache_write_tokens: Some(0),
        reasoning_tokens: None,
    });
    priced.event.usage_complete = true;
    assert_eq!(
        pool.commit_billing_shadow("shadow/test", "16-0", &encode(&priced))
            .await
            .unwrap(),
        D::Stored
    );
    let billed = pool
        .billing_shadow_attempts("shadow/test", "epoch", "priced-request")
        .await
        .unwrap();
    assert_eq!(billed[0].state, "valued");
    assert_eq!(
        billed[0].valuation.as_ref().unwrap().known_sum_micros,
        Some(3600)
    );
}

fn pricing() -> hiroute_domain::ExecutionPricingEvidenceV1 {
    use hiroute_domain::*;
    let target = PriceTargetV1 {
        workspace_id: WorkspaceId::parse("shadow/test").unwrap(),
        source_id: "test-provider".into(),
        source_identity_digest: CanonicalDigest::of_bytes(b"test-provider"),
        model_identity: PriceModelIdentityV1::CatalogModel("test-model".into()),
        currency: "USD".into(),
        valuation_kind: PriceValuationKindV1::UsageEstimate,
    };
    let mut quote = FrozenPriceQuoteV1 {
        generation_ref: None,
        actual_source_ref: target.source_id.clone(),
        exact_target: target,
        actual_offer_ref: None,
        reference_model_offer_ref: None,
        valuation_kind: PriceValuationKindV1::UsageEstimate,
        currency: "USD".into(),
        unit: PriceUnitV1::MicrosPerMillionTokens,
        rates: TokenRatesV1 {
            input_uncached: TokenRateV1::known(2_000_000),
            output: TokenRateV1::known(8_000_000),
            cache_read: TokenRateV1::known(0),
            cache_write: TokenRateV1::known(0),
        },
        origin: PriceOriginV1::Manual,
        applied_override_refs: vec![],
        selected_rule_refs: vec![],
        attempt_execution_at: 0,
        applied_schedule: None,
        billing_context: PriceBillingContextV1::StandardTokens,
        unknown_reasons: vec![],
        quote_digest: CanonicalDigest::of_bytes(b"pending"),
    };
    quote.quote_digest = quote.computed_digest().unwrap();
    ExecutionPricingEvidenceV1 {
        schema_version: EXECUTION_PRICING_SCHEMA_V1.into(),
        request_generation: None,
        captured_at_ms: 100,
        attempt_execution_at_ms: 100,
        quote: Some(quote),
        reference_quote: None,
        unknown_reason: None,
        usage_semantics: UsageSemanticsV1 {
            frame_kind: UsageFrameKindV1::Cumulative,
            input: InputUsageMeaningV1::IncludesExclusiveCache,
            output: OutputUsageMeaningV1::IncludesReasoning,
            cache_buckets_exclusive: true,
        },
    }
}
