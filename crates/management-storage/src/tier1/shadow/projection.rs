use super::*;
use hiroute_domain::{CacheStatusV1, ExecutionFactV1, UsageProvenanceV1, UsageSourceV1};
use hiroute_observation::valuation::value_projected_attempt;

pub(super) fn same_attempt(a: &AuthenticatedBillingEvent, b: &AuthenticatedBillingEvent) -> bool {
    a.workspace_id == b.workspace_id
        && a.control_epoch == b.control_epoch
        && a.node_id == b.node_id
        && a.process_epoch == b.process_epoch
        && a.node_generation == b.node_generation
        && a.bundle_revision == b.bundle_revision
        && a.event.request_id == b.event.request_id
        && a.event.attempt_id == b.event.attempt_id
        && a.event.session_id == b.event.session_id
        && a.event.model == b.event.model
        && a.event.provider_id == b.event.provider_id
        && a.event.key_id == b.event.key_id
        && a.event.reservation_id == b.event.reservation_id
        && a.event.call == b.event.call
        && a.event.pricing == b.event.pricing
}

pub(super) async fn refresh(
    tx: &Transaction<'_>,
    events: &[AuthenticatedBillingEvent],
) -> Result<(), ReportError> {
    let s = &events[0];
    let intent = events
        .iter()
        .any(|e| matches!(e.event.kind, BillingKind::Intent));
    let usage_event = events
        .iter()
        .find(|e| matches!(e.event.kind, BillingKind::Usage(_)));
    let usage = events.iter().find_map(|e| {
        if let BillingKind::Usage(u) = &e.event.kind {
            Some(u)
        } else {
            None
        }
    });
    let unsent = events
        .iter()
        .any(|e| matches!(e.event.kind, BillingKind::Unsent));
    let unknown = events
        .iter()
        .any(|e| matches!(e.event.kind, BillingKind::Unknown));
    let mut valuation = None;
    let state = if !intent {
        "awaiting_intent"
    } else if let Some(u) = usage {
        let p = |v: Option<u64>| {
            if v.is_some() {
                UsageProvenanceV1::Reported
            } else {
                UsageProvenanceV1::Unknown
            }
        };
        let fact = ExecutionFactV1::UsageAndCache {
            ordinal: 1,
            source: UsageSourceV1::AcceptedCanonicalModelEvent,
            input_tokens: u.input_tokens,
            output_tokens: u.output_tokens,
            billable_tokens: None,
            cache_read_tokens: u.cache_read_tokens,
            cache_write_tokens: u.cache_write_tokens,
            reasoning_tokens: u.reasoning_tokens,
            input_provenance: p(u.input_tokens),
            output_provenance: p(u.output_tokens),
            billable_provenance: UsageProvenanceV1::Unknown,
            cache_read_provenance: p(u.cache_read_tokens),
            cache_write_provenance: p(u.cache_write_tokens),
            reasoning_provenance: p(u.reasoning_tokens),
            effective_cost_micros: None,
            cost_class: None,
            cache_status: CacheStatusV1::Unknown,
        };
        match value_projected_attempt(s.event.pricing.as_ref(), &[fact]) {
            Ok((_, v)) => {
                valuation = v;
                if usage_event.is_some_and(|e| !e.event.usage_complete) {
                    "incomplete_usage"
                } else if valuation.as_ref().is_some_and(|v| {
                    v.coverage == hiroute_observation::valuation::MetricCoverage::Complete
                }) {
                    "valued"
                } else if valuation.is_some() {
                    "valuation_partial"
                } else {
                    "usage_unvalued"
                }
            }
            Err(_) => "valuation_pending",
        }
    } else if unsent {
        "unsent"
    } else if unknown {
        "unknown"
    } else {
        "awaiting_result"
    };
    let valuation = valuation
        .map(|v| serde_json::to_string(&v))
        .transpose()
        .map_err(|_| ReportError::DataLoss)?;
    tx.execute(
        "INSERT INTO billing_shadow_attempt(workspace,control_epoch,attempt_id,request_id,state,valuation)
         VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT(workspace,control_epoch,attempt_id)
         DO UPDATE SET state=excluded.state,valuation=excluded.valuation,updated_at=clock_timestamp()",
        &[&s.workspace_id,&s.control_epoch,&s.event.attempt_id,&s.event.request_id,&state,&valuation],
    ).await?;
    Ok(())
}
