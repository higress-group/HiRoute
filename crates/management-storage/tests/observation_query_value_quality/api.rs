use super::*;

pub(super) fn api_prices(records: &[UsageRecord]) -> Vec<ApiEquivalentPriceV1> {
    let mut prices = std::collections::BTreeMap::new();
    for record in records {
        let envelope = project_execution_payload(&record.envelope).unwrap();
        let ExecutionFactV1::AttemptStarted {
            stable_binding_id, ..
        } = envelope.fact
        else {
            continue;
        };
        let Some(mut quote) = envelope.pricing.and_then(|p| p.quote) else {
            continue;
        };
        quote.valuation_kind = PriceValuationKindV1::ApiEquivalent;
        quote.exact_target.valuation_kind = PriceValuationKindV1::ApiEquivalent;
        quote.quote_digest = quote.computed_digest().unwrap();
        let key = (
            quote.exact_target.source_id.clone(),
            quote.exact_target.source_identity_digest.to_string(),
            serde_json::to_string(&quote.exact_target.model_identity).unwrap(),
        );
        prices.entry(key).or_insert(ApiEquivalentPriceV1 {
            binding_id: stable_binding_id,
            execution_model_configuration_id: None,
            quote,
        });
    }
    prices.into_values().collect()
}
pub(super) fn compare_reports(
    pg: &PgObservationStore,
    local: &LocalObservationStore,
    reader: &ObservationReaderContext,
    comparison_prices: &[ApiEquivalentPriceV1],
    comparison_from: i64,
    now: i64,
) {
    let reference = comparison_prices
        .first()
        .expect("captured execution quote")
        .clone();
    let comparison_query = ObservationValueQueryV2 {
        from_ms: comparison_from,
        to_ms: now,
        session_id: None,
        plan_id: None,
        currency: Some(reference.quote.currency.clone()),
    };
    let compared = pg
        .observed_api_equivalent_value(
            reader,
            &comparison_query,
            &reference,
            comparison_prices,
            now,
        )
        .unwrap();
    let expected_comparison = local
        .observed_api_equivalent_value(
            reader,
            &comparison_query,
            &reference,
            comparison_prices,
            now,
        )
        .unwrap();
    assert_eq!(
        serde_json::to_value(&compared).unwrap(),
        serde_json::to_value(expected_comparison).unwrap()
    );
    assert_eq!(compared.request_count, 3);
    assert_eq!(compared.compared_request_count, 3);
    assert!(compared.routed_estimate_micros.is_some());
    assert!(compared.actual_cash_micros.is_none());
    let missing = pg
        .observed_api_equivalent_value(reader, &comparison_query, &reference, &[], now)
        .unwrap();
    assert_eq!(
        serde_json::to_value(&missing).unwrap(),
        serde_json::to_value(
            local
                .observed_api_equivalent_value(reader, &comparison_query, &reference, &[], now)
                .unwrap()
        )
        .unwrap()
    );
    assert_eq!(missing.coverage, ObservationMetricCoverageV2::Unknown);
    assert!(missing.routed_estimate_micros.is_none());
    let cost_scope = TrustCostScopeV1 {
        plan_id: "legacy/enterprise-smoke".into(),
        revision: Some(1),
        branch_id: None,
        group: ExecutionGroupV1::Regular,
        from_ms: comparison_from,
        to_ms: now,
        currency: reference.quote.currency.clone(),
    };
    let idle_now = now + 5 * 60 * 1000 + 1;
    let idle_reader = local_reader(idle_now);
    let cost = pg
        .observed_trust_cost(
            &idle_reader,
            &cost_scope,
            &reference,
            comparison_prices,
            idle_now,
        )
        .unwrap();
    let expected_cost = local
        .observed_trust_cost(
            &idle_reader,
            &cost_scope,
            &reference,
            comparison_prices,
            idle_now,
        )
        .unwrap();
    assert_eq!(
        serde_json::to_value(&cost).unwrap(),
        serde_json::to_value(expected_cost).unwrap(),
        "ordinary raw requests without stage membership remain explicit trial evidence gaps"
    );
    assert_eq!(cost.request_count, 3);
    assert_eq!(cost.missing_request_count, 3);
    assert_eq!(cost.excluded_request_count, 3);
    assert!(cost.estimated_savings_micros.is_none());
}
