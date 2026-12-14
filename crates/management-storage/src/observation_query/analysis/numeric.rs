//! Frozen numeric inputs for the retained PG scope. The source set and anchors
//! come from scope admission; prices and view arithmetic belong to the caller.
mod input;
mod live;
mod recovered;
mod recovered_live;
mod write;

use super::scope::Scope;
use crate::observation_query::{decode, storage};
use deadpool_postgres::Transaction;
use hiroute_domain::{
    AnalysisProgressV1, ObservationAnalysisQueryV1, ObservationQueryError as Error,
    ObservationReaderContext,
};

pub(crate) use write::{reconcile, release};

use hiroute_domain::{AnalysisModelV1, ObservationMetricCoverageV2, PriceValuationKindV1};
use hiroute_observation::{
    query_v2::{ApiComparisonPricingV1, ProjectedTurnMember},
    valuation::RawUsage,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NumericAttempt {
    pub ordinal: u64,
    pub native_model: Option<String>,
    pub pricing: Option<ApiComparisonPricingV1>,
    pub usage: RawUsage,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NumericRecorded {
    pub currency: String,
    pub valuation_kind: PriceValuationKindV1,
    pub known_sum_micros: Option<u64>,
    pub coverage: ObservationMetricCoverageV2,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AnalysisNumericRow {
    #[serde(skip)]
    pub anchor_id: String,
    #[serde(skip)]
    pub source_epoch: String,
    pub request_id: String,
    pub session_id: String,
    pub at_ms: i64,
    pub finished_at_ms: Option<i64>,
    pub outcome: Option<String>,
    pub receipt_id: Option<String>,
    pub plan_id: Option<String>,
    pub agent_id: String,
    pub terminal: bool,
    pub partial: bool,
    pub pending: bool,
    pub accepted_ordinal: Option<u64>,
    pub traffic: String,
    pub attempts: Vec<NumericAttempt>,
    pub recorded: Vec<NumericRecorded>,
    pub model: AnalysisModelV1,
    pub turn: Option<ProjectedTurnMember>,
    pub credential_relay: bool,
}

pub(crate) struct NumericRead {
    pub pins: Option<Vec<u64>>,
    pub watermark: u64,
    pub progress: Option<AnalysisProgressV1>,
    pub rows: Vec<AnalysisNumericRow>,
}

// Keep the retained request in the join even if its live source was erased.
// Such a miss invalidates the frozen scope instead of returning a smaller bill.
const SOURCES: &str = "
 FROM observation_analysis_source s
 LEFT JOIN observation_query_request r
   ON (r.workspace,r.control_epoch,r.request_id,r.session_id,r.started_at_ms)
    = (s.workspace,s.control_epoch,s.request_id,s.session_id,s.started_at_ms)
   AND r.id <= $4
 WHERE s.workspace=$1 AND s.control_epoch=$2 AND s.scope_id=$3";

async fn progress(
    tx: &Transaction<'_>,
    scope: &Scope,
    now: i64,
) -> Result<Option<AnalysisProgressV1>, Error> {
    let sql = format!("WITH sources AS (
       SELECT s.workspace,s.control_epoch,s.request_id,r.id AS live {SOURCES})
       SELECT count(*),count(s.live),count(d.request_id),
              count(*) FILTER (WHERE d.request_id IS NULL AND v.e IS NULL)
       FROM sources s LEFT JOIN observation_query_numeric_dirty d USING(workspace,control_epoch,request_id)
       LEFT JOIN observation_query_numeric_version v ON (v.workspace,v.control_epoch,v.request_id)
             =(s.workspace,s.control_epoch,s.request_id) AND v.superseded_at IS NULL");
    let row = tx
        .query_one(
            &sql,
            &[
                &scope.workspace,
                &scope.epoch,
                &scope.id,
                &scope.source_watermark,
            ],
        )
        .await
        .map_err(storage)?;
    let total: i64 = row.try_get(0).map_err(storage)?;
    if total != row.try_get::<_, i64>(1).map_err(storage)?
        || u64::try_from(total).ok() != Some(scope.source_count)
    {
        return Err(Error::StalePreview);
    }
    if row.try_get::<_, i64>(3).map_err(storage)? != 0 {
        return Err(Error::Corrupt);
    }
    let pending: i64 = row.try_get(2).map_err(storage)?;
    if pending == 0 {
        return Ok(None);
    }
    let job=tx.query_opt("SELECT p.target_sequence,p.started_ms,p.last_progress_ms,p.running,EXISTS(SELECT 1 FROM observation_analysis_source s JOIN observation_query_numeric_dirty d USING(workspace,control_epoch,request_id) WHERE s.workspace=p.workspace AND s.control_epoch=p.control_epoch AND s.scope_id=$3 AND d.queue_sequence<=p.target_sequence) FROM observation_query_numeric_progress p WHERE workspace=$1 AND control_epoch=$2",&[&scope.workspace,&scope.epoch,&scope.id]).await.map_err(storage)?;
    let mut started = 0;
    let mut last = 0;
    let mut target_ref = "analysis-target/unassigned".to_owned();
    let mut reason = Some("reconciliation_not_started".to_owned());
    if let Some(job) = job {
        let target: i64 = job.try_get(0).map_err(storage)?;
        if target <= 0 {
            return Err(Error::Corrupt);
        }
        if job.try_get::<_, bool>(3).map_err(storage)? {
            target_ref = format!(
                "analysis-target/{}",
                hiroute_domain::CanonicalDigest::of(&(&scope.workspace, &scope.epoch, target))
                    .map_err(|_| Error::Corrupt)?
            );
            if job.try_get::<_, bool>(4).map_err(storage)? {
                started = job.try_get(1).map_err(storage)?;
                last = job.try_get(2).map_err(storage)?;
                if started < 0 || last < 0 {
                    return Err(Error::Corrupt);
                }
                reason = (last == 0).then(|| "reconciliation_progress_unknown".into());
            } else {
                reason = Some("awaiting_reconciliation_target".into());
            }
        }
    }
    let stalled = last > 0 && now.saturating_sub(last) >= 10_000;
    if stalled {
        reason = Some("reconciliation_stalled".into());
    }
    Ok(Some(AnalysisProgressV1 {
        status: if stalled { "stalled" } else { "pending" }.into(),
        phase: "numeric_reconciliation".into(),
        target_ref,
        processed_requests: (total - pending) as u64,
        total_requests: scope.source_count,
        // Zero is the existing protocol's explicit unknown-time sentinel.
        started_at_ms: started,
        last_progress_at_ms: last,
        reason,
        retry_after_ms: 500,
    }))
}

/// Reads in the caller's scope transaction. Before the first successful pin,
/// reconciliation covers the whole captured population, including other pages.
/// Later pending work belongs to newer E and cannot change this scope's rows.
#[cfg(test)]
async fn read(
    tx: &Transaction<'_>,
    reader: &ObservationReaderContext,
    epoch: &str,
    scope: &Scope,
    q: &ObservationAnalysisQueryV1,
    now: i64,
) -> Result<NumericRead, Error> {
    read_with_locks(tx, reader, epoch, scope, q, now, None).await
}

pub(crate) async fn read_with_locks(
    tx: &Transaction<'_>,
    reader: &ObservationReaderContext,
    epoch: &str,
    scope: &Scope,
    q: &ObservationAnalysisQueryV1,
    now: i64,
    locks: Option<&super::recovery::MetaLocks>,
) -> Result<NumericRead, Error> {
    reader.check(now, q.view.content(), q.query.is_some())?;
    if reader.allowed_runs().is_some() || scope.binding != reader.analysis_scope_binding()? {
        return Err(Error::Unauthorized);
    }
    let workspace = reader.workspace().as_str();
    if scope.workspace != workspace || scope.epoch != epoch || scope.expires_ms <= now {
        return Err(Error::StalePreview);
    }
    if !q.view.monetary() {
        return live::read(tx, reader, scope, q, now).await;
    }
    if scope.recovery.is_some() {
        return recovered::read(tx, reader, scope, q, now, locks).await;
    }
    let watermark = match scope.e {
        Some(e) => e,
        None => {
            // Pin/save, writers and lease GC must see the same partition lock.
            super::scope::lock(tx, workspace, epoch).await?;
            let head:i64 = tx.query_one(
                "SELECT numeric_revision FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2",
                &[&workspace,&epoch],
            ).await.map_err(storage)?.try_get(0).map_err(storage)?;
            let e = u64::try_from(head).map_err(|_| Error::Corrupt)?;
            if let Some(progress) = progress(tx, scope, now).await? {
                return Ok(NumericRead {
                    pins: None,
                    watermark: e,
                    progress: Some(progress),
                    rows: Vec::new(),
                });
            }
            e
        }
    };
    let e = i64::try_from(watermark).map_err(|_| Error::Corrupt)?;
    let portal = tx
        .bind(
            include_str!("numeric/pinned.sql"),
            &[
                &workspace,
                &epoch,
                &scope.id,
                &scope.source_watermark,
                &q.request_id,
                &e,
                &q.session_id,
            ],
        )
        .await
        .map_err(storage)?;
    let mut rows = Vec::new();
    loop {
        reader.check(now, false, false)?;
        let batch = tx.query_portal(&portal, 256).await.map_err(storage)?;
        let complete = batch.len() < 256;
        for row in batch {
            if row.try_get::<_, Option<i64>>(3).map_err(storage)?.is_none() {
                return Err(Error::StalePreview);
            }
            let body = row
                .try_get::<_, Option<&str>>(5)
                .map_err(storage)?
                .ok_or(Error::Corrupt)?;
            let mut input: AnalysisNumericRow = decode(body)?;
            if input.request_id != row.try_get::<_, &str>(0).map_err(storage)?
                || input.session_id != row.try_get::<_, &str>(1).map_err(storage)?
                || input.at_ms != row.try_get::<_, i64>(2).map_err(storage)?
            {
                return Err(Error::Corrupt);
            }
            input.anchor_id = row.try_get(4).map_err(storage)?;
            rows.push(input);
        }
        if complete {
            break;
        }
        tokio::task::yield_now().await;
    }
    Ok(NumericRead {
        pins: None,
        watermark,
        progress: None,
        rows,
    })
}

#[cfg(test)]
#[path = "numeric/pg_tests.rs"]
mod pg_tests;
