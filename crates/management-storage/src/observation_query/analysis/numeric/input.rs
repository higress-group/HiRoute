//! Immutable numeric inputs extracted from already committed request projections.
use super::{AnalysisNumericRow, NumericAttempt, NumericRecorded};
use crate::tier1::BilledAttempt;
use hiroute_domain::*;
use hiroute_observation::{
    query_v2::{ApiComparisonPricingV1, ProjectedTurnMember},
    valuation::RawUsage,
};
use std::collections::{BTreeMap, BTreeSet};

type Error = ObservationQueryError;

pub(crate) struct Source {
    pub request_id: String,
    pub session_id: String,
    pub turn_id: String,
    pub started_at_ms: i64,
    pub finished_at_ms: Option<i64>,
    pub outcome: Option<String>,
    pub receipt_id: Option<String>,
    pub plan_id: Option<String>,
    pub agent_id: String,
    pub traffic: String,
    pub accepted_ordinal: Option<u32>,
    pub native_model: Option<String>,
}

struct Started {
    attempt_id: String,
    native_model: String,
    model_id: String,
    profile_digest: String,
    credential_digest: String,
}

/// Source rows and typed payloads must come from the same workspace/epoch SQL
/// selection. Check their request identity again before retaining a version.
pub(crate) fn project(
    source: Source,
    valuation: Option<ObservationValuationSummaryV2>,
    billing: Vec<BilledAttempt>,
    mut facts: Vec<ExecutionFactEnvelopeV1>,
    mut turn: Option<ProjectedTurnMember>,
) -> Result<AnalysisNumericRow, Error> {
    if LogicalRequestId::parse(&source.request_id).is_err()
        || SessionId::parse(&source.session_id).is_err()
        || TurnId::parse(&source.turn_id).is_err()
        || source.started_at_ms < 0
        || !matches!(
            source.traffic.as_str(),
            "normal" | "unknown" | "connectivity_probe"
        )
    {
        return Err(Error::Corrupt);
    }
    if valuation.as_ref().is_some_and(|v| {
        v.request_id.as_str() != source.request_id
            || v.schema != "hiroute.observation.valuation-summary/v2"
            || v.settled_revision
                .is_some_and(|revision| revision > v.input_revision)
    }) {
        return Err(Error::Corrupt);
    }
    let mut amount_keys = BTreeSet::new();
    for amount in valuation.iter().flat_map(|v| &v.amounts) {
        let kind = match amount.valuation_kind {
            PriceValuationKindV1::UsageEstimate => "usage_estimate",
            PriceValuationKindV1::ApiEquivalent => "api_equivalent",
        };
        if amount.currency.is_empty()
            || !amount_keys.insert((amount.currency.as_str(), kind))
            || (amount.coverage == ObservationMetricCoverageV2::Complete
                && amount.known_sum_micros.is_none())
        {
            return Err(Error::Corrupt);
        }
    }
    facts.sort_by_key(|fact| fact.sequence);
    let workspace = facts.first().map(|fact| &fact.correlation.workspace_id);
    let mut starts = BTreeMap::new();
    let mut reasoning = BTreeMap::new();
    for envelope in &facts {
        if envelope.correlation.request_id.as_str() != source.request_id
            || envelope.correlation.conversation_id.as_str() != source.session_id
            || envelope.correlation.turn_id.as_str() != source.turn_id
            || Some(&envelope.correlation.workspace_id) != workspace
        {
            return Err(Error::Corrupt);
        }
        match &envelope.fact {
            ExecutionFactV1::AttemptStarted {
                ordinal,
                request_model,
                model_configuration_id,
                profile_digest,
                credential_ref,
                key_id,
                ..
            } => {
                let started = Started {
                    attempt_id: envelope
                        .attempt_id
                        .as_ref()
                        .ok_or(Error::Corrupt)?
                        .to_string(),
                    native_model: request_model.clone(),
                    model_id: model_configuration_id.clone(),
                    profile_digest: profile_digest.as_str().into(),
                    credential_digest: CanonicalDigest::of(&(credential_ref, key_id))
                        .map_err(|_| Error::Corrupt)?
                        .to_string(),
                };
                if starts.insert(*ordinal, started).is_some() {
                    return Err(Error::Corrupt);
                }
            }
            ExecutionFactV1::CandidateDecision(candidate) => {
                let key = (
                    candidate.model_configuration_id.clone(),
                    candidate.profile_digest.as_str().to_owned(),
                );
                // Match SQLite's first retained candidate for an exact profile.
                reasoning
                    .entry(key)
                    .or_insert_with(|| candidate.reasoning_profile_id.clone());
            }
            ExecutionFactV1::AgentTurnAdmitted(_) => {
                if let Some(admission) = ProjectedTurnMember::admission(envelope)? {
                    if let Some(current) = &mut turn {
                        current.merge(admission, false);
                    } else {
                        turn = Some(admission);
                    }
                }
            }
            _ => {}
        }
    }
    let mut ordinals = BTreeSet::new();
    let mut attempt_ids = BTreeSet::new();
    let mut attempts = Vec::with_capacity(billing.len());
    for billed in billing {
        if !ordinals.insert(billed.ordinal) || !attempt_ids.insert(billed.attempt_id.clone()) {
            return Err(Error::Corrupt);
        }
        let start = starts.get(&billed.ordinal);
        if start
            .is_some_and(|s| s.attempt_id != billed.attempt_id || s.native_model != billed.model)
        {
            return Err(Error::Corrupt);
        }
        let usage = billed.usage;
        attempts.push(NumericAttempt {
            ordinal: u64::from(billed.ordinal),
            native_model: Some(billed.model),
            usage: RawUsage {
                input: usage.input,
                output: usage.output,
                read: usage.cache_read,
                write: usage.cache_write,
                reasoning: usage.reasoning,
            },
            pricing: billed
                .pricing
                .as_ref()
                .and_then(ApiComparisonPricingV1::from_execution),
        });
    }
    // A typed start without its billing carrier must remain a missing attempt.
    // This also preserves relay identity when admitting incomplete older data.
    let billing_partial = starts.keys().any(|ordinal| !ordinals.contains(ordinal));
    for (ordinal, start) in &starts {
        if ordinals.contains(ordinal) {
            continue;
        }
        attempts.push(NumericAttempt {
            ordinal: u64::from(*ordinal),
            native_model: Some(start.native_model.clone()),
            usage: RawUsage::default(),
            pricing: None,
        });
    }
    let credential_relay = starts.iter().any(|(ordinal, start)| {
        ordinal
            .checked_add(1)
            .and_then(|next| starts.get(&next))
            .is_some_and(|next| {
                next.native_model == start.native_model
                    && next.credential_digest != start.credential_digest
            })
    });
    attempts.sort_by_key(|attempt| attempt.ordinal);
    let accepted = source
        .accepted_ordinal
        .and_then(|ordinal| starts.get(&ordinal));
    let retained_native = source.accepted_ordinal.and_then(|ordinal| {
        attempts
            .iter()
            .find(|attempt| attempt.ordinal == u64::from(ordinal))
            .and_then(|attempt| attempt.native_model.as_ref())
    });
    if retained_native
        .zip(source.native_model.as_ref())
        .is_some_and(|(a, b)| a != b)
    {
        return Err(Error::Corrupt);
    }
    let model = AnalysisModelV1 {
        native_model: source
            .accepted_ordinal
            .and(retained_native.cloned().or(source.native_model)),
        model_configuration_id: accepted.map(|a| a.model_id.clone()),
        reasoning_profile_id: accepted.and_then(|a| {
            reasoning
                .get(&(a.model_id.clone(), a.profile_digest.clone()))
                .cloned()
                .flatten()
        }),
    };
    Ok(AnalysisNumericRow {
        source_epoch: String::new(),
        anchor_id: String::new(),
        request_id: source.request_id,
        session_id: source.session_id,
        at_ms: source.started_at_ms,
        finished_at_ms: source.finished_at_ms,
        outcome: source.outcome,
        receipt_id: source.receipt_id,
        plan_id: source.plan_id,
        agent_id: source.agent_id,
        traffic: source.traffic,
        terminal: valuation.as_ref().is_some_and(|v| v.terminal_observed),
        partial: billing_partial || valuation.as_ref().is_none_or(|v| v.facts_partial),
        pending: valuation.as_ref().is_none_or(|v| v.pending),
        accepted_ordinal: source.accepted_ordinal.map(u64::from),
        recorded: valuation
            .map(|v| {
                v.amounts
                    .into_iter()
                    .map(|a| NumericRecorded {
                        currency: a.currency,
                        valuation_kind: a.valuation_kind,
                        known_sum_micros: a.known_sum_micros,
                        coverage: a.coverage,
                    })
                    .collect()
            })
            .unwrap_or_default(),
        attempts,
        model,
        turn,
        credential_relay,
    })
}

#[cfg(test)]
#[path = "input_tests.rs"]
mod tests;
