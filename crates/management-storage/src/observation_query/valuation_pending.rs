//! Frozen imported work is an estimation authority, never a new supplier charge.
use super::{Error, decode, encode, ingest, storage};
use crate::tier1::BilledAttempt;
use hiroute_domain::*;
use hiroute_observation::valuation::{
    FrozenValuationInputV1, RawUsage, ValuationRecordV2, aggregate_projected_amounts,
    value_frozen_request,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use tokio_postgres::Transaction;
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Work {
    pub schema: String,
    pub source_id: String,
    pub workspace: String,
    pub epoch: String,
    pub request: String,
    pub session: String,
    pub started: i64,
    pub source_started: i64,
    pub plan: Option<String>,
    pub input: FrozenValuationInputV1,
    pub previous: Option<String>,
    pub before_valuation: String,
    pub before_billing: String,
}
impl Work {
    #[cfg(any(test, feature = "offline-import"))]
    pub(crate) fn source_before(
        request: &str,
        input: &FrozenValuationInputV1,
        previous: Option<&ValuationRecordV2>,
    ) -> Result<String, Error> {
        let summary = ObservationValuationSummaryV2 {
            schema: "hiroute.observation.valuation-summary/v2".into(),
            request_id: LogicalRequestId::parse(request).map_err(storage)?,
            input_revision: input.input_revision,
            settled_revision: previous.map(|v| v.input_revision),
            pending: true,
            terminal_observed: input.terminal,
            facts_partial: input.partial,
            unknown_attempt_count: previous.map(|v| v.unknown_attempt_count),
            amounts: previous
                .map(|v| {
                    v.amounts
                        .iter()
                        .map(|v| ObservationValuationAmountV2 {
                            currency: v.currency.clone(),
                            valuation_kind: v.valuation_kind,
                            known_sum_micros: v.known_sum_micros,
                            coverage: match v.coverage {
                                hiroute_observation::valuation::MetricCoverage::Complete => {
                                    ObservationMetricCoverageV2::Complete
                                }
                                hiroute_observation::valuation::MetricCoverage::Partial => {
                                    ObservationMetricCoverageV2::Partial
                                }
                                hiroute_observation::valuation::MetricCoverage::Unknown => {
                                    ObservationMetricCoverageV2::Unknown
                                }
                            },
                            missing_attempt_count: v.missing_attempt_count,
                        })
                        .collect()
                })
                .unwrap_or_default(),
        };
        encode(&summary)
    }
    pub(crate) fn validate(&self) -> Result<(), Error> {
        if self.schema != "hiroute.imported-valuation-work/v1"
            || self.source_id.is_empty()
            || self.started < 0
            || self.source_started < 0
            || self.epoch.is_empty()
            || self.input.input_revision == 0
            || self.input.attempts.len() > 256
        {
            return Err(Error::Corrupt);
        }
        WorkspaceId::parse(&self.workspace).map_err(storage)?;
        LogicalRequestId::parse(&self.request).map_err(storage)?;
        SessionId::parse(&self.session).map_err(storage)?;
        CanonicalDigest::parse(&self.input.input_digest).map_err(storage)?;
        if self
            .input
            .attempts
            .windows(2)
            .any(|pair| pair[0].2 >= pair[1].2)
        {
            return Err(Error::Corrupt);
        }
        let mut ordinals = BTreeSet::new();
        let billing: Vec<BilledAttempt> = decode(&self.before_billing)?;
        let billed = billing
            .iter()
            .map(|attempt| u64::from(attempt.ordinal))
            .collect::<BTreeSet<_>>();
        if billed.len() != billing.len() {
            return Err(Error::Corrupt);
        }
        for (pricing, usage, ordinal) in &self.input.attempts {
            if !ordinals.insert(*ordinal) || !billed.contains(ordinal) {
                return Err(Error::Corrupt);
            }
            let pricing = pricing
                .as_deref()
                .map(decode::<ExecutionPricingEvidenceV1>)
                .transpose()?;
            if let Some(pricing) = &pricing {
                pricing.validate().map_err(storage)?;
                if pricing
                    .quote
                    .iter()
                    .chain(pricing.reference_quote.iter())
                    .any(|quote| quote.exact_target.workspace_id.as_str() != self.workspace)
                {
                    return Err(Error::Corrupt);
                }
            }
            let usage = usage
                .as_deref()
                .map(decode::<RawUsage>)
                .transpose()?
                .unwrap_or_default();
            let original = billing
                .iter()
                .find(|attempt| u64::from(attempt.ordinal) == *ordinal)
                .ok_or(Error::Corrupt)?;
            if original.attempt_id.is_empty()
                || original.model.is_empty()
                || original.pricing != pricing
                || original.usage != usage.into()
            {
                return Err(Error::Corrupt);
            }
        }
        if ordinals != billed
            || self
                .input
                .accepted_ordinal
                .is_some_and(|ordinal| !ordinals.contains(&ordinal))
        {
            return Err(Error::Corrupt);
        }
        let before: ObservationValuationSummaryV2 = decode(&self.before_valuation)?;
        if before.schema != "hiroute.observation.valuation-summary/v2"
            || before.terminal_observed != self.input.terminal
            || before.request_id.as_str() != self.request
            || before.input_revision != self.input.input_revision
            || !before.pending
        {
            return Err(Error::Corrupt);
        }
        if let Some(previous) = self.previous.as_deref() {
            let previous: ValuationRecordV2 = decode(previous)?;
            if (previous.input_digest == self.input.input_digest
                && (previous.terminal_observed != self.input.terminal
                    || (self.input.partial && !previous.facts_partial)))
                || previous.input_revision > self.input.input_revision
                || (previous.input_digest == self.input.input_digest
                    && previous.input_revision != self.input.input_revision)
                || (previous.input_revision == self.input.input_revision
                    && previous.input_digest != self.input.input_digest)
            {
                return Err(Error::Corrupt);
            }
        }
        Ok(())
    }
    pub(crate) fn outcome(&self) -> Result<(String, String, String), Error> {
        self.validate()?;
        let previous = self
            .previous
            .as_deref()
            .map(decode::<ValuationRecordV2>)
            .transpose()?;
        let current = previous
            .as_ref()
            .is_some_and(|record| record.input_digest == self.input.input_digest);
        let record = if current {
            previous.clone().ok_or(Error::Corrupt)?
        } else {
            value_frozen_request(
                self.input.clone(),
                previous.as_ref().map(|record| record.input_revision),
            )
            .map_err(storage)?
        };
        if aggregate_projected_amounts(
            &record.attempts,
            record.unknown_attempt_count,
            record.facts_partial,
            record.terminal_observed,
        ) != record.amounts
        {
            return Err(Error::Corrupt);
        }
        let record_body = if current {
            self.previous.clone().ok_or(Error::Corrupt)?
        } else {
            encode(&record)?
        };
        let mut billing: Vec<BilledAttempt> = decode(&self.before_billing)?;
        {
            let mut values = record.attempts.iter();
            let mut by_ordinal = BTreeMap::new();
            for (pricing, _, ordinal) in &self.input.attempts {
                let quote = pricing
                    .as_deref()
                    .map(decode::<ExecutionPricingEvidenceV1>)
                    .transpose()?
                    .and_then(|pricing| pricing.quote);
                if let Some(quote) = quote {
                    let valued = values.next().ok_or(Error::Corrupt)?;
                    if valued.quote != quote
                        || valued.currency != quote.currency
                        || valued.valuation_kind != quote.valuation_kind
                    {
                        return Err(Error::Corrupt);
                    }
                    by_ordinal.insert(*ordinal, valued.clone());
                }
            }
            if values.next().is_some() {
                return Err(Error::Corrupt);
            }
            for attempt in &mut billing {
                attempt.valuation = by_ordinal.remove(&u64::from(attempt.ordinal));
            }
        }
        let summary = ObservationValuationSummaryV2 {
            schema: "hiroute.observation.valuation-summary/v2".into(),
            request_id: LogicalRequestId::parse(&self.request).map_err(storage)?,
            input_revision: self.input.input_revision,
            settled_revision: Some(record.input_revision),
            pending: false,
            terminal_observed: record.terminal_observed,
            facts_partial: record.facts_partial,
            unknown_attempt_count: Some(record.unknown_attempt_count),
            amounts: record
                .amounts
                .iter()
                .map(|amount| ObservationValuationAmountV2 {
                    currency: amount.currency.clone(),
                    valuation_kind: amount.valuation_kind,
                    known_sum_micros: amount.known_sum_micros,
                    coverage: match amount.coverage {
                        hiroute_observation::valuation::MetricCoverage::Complete => {
                            ObservationMetricCoverageV2::Complete
                        }
                        hiroute_observation::valuation::MetricCoverage::Partial => {
                            ObservationMetricCoverageV2::Partial
                        }
                        hiroute_observation::valuation::MetricCoverage::Unknown => {
                            ObservationMetricCoverageV2::Unknown
                        }
                    },
                    missing_attempt_count: amount.missing_attempt_count,
                })
                .collect(),
        };
        Ok((record_body, encode(&summary)?, encode(&billing)?))
    }
}
async fn installed(tx: &Transaction<'_>) -> Result<bool, Error> {
    tx.query_one(
        "SELECT to_regclass('observation_query_valuation_pending') IS NOT NULL",
        &[],
    )
    .await
    .map_err(storage)?
    .try_get(0)
    .map_err(storage)
}
pub(crate) async fn settle_one(
    tx: &Transaction<'_>,
    ws: &str,
    epoch: &str,
    request: &str,
) -> Result<bool, Error> {
    let Some(row)=tx.query_opt("SELECT w.body,w.digest,w.source_id,w.input_revision::text,w.input_digest,w.source_started_ms FROM observation_query_valuation_work w JOIN observation_query_valuation_pending p USING(workspace,control_epoch,request_id) WHERE w.workspace=$1 AND w.control_epoch=$2 AND w.request_id=$3 FOR UPDATE OF p",&[&ws,&epoch,&request]).await.map_err(storage)?else{return Ok(false)};
    let body: String = row.try_get(0).map_err(storage)?;
    let work: Work = decode(&body)?;
    if CanonicalDigest::of_bytes(body.as_bytes()).as_str()
        != row.try_get::<_, String>(1).map_err(storage)?
        || work.workspace != ws
        || work.epoch != epoch
        || work.request != request
        || row.try_get::<_, String>(2).map_err(storage)? != work.source_id
        || row.try_get::<_, String>(3).map_err(storage)? != work.input.input_revision.to_string()
        || row.try_get::<_, String>(4).map_err(storage)? != work.input.input_digest
        || row.try_get::<_, i64>(5).map_err(storage)? != work.source_started
    {
        return Err(Error::Corrupt);
    }
    let (record, valuation, billing) = work.outcome()?;
    let live=tx.query_one("SELECT session_id,started_at_ms,plan_id,accepted_ordinal,valuation,billing FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",&[&ws,&epoch,&request]).await.map_err(storage)?;
    if live.try_get::<_, String>(0).map_err(storage)? != work.session
        || live.try_get::<_, i64>(1).map_err(storage)? != work.started
        || live.try_get::<_, Option<String>>(2).map_err(storage)? != work.plan
        || live
            .try_get::<_, Option<i32>>(3)
            .map_err(storage)?
            .map(u64::try_from)
            .transpose()
            .map_err(storage)?
            != work.input.accepted_ordinal
    {
        return Err(Error::Corrupt);
    }
    let current_valuation: String = live.try_get(4).map_err(storage)?;
    let current_billing: String = live.try_get(5).map_err(storage)?;
    if (current_valuation != valuation || current_billing != billing)
        && (current_valuation != work.before_valuation || current_billing != work.before_billing)
    {
        return Err(Error::Corrupt);
    }
    let revision = work.input.input_revision.to_string();
    let digest = CanonicalDigest::of_bytes(record.as_bytes()).to_string();
    if let Some(previous)=tx.query_opt("SELECT input_digest,digest,body FROM observation_query_valuation_result WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND input_revision=$4::text::numeric",&[&ws,&epoch,&request,&revision]).await.map_err(storage)?{if previous.try_get::<_,String>(0).map_err(storage)?!=work.input.input_digest||previous.try_get::<_,String>(1).map_err(storage)?!=digest||previous.try_get::<_,String>(2).map_err(storage)?!=record{return Err(Error::Corrupt)}}else{tx.execute("INSERT INTO observation_query_valuation_result(workspace,control_epoch,request_id,input_revision,input_digest,digest,body) VALUES($1,$2,$3,$4::text::numeric,$5,$6,$7)",&[&ws,&epoch,&request,&revision,&work.input.input_digest,&digest,&record]).await.map_err(storage)?;}
    if current_valuation != valuation || current_billing != billing {
        tx.execute("UPDATE observation_query_request SET valuation=$4,billing=$5 WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",&[&ws,&epoch,&request,&valuation,&billing]).await.map_err(storage)?;
    }
    tx.execute("DELETE FROM observation_query_valuation_pending WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",&[&ws,&epoch,&request]).await.map_err(storage)?;
    Ok(true)
}
pub(crate) async fn reconcile(
    tx: &Transaction<'_>,
    ws: &str,
    epoch: &str,
    limit: u32,
) -> Result<usize, Error> {
    if limit == 0 || !installed(tx).await? {
        return Ok(0);
    }
    ingest::lock(tx, ws, epoch).await.map_err(storage)?;
    let rows=tx.query("SELECT request_id FROM observation_query_valuation_pending WHERE workspace=$1 AND control_epoch=$2 ORDER BY request_id LIMIT $3",&[&ws,&epoch,&i64::from(limit.min(200))]).await.map_err(storage)?;
    for row in &rows {
        settle_one(
            tx,
            ws,
            epoch,
            &row.try_get::<_, String>(0).map_err(storage)?,
        )
        .await?;
    }
    Ok(rows.len())
}
pub(super) async fn settle_requests(
    tx: &Transaction<'_>,
    ws: &str,
    epoch: &str,
    rows: &[tokio_postgres::Row],
) -> Result<bool, Error> {
    if !installed(tx).await? {
        return Ok(false);
    }
    ingest::lock(tx, ws, epoch).await.map_err(storage)?;
    let mut changed = false;
    for row in rows {
        changed |= settle_one(
            tx,
            ws,
            epoch,
            &row.try_get::<_, String>(0).map_err(storage)?,
        )
        .await?;
    }
    Ok(changed)
}

pub(super) async fn archive_day(
    tx: &Transaction<'_>,
    ws: &str,
    epoch: &str,
    request: &str,
    default: i64,
) -> Result<i64, Error> {
    if !installed(tx).await? {
        return Ok(default);
    }
    let row=tx.query_opt("SELECT source_started_ms FROM observation_query_valuation_work WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",&[&ws,&epoch,&request]).await.map_err(storage)?;
    row.map(|row| {
        row.try_get::<_, i64>(0).map_err(storage).and_then(|value| {
            if value < 0 {
                Err(Error::Corrupt)
            } else {
                Ok(value.div_euclid(86_400_000))
            }
        })
    })
    .unwrap_or(Ok(default))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn frozen_work() -> Work {
        let usage = RawUsage {
            input: Some(11),
            output: Some(3),
            read: None,
            write: None,
            reasoning: None,
        };
        let input = FrozenValuationInputV1 {
            input_revision: 2,
            input_digest: CanonicalDigest::of_bytes(b"original-input-chain").to_string(),
            terminal: true,
            partial: false,
            accepted_ordinal: Some(0),
            attempts: vec![(None, Some(encode(&usage).unwrap()), 0)],
        };
        let billing = vec![BilledAttempt {
            attempt_id: "actual-attempt".into(),
            model: "observed-model".into(),
            ordinal: 0,
            bundle_revision: 0,
            publication_revision: "source-publication".into(),
            usage: usage.into(),
            valuation: None,
            pricing: None,
        }];
        Work {
            schema: "hiroute.imported-valuation-work/v1".into(),
            source_id: "frozen-source".into(),
            workspace: WorkspaceId::DEFAULT.into(),
            epoch: "imported-epoch".into(),
            request: "retained-request".into(),
            session: "retained-session".into(),
            started: 10,
            source_started: 11,
            plan: None,
            before_valuation: Work::source_before("retained-request", &input, None).unwrap(),
            before_billing: encode(&billing).unwrap(),
            input,
            previous: None,
        }
    }
    #[test]
    fn an_explicit_unpriced_input_finishes_unknown_without_inventing_money_or_usage() {
        let work = frozen_work();
        let (record, summary, billing) = work.outcome().unwrap();
        let record: ValuationRecordV2 = decode(&record).unwrap();
        let summary: ObservationValuationSummaryV2 = decode(&summary).unwrap();
        let billing: Vec<BilledAttempt> = decode(&billing).unwrap();
        assert_eq!(record.unknown_attempt_count, 1);
        assert!(record.amounts.is_empty());
        assert!(!summary.pending);
        assert_eq!(summary.settled_revision, Some(2));
        assert_eq!(billing[0].attempt_id, "actual-attempt");
        assert_eq!(billing[0].usage.cache_read, None);
        assert!(billing[0].valuation.is_none());
    }
    #[test]
    fn missing_identity_or_contradictory_reported_usage_remains_refused() {
        let mut work = frozen_work();
        work.before_billing = "[]".into();
        assert!(work.outcome().is_err());
        let mut work = frozen_work();
        work.input.attempts[0].1 = Some(encode(&RawUsage::default()).unwrap());
        assert!(work.outcome().is_err());
    }
    #[test]
    fn an_already_settled_source_record_keeps_its_exact_body() {
        let mut work = frozen_work();
        let mut record = value_frozen_request(work.input.clone(), None).unwrap();
        record.algorithm = "retained-source-algorithm".into();
        let original = serde_json::to_string_pretty(&record).unwrap();
        work.previous = Some(original.clone());
        work.before_valuation =
            Work::source_before(&work.request, &work.input, Some(&record)).unwrap();
        let (result, summary, _) = work.outcome().unwrap();
        assert_eq!(result, original);
        assert!(
            !decode::<ObservationValuationSummaryV2>(&summary)
                .unwrap()
                .pending
        );
    }
}
