//! PostgreSQL and other committed-fact stores hydrate the same pure timeline
//! reducer. This module has no SQLite, body file or query-result cache.
use super::*;

pub struct ProjectedTimelineRequest {
    pub summary: ObservedRequestSummary,
    pub finished_at_ms: Option<i64>,
    pub usage: crate::valuation::ReportedAttemptUsage,
    pub attempts: Vec<crate::valuation::AttemptValuationV2>,
    pub unknown_attempts: u64,
    pub facts: Vec<ExecutionFactEnvelopeV1>,
    pub evidence_partial: bool,
}
pub fn project_committed_timeline(
    session: &str,
    rows: Vec<ProjectedTimelineRequest>,
    include_presentation: bool,
    include_decision_failure: bool,
) -> Result<Vec<RoutingTimelineTurnV1>, ObservationQueryError> {
    let mut requests = BTreeMap::new();
    let mut facts = Vec::new();
    let mut position = 0i64;
    for row in rows {
        let summary = row.summary;
        let mut costs = Vec::new();
        for attempt in row.attempts {
            costs.push(RoutingTimelineCostV1 {
                model_configuration_id: Some(match &attempt.quote.exact_target.model_identity {
                    PriceModelIdentityV1::CatalogModel(id)
                    | PriceModelIdentityV1::LocalModel(id) => id.clone(),
                }),
                currency: Some(attempt.currency),
                valuation_kind: Some(
                    serde_json::to_value(attempt.valuation_kind)
                        .map_err(|_| ObservationQueryError::Corrupt)?
                        .as_str()
                        .ok_or(ObservationQueryError::Corrupt)?
                        .into(),
                ),
                known_micros: attempt.known_sum_micros,
                unknown_contributions: u64::from(
                    attempt.coverage != crate::valuation::MetricCoverage::Complete,
                ),
            });
        }
        if costs.is_empty() || row.unknown_attempts > 0 || row.evidence_partial {
            costs.push(RoutingTimelineCostV1 {
                model_configuration_id: None,
                currency: None,
                valuation_kind: None,
                known_micros: None,
                unknown_contributions: row.unknown_attempts.max(1),
            });
        }
        let id = summary.request_id.clone();
        let mut request = Request {
            view: RoutingTimelineRequestV1 {
                request_id: id.clone(),
                decision_failure: None,
                started_at_ms: summary.started_at_ms,
                duration_ms: row
                    .finished_at_ms
                    .and_then(|at| u64::try_from(at - summary.started_at_ms).ok()),
                native_model: None,
                input_tokens: row.usage.input,
                output_tokens: row.usage.output,
                cache_read_tokens: row.usage.cache_read,
                cache_read_share: row.usage.input.zip(row.usage.cache_read).and_then(
                    |(input, read)| {
                        (input > 0 && read <= input).then_some(read as f64 / input as f64)
                    },
                ),
                costs,
                outcome: summary.outcome,
            },
            position: Position::default(),
            first_fact: i64::MAX,
            native_turn: summary.native_turn_id,
            run_id: summary.run_id,
            decision: None,
            candidate: None,
            accepted_candidate: None,
            identities: Default::default(),
            identity_gap: false,
            request_finished: false,
            stage_finished: false,
            models: BTreeMap::new(),
            credentials: BTreeMap::new(),
            partial: row.evidence_partial || summary.relation_conflicted,
            body_bytes: 0,
            request_bytes: 0,
            fact_count: 0,
            usage_count: 0,
        };
        for fact in row.facts {
            position += 1;
            request.position.facts = position;
            request.first_fact = request.first_fact.min(position);
            request.fact_count += 1;
            facts.push(Fact {
                position,
                event_id: fact.event_id.to_string(),
                producer_epoch: fact.producer.stream.producer_epoch.to_string(),
                request_id: id.clone(),
                value: fact.fact,
            });
        }
        requests.insert(id, request);
    }
    projection::hydrate(&mut requests, &facts, include_decision_failure);
    projection::project(
        session,
        &requests,
        &facts,
        Position::default(),
        &mut BTreeMap::new(),
        &[],
        include_presentation,
    )
    .map(|turns| turns.into_iter().map(|turn| turn.view.clone()).collect())
    .map_err(ObservationV2Error::into_domain)
}
