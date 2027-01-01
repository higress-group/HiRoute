//! Monetary checks use the public port and a late usage fact on the selected
//! scenario's shorter producer stream.
use super::{
    Trace,
    fixture::{Backend, Fixture},
};
use hiroute_control_protocol::v1::{ReportUsageBatchRequest, UsageRecord};
use hiroute_domain::*;
use hiroute_integrations::gateway::project_execution_payload;
use hiroute_observation::writer::{IngestOutcome, ObservationCommitPort};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

struct Saved {
    query: ObservationAnalysisQueryV1,
    page: ObservationAnalysisPageV1,
}

fn capture_prices(f: &Fixture) -> AnalysisPricesV1 {
    let mut prices = BTreeMap::new();
    for record in &f.records {
        let fact = project_execution_payload(&record.envelope).unwrap();
        if let ExecutionFactV1::AttemptStarted {
            stable_binding_id, ..
        } = &fact.fact
            && let Some(mut quote) = fact.pricing.as_ref().and_then(|p| p.quote.clone())
        {
            quote.valuation_kind = PriceValuationKindV1::ApiEquivalent;
            quote.exact_target.valuation_kind = PriceValuationKindV1::ApiEquivalent;
            quote.rates = uniform_rates(1_000_000);
            quote.quote_digest = quote.computed_digest().unwrap();
            // The capture rotates source identity under binding-primary. A
            // current quote must retain each exact source/model identity.
            let identity = CanonicalDigest::of(&quote.exact_target).unwrap();
            let binding_id = format!("{stable_binding_id}/{identity}");
            prices
                .entry(binding_id.clone())
                .or_insert(ApiEquivalentPriceV1 {
                    binding_id,
                    execution_model_configuration_id: None,
                    quote,
                });
        }
    }
    assert!(
        !prices.is_empty(),
        "retained Gateway input must contain actual pricing"
    );
    let mut reference = prices.first_key_value().unwrap().1.clone();
    reference.binding_id = "t95-oracle-reference".into();
    reference.quote.exact_target.model_identity =
        PriceModelIdentityV1::CatalogModel("t95-oracle-reference-model".into());
    reference.quote.rates = uniform_rates(4_000_000);
    reference.quote.quote_digest = reference.quote.computed_digest().unwrap();
    let reference_binding_id = Some(reference.binding_id.clone());
    prices.insert(reference.binding_id.clone(), reference);
    AnalysisPricesV1 {
        generation_ref: "t95-oracle-current-prices-a".into(),
        evaluated_at_ms: f.now,
        prices: prices.into_values().collect(),
        reference_binding_id,
    }
}

fn uniform_rates(rate: u64) -> TokenRatesV1 {
    TokenRatesV1 {
        input_uncached: TokenRateV1::known(rate),
        output: TokenRateV1::known(rate),
        cache_read: TokenRateV1::known(rate),
        cache_write: TokenRateV1::known(rate),
    }
}

fn read(
    f: &Fixture,
    q: &ObservationAnalysisQueryV1,
    prices: Option<&AnalysisPricesV1>,
) -> ObservationAnalysisPageV1 {
    let range = (q.analysis_scope.is_none() && q.cursor.is_none()).then_some(&f.range);
    let page = f
        .port()
        .observation_analysis(&f.reader, q, range, prices, f.now)
        .unwrap();
    assert!(
        matches!(
            page.status,
            AnalysisStatusV1::Ready | AnalysisStatusV1::Partial
        ),
        "monetary result requires reconciled data and resolved choices: {page:?}"
    );
    assert!(page.progress.is_none());
    assert!(page.choices.is_empty());
    assert!(page.numeric_watermark.is_some());
    assert!(page.analysis_scope.is_some());
    assert!(
        page.next_cursor.is_none(),
        "three request rows fit the requested page"
    );
    assert_eq!(page.costs.iter().map(|r| r.request_count).sum::<u64>(), 3);
    assert!(
        page.costs
            .iter()
            .any(|r| r.known_sum_micros.is_some_and(|n| n > 0)),
        "known nonzero money makes freeze and mutation assertions observable"
    );
    page
}

fn query(
    view: AnalysisViewV1,
    basis: AnalysisCostBasisV1,
    prices: &AnalysisPricesV1,
) -> ObservationAnalysisQueryV1 {
    let mut q = ObservationAnalysisQueryV1::new(view);
    q.limit = 200;
    q.group_by = Some(AnalysisCostGroupV1::Request);
    q.basis = Some(basis);
    q.currency = Some(prices.prices[0].quote.currency.clone());
    if basis == AnalysisCostBasisV1::Recorded {
        q.valuation_kind = Some(PriceValuationKindV1::UsageEstimate);
    } else {
        q.reference_binding_id = prices.reference_binding_id.clone();
    }
    q
}

fn save(
    f: &Fixture,
    q: ObservationAnalysisQueryV1,
    prices: Option<&AnalysisPricesV1>,
    label: &str,
    trace: &mut Trace,
) -> Saved {
    let page = read(f, &q, prices);
    if q.basis == Some(AnalysisCostBasisV1::ApiEquivalent) {
        assert!(page.price_capture_ref.is_some());
    } else {
        assert!(page.price_capture_ref.is_none());
    }
    if q.view == AnalysisViewV1::SavingsSummary {
        let s = page.savings.as_ref().unwrap();
        assert_eq!(s.request_count, 3);
        assert!(s.compared_request_count > 0);
        assert!(s.compared_routed_subtotal_micros.is_some_and(|n| n > 0));
        assert!(s.compared_reference_subtotal_micros.is_some_and(|n| n > 0));
        assert_eq!(
            s.estimated_savings_micros,
            s.compared_reference_subtotal_micros
                .zip(s.compared_routed_subtotal_micros)
                .map(|(reference, actual)| i64::try_from(
                    i128::from(reference) - i128::from(actual)
                )
                .unwrap())
        );
    }
    trace.page(label, &page);
    Saved { query: q, page }
}

fn repeat(f: &Fixture, saved: &Saved, changed: &AnalysisPricesV1, label: &str, trace: &mut Trace) {
    let mut q = saved.query.clone();
    q.analysis_scope = saved.page.analysis_scope.clone();
    let repeated = read(f, &q, Some(changed));
    assert_eq!(repeated.numeric_watermark, saved.page.numeric_watermark);
    assert_eq!(repeated.price_capture_ref, saved.page.price_capture_ref);
    assert_eq!(
        serde_json::to_value(&repeated).unwrap(),
        serde_json::to_value(&saved.page).unwrap(),
        "existing E/P scope must preserve the whole public monetary result"
    );
    trace.page(label, &repeated);
}

fn total(page: &ObservationAnalysisPageV1) -> u64 {
    page.costs.iter().filter_map(|r| r.known_sum_micros).sum()
}

fn changed_prices(prices: &AnalysisPricesV1) -> AnalysisPricesV1 {
    let mut changed = prices.clone();
    changed.generation_ref = "t95-oracle-current-prices-b".into();
    changed.evaluated_at_ms += 1;
    for price in &mut changed.prices {
        price.quote.rates = uniform_rates(
            if Some(&price.binding_id) == changed.reference_binding_id.as_ref() {
                9_000_000
            } else {
                3_000_000
            },
        );
        price.quote.quote_digest = price.quote.computed_digest().unwrap();
    }
    changed
}

/// Add a new usage fact to the selected scenario's shorter producer.
fn late_usage(f: &Fixture) -> (UsageRecord, ExecutionFactEnvelopeV1) {
    let mut maxima = BTreeMap::<&str, u64>::new();
    for record in &f.records {
        maxima
            .entry(&record.producer_epoch)
            .and_modify(|maximum| *maximum = (*maximum).max(record.sequence))
            .or_insert(record.sequence);
    }
    assert_eq!(
        maxima
            .values()
            .copied()
            .collect::<std::collections::BTreeSet<_>>(),
        std::collections::BTreeSet::from([16, 32])
    );
    let short = maxima
        .iter()
        .find(|(_, maximum)| **maximum == 16)
        .unwrap()
        .0;
    let (original, mut fact) = f
        .records
        .iter()
        .filter(|r| r.producer_epoch == *short)
        .filter_map(|r| {
            let fact = project_execution_payload(&r.envelope).unwrap();
            matches!(fact.fact, ExecutionFactV1::UsageAndCache { .. }).then_some((r, fact))
        })
        .max_by_key(|(r, _)| r.sequence)
        .expect("short retained stream has a real usage frame");
    let ExecutionFactV1::UsageAndCache {
        input_tokens,
        output_tokens,
        input_provenance,
        output_provenance,
        effective_cost_micros,
        ..
    } = &mut fact.fact
    else {
        unreachable!()
    };
    *input_tokens = Some(input_tokens.unwrap_or(0).checked_add(1_000_000).unwrap());
    *output_tokens = Some(output_tokens.unwrap_or(0).checked_add(1_000_000).unwrap());
    *input_provenance = UsageProvenanceV1::Reported;
    *output_provenance = UsageProvenanceV1::Reported;
    *effective_cost_micros = None;
    fact.sequence = 17;
    fact.event_id = EventId::parse("t95-oracle-late-usage-17").unwrap();
    fact.occurred_at_unix_nanos = u64::try_from(f.now)
        .unwrap()
        .checked_mul(1_000_000)
        .unwrap();
    let mut record = original.clone();
    record.sequence = fact.sequence;
    record.event_id = fact.event_id.to_string();
    // The retained Tier 1 bytes use Gateway's envelope. Preserve that public
    // wire shape and project it independently into Local's product envelope.
    let mut wire: serde_json::Value = serde_json::from_slice(&original.envelope).unwrap();
    wire["sequence"] = serde_json::json!(fact.sequence);
    wire["event_id"] = serde_json::json!(fact.event_id.as_str());
    wire["occurred_at_unix_nanos"] = serde_json::json!(fact.occurred_at_unix_nanos);
    wire["fact"] = serde_json::to_value(&fact.fact).unwrap();
    record.envelope = serde_json::to_vec(&wire).unwrap();
    record.envelope_sha256 = Sha256::digest(&record.envelope).to_vec();
    let fact = project_execution_payload(&record.envelope).unwrap();
    assert_eq!(record.request_id, fact.correlation.request_id.as_str());
    (record, fact)
}

pub(super) async fn run(f: &mut Fixture, trace: &mut Trace) {
    let prices = capture_prices(f);
    let changed = changed_prices(&prices);
    let mut needs_prices = query(
        AnalysisViewV1::CostRanking,
        AnalysisCostBasisV1::ApiEquivalent,
        &prices,
    );
    let choice = f
        .port()
        .observation_analysis(&f.reader, &needs_prices, Some(&f.range), None, f.now)
        .unwrap();
    assert_eq!(choice.status, AnalysisStatusV1::ChoicesRequired);
    assert!(choice.price_capture_request.is_some());
    assert!(choice.numeric_watermark.is_some());
    assert!(choice.price_capture_ref.is_none());
    assert!(choice.costs.is_empty());
    trace.page("money/api/needs-prices", &choice);
    needs_prices.analysis_scope = choice.analysis_scope.clone();
    let chosen = read(f, &needs_prices, Some(&prices));
    assert_eq!(chosen.numeric_watermark, choice.numeric_watermark);
    assert_eq!(chosen.analysis_scope, choice.analysis_scope);
    assert!(chosen.price_capture_ref.is_some());
    trace.page("money/api/prices-captured", &chosen);
    let recorded = save(
        f,
        query(
            AnalysisViewV1::CostRanking,
            AnalysisCostBasisV1::Recorded,
            &prices,
        ),
        None,
        "money/recorded/initial",
        trace,
    );
    let api = save(
        f,
        query(
            AnalysisViewV1::CostRanking,
            AnalysisCostBasisV1::ApiEquivalent,
            &prices,
        ),
        Some(&prices),
        "money/api/initial",
        trace,
    );
    let savings = save(
        f,
        query(
            AnalysisViewV1::SavingsSummary,
            AnalysisCostBasisV1::ApiEquivalent,
            &prices,
        ),
        Some(&prices),
        "money/savings/initial",
        trace,
    );
    let mut paged = api.query.clone();
    paged.analysis_scope = api.page.analysis_scope.clone();
    paged.limit = 1;
    let mut first = f
        .port()
        .observation_analysis(&f.reader, &paged, None, None, f.now)
        .unwrap();
    assert_eq!(
        serde_json::to_value(&first.costs).unwrap(),
        serde_json::to_value(&api.page.costs[..1]).unwrap()
    );
    assert_eq!(first.numeric_watermark, api.page.numeric_watermark);
    assert_eq!(first.price_capture_ref, api.page.price_capture_ref);
    paged.cursor = trace.paged("money/api/cursor[0]", &mut first);
    assert!(paged.cursor.is_some(), "three costs require continuation");
    let (record, fact) = late_usage(f);
    match &f.backend {
        Backend::Local(store) => assert!(matches!(
            store.ingest_fact(&fact, &[]).unwrap(),
            IngestOutcome::Ack(_)
        )),
        Backend::Pg { pool, epoch, .. } => {
            let committed = pool
                .commit_direct_tier1_batch(
                    WorkspaceId::DEFAULT,
                    epoch,
                    &ReportUsageBatchRequest {
                        instance: None,
                        control_epoch: epoch.clone(),
                        batch_id: hiroute_management_storage::tier1::content_addressed_batch_id(
                            WorkspaceId::DEFAULT,
                            epoch,
                            std::slice::from_ref(&record),
                        ),
                        records: vec![record.clone()],
                    },
                )
                .await
                .unwrap();
            assert!(
                committed
                    .committed
                    .iter()
                    .any(|w| w.producer_epoch == record.producer_epoch
                        && w.stream == record.stream
                        && w.through_sequence == 17)
            );
        }
        Backend::Closed => unreachable!("fixture is reopening"),
    }
    f.now += 1; // The replacement price vector was evaluated after the late frame.
    for (label, saved) in [
        ("money/recorded/dirty", &recorded),
        ("money/api/dirty", &api),
        ("money/savings/dirty", &savings),
    ] {
        repeat(f, saved, &changed, label, trace);
    }
    f.reconcile().await;
    let fresh_recorded = save(
        f,
        recorded.query.clone(),
        None,
        "money/recorded/new-e",
        trace,
    );
    let fresh_api = save(
        f,
        api.query.clone(),
        Some(&prices),
        "money/api/new-e",
        trace,
    );
    assert_ne!(
        fresh_recorded.page.numeric_watermark,
        recorded.page.numeric_watermark
    );
    assert_ne!(fresh_api.page.numeric_watermark, api.page.numeric_watermark);
    assert!(
        total(&fresh_recorded.page) > total(&recorded.page),
        "late usage changes recorded amount"
    );
    assert!(
        total(&fresh_api.page) > total(&api.page),
        "late usage changes API amount at the same prices"
    );
    let fresh_prices = save(
        f,
        api.query.clone(),
        Some(&changed),
        "money/api/new-p",
        trace,
    );
    assert_eq!(
        fresh_prices.page.numeric_watermark,
        fresh_api.page.numeric_watermark
    );
    assert_ne!(
        fresh_prices.page.price_capture_ref,
        fresh_api.page.price_capture_ref
    );
    assert!(
        total(&fresh_prices.page) > total(&fresh_api.page),
        "new captured rates affect a fresh scope"
    );
    f.reopen();
    for (label, saved) in [
        ("money/recorded/reopen", &recorded),
        ("money/api/reopen", &api),
        ("money/savings/reopen", &savings),
    ] {
        repeat(f, saved, &changed, label, trace);
    }
    for (index, expected) in api.page.costs.iter().enumerate().skip(1) {
        let mut page = f
            .port()
            .observation_analysis(&f.reader, &paged, None, Some(&changed), f.now)
            .unwrap();
        assert_eq!(
            serde_json::to_value(&page.costs).unwrap(),
            serde_json::to_value(std::slice::from_ref(expected)).unwrap()
        );
        assert_eq!(page.numeric_watermark, api.page.numeric_watermark);
        assert_eq!(page.price_capture_ref, api.page.price_capture_ref);
        assert_eq!(page.analysis_scope, api.page.analysis_scope);
        paged.cursor = trace.paged(
            &format!("money/api/cursor[{index}] after reopen"),
            &mut page,
        );
        assert_eq!(paged.cursor.is_some(), index + 1 < api.page.costs.len());
    }
}
