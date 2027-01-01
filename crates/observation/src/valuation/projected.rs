use super::{
    AttemptValuationV2, RawUsage, ValuationError,
    ingest::{accumulate_delta, raw_usage_from_fact},
    value_recorded_attempt,
};
use hiroute_domain::{ExecutionFactV1, ExecutionPricingEvidenceV1, UsageFrameKindV1};

#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ReportedAttemptUsage {
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cache_read: Option<u64>,
    pub cache_write: Option<u64>,
    pub reasoning: Option<u64>,
}

impl From<RawUsage> for ReportedAttemptUsage {
    fn from(value: RawUsage) -> Self {
        Self {
            input: value.input,
            output: value.output,
            cache_read: value.read,
            cache_write: value.write,
            reasoning: value.reasoning,
        }
    }
}

/// Convert one sequence-ordered attempt's persisted usage events using the same reported-only
/// and delta accumulation rules as SQLite ingestion, then reuse the production valuation path.
pub fn value_projected_attempt(
    pricing: Option<&ExecutionPricingEvidenceV1>,
    events: &[ExecutionFactV1],
) -> Result<(ReportedAttemptUsage, Option<AttemptValuationV2>), ValuationError> {
    let mut raw: Option<RawUsage> = None;
    let delta = pricing.is_some_and(|p| p.usage_semantics.frame_kind == UsageFrameKindV1::Delta);
    for event in events {
        let Some(mut next) = raw_usage_from_fact(event) else {
            continue;
        };
        if delta && let Some(old) = &raw {
            accumulate_delta(old, &mut next);
        }
        raw = Some(next);
    }
    let Some(raw) = raw else {
        return Ok((ReportedAttemptUsage::default(), None));
    };
    let valuation = pricing
        .filter(|p| p.quote.is_some())
        .map(|p| value_recorded_attempt(p, &raw))
        .transpose()?;
    Ok((raw.into(), valuation))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_quote_and_usage_remain_unvalued() {
        let (usage, value) = value_projected_attempt(None, &[]).unwrap();
        assert_eq!(usage, ReportedAttemptUsage::default());
        assert!(value.is_none());
    }

    #[test]
    fn reported_usage_without_quote_remains_unvalued() {
        let event = ExecutionFactV1::UsageAndCache {
            ordinal: 1,
            source: hiroute_domain::UsageSourceV1::AcceptedCanonicalModelEvent,
            input_tokens: Some(3),
            output_tokens: Some(2),
            billable_tokens: Some(5),
            cache_read_tokens: Some(0),
            cache_write_tokens: Some(0),
            reasoning_tokens: None,
            input_provenance: hiroute_domain::UsageProvenanceV1::Reported,
            output_provenance: hiroute_domain::UsageProvenanceV1::Reported,
            billable_provenance: hiroute_domain::UsageProvenanceV1::Reported,
            cache_read_provenance: hiroute_domain::UsageProvenanceV1::Reported,
            cache_write_provenance: hiroute_domain::UsageProvenanceV1::Reported,
            reasoning_provenance: hiroute_domain::UsageProvenanceV1::Unknown,
            effective_cost_micros: None,
            cost_class: None,
            cache_status: hiroute_domain::CacheStatusV1::Unknown,
        };
        let (usage, value) = value_projected_attempt(None, &[event]).unwrap();
        assert_eq!(usage.input, Some(3));
        assert_eq!(usage.output, Some(2));
        assert!(value.is_none());
    }
}
