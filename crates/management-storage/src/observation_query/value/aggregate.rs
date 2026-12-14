//! Preserve the existing exact amount, reported-usage and cache aggregation.
use super::super::*;
use hiroute_domain::*;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Default, Clone, Serialize, Deserialize)]
struct Sum {
    known: Option<u64>,
    missing: u64,
    overflow: bool,
}
impl Sum {
    fn add(&mut self, value: Option<u64>, missing: u64) -> Result<(), Error> {
        self.missing = self
            .missing
            .checked_add(missing)
            .ok_or(Error::ScopeTooLarge)?;
        if let Some(value) = value
            && !self.overflow
        {
            self.known = self.known.unwrap_or(0).checked_add(value);
            self.overflow = self.known.is_none();
        }
        Ok(())
    }
    fn merge(&mut self, other: &Self) -> Result<(), Error> {
        self.add(other.known, other.missing)?;
        self.overflow |= other.overflow;
        if self.overflow {
            self.known = None;
        }
        Ok(())
    }
}
#[derive(Default, Clone, Serialize, Deserialize)]
pub(in crate::observation_query) struct ValueAggregate {
    pending: u64,
    provisional: u64,
    unknown: u64,
    excluded: u64,
    normal_pending: u64,
    normal_provisional: u64,
    unvalued: u64,
    amounts: BTreeMap<String, BTreeMap<String, Sum>>,
    usage: [Sum; 5],
    cache: Cache,
}
#[derive(Default, Clone, Serialize, Deserialize)]
struct Cache {
    read: u64,
    input: u64,
    eligible: u64,
    total: u64,
    zero: u64,
    missing: u64,
    invalid: u64,
    overflow: bool,
}
fn add_counter(to: &mut u64, value: u64) -> Result<(), Error> {
    *to = to.checked_add(value).ok_or(Error::ScopeTooLarge)?;
    Ok(())
}
impl ValueAggregate {
    pub(in crate::observation_query) fn add_request(
        &mut self,
        value: &ObservationValuationSummaryV2,
        attempts: &[crate::tier1::BilledAttempt],
        traffic_kind: &str,
    ) -> Result<(), Error> {
        add_counter(&mut self.pending, u64::from(value.pending))?;
        add_counter(&mut self.provisional, u64::from(!value.terminal_observed))?;
        match traffic_kind {
            "normal" => {}
            "unknown" => {
                add_counter(&mut self.unknown, 1)?;
                return Ok(());
            }
            "connectivity_probe" => {
                add_counter(&mut self.excluded, 1)?;
                return Ok(());
            }
            _ => return Err(Error::Corrupt),
        }
        add_counter(&mut self.normal_pending, u64::from(value.pending))?;
        add_counter(
            &mut self.normal_provisional,
            u64::from(!value.terminal_observed),
        )?;
        if value.amounts.is_empty() {
            add_counter(&mut self.unvalued, 1)?;
        }
        for amount in &value.amounts {
            let sum = self
                .amounts
                .entry(amount.currency.clone())
                .or_default()
                .entry(
                    match amount.valuation_kind {
                        PriceValuationKindV1::UsageEstimate => "usage_estimate",
                        PriceValuationKindV1::ApiEquivalent => "api_equivalent",
                    }
                    .into(),
                )
                .or_default();
            sum.add(
                amount.known_sum_micros,
                u64::from(amount.coverage != ObservationMetricCoverageV2::Complete),
            )?;
        }
        for attempt in attempts {
            let u = &attempt.usage;
            for (sum, reported) in self.usage.iter_mut().zip([
                u.input,
                u.output,
                u.cache_read,
                u.cache_write,
                u.reasoning,
            ]) {
                sum.add(reported, u64::from(reported.is_none()))?;
            }
            add_counter(&mut self.cache.total, 1)?;
            match u.input.zip(u.cache_read) {
                None => add_counter(&mut self.cache.missing, 1)?,
                Some((input, read)) if read > input => add_counter(&mut self.cache.invalid, 1)?,
                Some((0, _)) => add_counter(&mut self.cache.zero, 1)?,
                Some((input, read)) => {
                    add_counter(&mut self.cache.eligible, 1)?;
                    match (
                        self.cache.input.checked_add(input),
                        self.cache.read.checked_add(read),
                    ) {
                        (Some(input), Some(read)) => {
                            self.cache.input = input;
                            self.cache.read = read;
                        }
                        _ => self.cache.overflow = true,
                    }
                }
            }
        }
        Ok(())
    }
    pub(in crate::observation_query) fn add_legacy_amount(
        &mut self,
        currency: String,
        known: Option<u64>,
    ) -> Result<(), Error> {
        self.amounts
            .entry(currency)
            .or_default()
            .entry("legacy_estimate".into())
            .or_default()
            .add(known, u64::from(known.is_none()))
    }
    pub(in crate::observation_query) fn legacy_valued(&mut self) {
        self.unvalued = self.unvalued.saturating_sub(1);
    }
    pub(in crate::observation_query) fn merge(&mut self, other: &Self) -> Result<(), Error> {
        for (to, value) in [
            (&mut self.pending, other.pending),
            (&mut self.provisional, other.provisional),
            (&mut self.unknown, other.unknown),
            (&mut self.excluded, other.excluded),
            (&mut self.normal_pending, other.normal_pending),
            (&mut self.normal_provisional, other.normal_provisional),
            (&mut self.unvalued, other.unvalued),
        ] {
            add_counter(to, value)?;
        }
        for (currency, kinds) in &other.amounts {
            for (kind, sum) in kinds {
                self.amounts
                    .entry(currency.clone())
                    .or_default()
                    .entry(kind.clone())
                    .or_default()
                    .merge(sum)?;
            }
        }
        for (to, value) in self.usage.iter_mut().zip(&other.usage) {
            to.merge(value)?;
        }
        for (to, value) in [
            (&mut self.cache.eligible, other.cache.eligible),
            (&mut self.cache.total, other.cache.total),
            (&mut self.cache.zero, other.cache.zero),
            (&mut self.cache.missing, other.cache.missing),
            (&mut self.cache.invalid, other.cache.invalid),
        ] {
            add_counter(to, value)?;
        }
        match (
            self.cache.input.checked_add(other.cache.input),
            self.cache.read.checked_add(other.cache.read),
        ) {
            (Some(input), Some(read)) => {
                self.cache.input = input;
                self.cache.read = read;
            }
            _ => self.cache.overflow = true,
        }
        self.cache.overflow |= other.cache.overflow;
        Ok(())
    }
    pub(super) fn summary(
        &self,
        q: &ObservationValueQueryV2,
        retention: bool,
        archive: bool,
    ) -> Result<ObservationValueSummaryV2, Error> {
        let mut amounts = Vec::new();
        let gap = self
            .pending
            .saturating_add(self.provisional)
            .saturating_add(self.unknown)
            .saturating_add(self.unvalued);
        for (currency, kinds) in &self.amounts {
            if q.currency.as_ref().is_some_and(|v| v != currency) {
                continue;
            }
            for (kind, sum) in kinds {
                amounts.push(ObservationValueTotalV2 {
                    currency: currency.clone(),
                    valuation_kind: kind.clone(),
                    known_sum_micros: sum.known,
                    coverage: coverage(sum.known, sum.missing.saturating_add(gap), retention),
                    missing_contribution_count: sum.missing.saturating_add(self.unvalued),
                });
            }
        }
        if amounts.len() > 200 {
            return Err(Error::Unavailable);
        }
        let usage = ["input", "output", "cache_read", "cache_write", "reasoning"]
            .into_iter()
            .zip(&self.usage)
            .map(|(metric, sum)| ObservationUsageTotalV2 {
                metric: metric.into(),
                known_sum: sum.known,
                coverage: coverage(
                    sum.known,
                    sum.missing.saturating_add(self.unknown),
                    retention,
                ),
                missing_attempt_count: sum.missing,
            })
            .collect();
        let c = &self.cache;
        let ratio = if c.eligible > 0 && !c.overflow && c.input > 0 {
            u32::try_from(
                (u128::from(c.read) * 10_000 + u128::from(c.input / 2)) / u128::from(c.input),
            )
            .ok()
        } else {
            None
        };
        let cache_gap = c.missing > 0
            || c.invalid > 0
            || c.overflow
            || retention
            || self.normal_pending > 0
            || self.normal_provisional > 0
            || self.unknown > 0;
        let only_zero = c.zero > 0 && c.zero == c.total && c.eligible == 0 && !cache_gap;
        let state = if ratio.is_some() {
            ObservationCacheHitStateV2::Available
        } else if only_zero {
            ObservationCacheHitStateV2::NotApplicable
        } else {
            ObservationCacheHitStateV2::Unknown
        };
        let known = ratio.is_some() || c.zero > 0;
        Ok(ObservationValueSummaryV2 {
            from_ms: q.from_ms,
            to_ms: q.to_ms,
            pending_requests: self.pending,
            provisional_requests: self.provisional,
            unknown_traffic_requests: self.unknown,
            excluded_requests: self.excluded,
            amounts,
            usage,
            input_cache_hit: ObservationCacheHitSummaryV2 {
                state,
                ratio_basis_points: ratio,
                cache_read_tokens: ratio.map(|_| c.read),
                total_input_tokens: ratio.map(|_| c.input),
                eligible_attempt_count: c.eligible,
                total_attempt_count: c.total,
                zero_input_attempt_count: c.zero,
                missing_attempt_count: c.missing,
                invalid_attempt_count: c.invalid,
                arithmetic_overflow: c.overflow,
                archive_coverage_partial: false,
                coverage: match (known, cache_gap) {
                    (false, _) => ObservationMetricCoverageV2::Unknown,
                    (true, false) => ObservationMetricCoverageV2::Complete,
                    _ => ObservationMetricCoverageV2::Partial,
                },
            },
            archive_boundary_partial: archive,
            retention_boundary_partial: retention,
        })
    }
}
fn coverage(sum: Option<u64>, missing: u64, partial: bool) -> ObservationMetricCoverageV2 {
    match (sum, missing, partial) {
        (None, _, _) => ObservationMetricCoverageV2::Unknown,
        (Some(_), 0, false) => ObservationMetricCoverageV2::Complete,
        _ => ObservationMetricCoverageV2::Partial,
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn partial_request_valuation_stays_partial_after_archive_merge() {
        let value = ObservationValuationSummaryV2 {
            schema: "hiroute.observation.valuation-summary/v2".into(),
            request_id: LogicalRequestId::parse("partial-request").unwrap(),
            input_revision: 1,
            settled_revision: Some(1),
            pending: false,
            terminal_observed: true,
            facts_partial: true,
            unknown_attempt_count: Some(7),
            amounts: vec![ObservationValuationAmountV2 {
                currency: "USD".into(),
                valuation_kind: PriceValuationKindV1::UsageEstimate,
                known_sum_micros: Some(37),
                coverage: ObservationMetricCoverageV2::Partial,
                missing_attempt_count: 7,
            }],
        };
        let mut archived = ValueAggregate::default();
        archived.add_request(&value, &[], "normal").unwrap();
        let encoded = encode(&archived).unwrap();
        let archived: ValueAggregate = decode(&encoded).unwrap();
        let mut combined = ValueAggregate::default();
        combined.merge(&archived).unwrap();
        let query = ObservationValueQueryV2 {
            from_ms: 0,
            to_ms: 86_400_000,
            session_id: None,
            plan_id: None,
            currency: None,
        };
        let summary = combined.summary(&query, false, false).unwrap();
        assert_eq!(summary.amounts[0].known_sum_micros, Some(37));
        assert_eq!(
            summary.amounts[0].coverage,
            ObservationMetricCoverageV2::Partial
        );
        assert_eq!(
            summary.amounts[0].missing_contribution_count, 1,
            "the aggregate counts incomplete request contributions, not missing supplier attempts"
        );
    }
    #[test]
    fn currency_sum_crosses_i64_and_keeps_u64_overflow_unknown_after_archive_roundtrip() {
        let mut total = Sum::default();
        total.add(Some(i64::MAX as u64), 0).unwrap();
        total.add(Some(1), 0).unwrap();
        assert_eq!(total.known, Some(9_223_372_036_854_775_808));
        total.add(Some(i64::MAX as u64), 0).unwrap();
        assert_eq!(total.known, Some(u64::MAX));
        total.add(Some(1), 0).unwrap();
        assert_eq!(total.known, None);
        let encoded = encode(&total).unwrap();
        let mut archived: Sum = decode(&encoded).unwrap();
        let mut later = Sum::default();
        later.add(Some(7), 0).unwrap();
        archived.merge(&later).unwrap();
        assert_eq!(
            archived.known, None,
            "a later known day cannot revive an overflowed archived currency total"
        );
        assert!(archived.overflow);
    }
}
