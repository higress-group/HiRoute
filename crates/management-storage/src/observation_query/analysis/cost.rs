//! PostgreSQL supplies typed pinned inputs; Observation owns every ranking,
//! coverage, source-price comparison and paired-savings calculation.
use super::{numeric::AnalysisNumericRow, scope::Scope};
use hiroute_domain::*;
use hiroute_observation::query_v2::{
    ApiComparisonAccumulator, ApiComparisonInputV1, ProjectedAnalysisCostReport,
    ProjectedAnalysisCostSelection, ProjectedRecordedCostRow, evaluate_projected_analysis_costs,
};

fn name(value: &impl serde::Serialize) -> Result<String, ObservationQueryError> {
    serde_json::to_value(value)
        .map_err(|_| ObservationQueryError::Corrupt)?
        .as_str()
        .map(str::to_owned)
        .ok_or(ObservationQueryError::Corrupt)
}
pub(super) fn evaluate(
    s: &Scope,
    q: &ObservationAnalysisQueryV1,
    prices: Option<&AnalysisPricesV1>,
    rows: Vec<AnalysisNumericRow>,
    reader: &ObservationReaderContext,
    now: i64,
) -> Result<ProjectedAnalysisCostReport, ObservationQueryError> {
    let selection = ProjectedAnalysisCostSelection {
        basis: s.basis,
        currency: s.currency.clone(),
        valuation_kind: s.valuation_kind,
        reference: s.reference.clone(),
        range: s.range.clone(),
    };
    if s.basis.unwrap_or_default() == AnalysisCostBasisV1::Recorded {
        let mut recorded = Vec::new();
        for (index, r) in rows.into_iter().enumerate() {
            if index.is_multiple_of(512) {
                reader.check(now, false, false)?;
            }
            let attempts = r.attempts.len() as u64;
            let amounts = r
                .recorded
                .into_iter()
                .filter(|a| {
                    s.currency.as_ref().is_none_or(|c| c == &a.currency)
                        && s.valuation_kind.is_none_or(|k| k == a.valuation_kind)
                })
                .collect::<Vec<_>>();
            if amounts.is_empty() {
                recorded.push(ProjectedRecordedCostRow {
                    id: r.request_id,
                    anchor: r.anchor_id,
                    terminal: r.terminal,
                    partial: r.partial,
                    pending: r.pending,
                    traffic: r.traffic,
                    currency: None,
                    kind: None,
                    amount: None,
                    coverage: None,
                    attempts,
                });
            } else {
                for amount in amounts {
                    recorded.push(ProjectedRecordedCostRow {
                        id: r.request_id.clone(),
                        anchor: r.anchor_id.clone(),
                        terminal: r.terminal,
                        partial: r.partial,
                        pending: r.pending,
                        traffic: r.traffic.clone(),
                        currency: Some(amount.currency),
                        kind: Some(name(&amount.valuation_kind)?),
                        amount: amount.known_sum_micros,
                        coverage: Some(name(&amount.coverage)?),
                        attempts,
                    });
                }
            }
        }
        return evaluate_projected_analysis_costs(&selection, q, prices, Some(recorded), |_, _| {
            Err(ObservationQueryError::Corrupt)
        });
    }
    evaluate_projected_analysis_costs(&selection, q, prices, None, |currency, reference| {
        let prices = prices.ok_or(ObservationQueryError::Unavailable)?;
        let mut compare = ApiComparisonAccumulator::new(&prices.prices, reference, currency);
        for (index, r) in rows.into_iter().enumerate() {
            if index.is_multiple_of(512) {
                reader.check(now, false, false)?;
            }
            if r.attempts.is_empty() {
                compare.add(ApiComparisonInputV1 {
                    request_id: r.request_id,
                    anchor_id: r.anchor_id,
                    terminal: r.terminal,
                    partial: r.partial,
                    accepted_ordinal: r.accepted_ordinal,
                    traffic: r.traffic,
                    ordinal: None,
                    pricing: None,
                    usage: Default::default(),
                })?;
            } else {
                for a in r.attempts {
                    compare.add(ApiComparisonInputV1 {
                        request_id: r.request_id.clone(),
                        anchor_id: r.anchor_id.clone(),
                        terminal: r.terminal,
                        partial: r.partial,
                        accepted_ordinal: r.accepted_ordinal,
                        traffic: r.traffic.clone(),
                        ordinal: Some(a.ordinal),
                        pricing: a.pricing,
                        usage: a.usage,
                    })?;
                }
            }
        }
        Ok(compare.into_data())
    })
}
