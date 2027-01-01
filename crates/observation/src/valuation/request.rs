//! Pure settlement of a retained request. All quotes and usage are already frozen;
//! callers own storage, queue acknowledgement and immutable revision publication.
use super::worker::normalize;
use super::*;
use hiroute_domain::ExecutionPricingEvidenceV1;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrozenValuationInputV1 {
    pub input_revision: u64,
    pub input_digest: String,
    pub terminal: bool,
    pub partial: bool,
    pub accepted_ordinal: Option<u64>,
    /// Exact persisted pricing JSON, usage JSON and actual attempt ordinal.
    pub attempts: Vec<(Option<String>, Option<String>, u64)>,
}

pub fn value_frozen_request(
    input: FrozenValuationInputV1,
    supersedes: Option<u64>,
) -> Result<ValuationRecordV2, ValuationError> {
    let FrozenValuationInputV1 {
        input_revision: revision,
        input_digest: digest,
        terminal,
        partial,
        accepted_ordinal,
        attempts: inputs,
    } = input;
    let truncated = inputs.len() > 256;
    let mut record = ValuationRecordV2 {
        algorithm: VALUATION_ALGORITHM.into(),
        input_revision: revision,
        input_digest: digest.clone(),
        supersedes,
        terminal_observed: terminal,
        facts_partial: partial || truncated,
        unknown_attempt_count: u64::from(truncated),
        attempts: vec![],
        amounts: vec![],
        reference_comparison: None,
    };
    let mut reference_input = None;
    for (pricing, usage, ordinal) in inputs.into_iter().take(256) {
        let pricing = match pricing
            .map(|json| serde_json::from_str::<ExecutionPricingEvidenceV1>(&json))
            .transpose()
        {
            Ok(value) => value,
            Err(_) => {
                record.unknown_attempt_count += 1;
                record.facts_partial = true;
                continue;
            }
        };
        let Some(pricing) = pricing else {
            record.unknown_attempt_count += 1;
            continue;
        };
        let Some(_) = &pricing.quote else {
            record.unknown_attempt_count += 1;
            continue;
        };
        let raw = match usage
            .map(|json| serde_json::from_str::<RawUsage>(&json))
            .transpose()
        {
            Ok(value) => value.unwrap_or_default(),
            Err(_) => {
                record.unknown_attempt_count += 1;
                record.facts_partial = true;
                continue;
            }
        };
        let usage = normalize(&pricing, &raw);
        if accepted_ordinal == Some(ordinal) {
            reference_input = pricing
                .reference_quote
                .clone()
                .map(|reference| (reference, usage.clone()));
        }
        match value_recorded_attempt(&pricing, &raw) {
            Ok(attempt) => record.attempts.push(attempt),
            Err(_) => {
                record.unknown_attempt_count += 1;
                record.facts_partial = true;
            }
        }
    }
    if record
        .attempts
        .iter()
        .any(|attempt| attempt.algorithm == EQUAL_RATE_VALUATION_ALGORITHM)
    {
        record.algorithm = EQUAL_RATE_VALUATION_ALGORITHM.into();
    }
    record.amounts = aggregate_projected_amounts(
        &record.attempts,
        record.unknown_attempt_count,
        record.facts_partial,
        terminal,
    );
    if let Some((reference, usage)) = reference_input {
        record.reference_comparison = Some(compare_reference(
            &reference,
            &usage,
            &record.attempts,
            terminal && !record.facts_partial && record.unknown_attempt_count == 0,
        )?);
    }
    Ok(record)
}
