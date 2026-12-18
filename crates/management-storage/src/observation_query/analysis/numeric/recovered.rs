//! Per-source immutable E pins; no historical reconciliation or epoch writes on read.
use super::*;
use crate::observation_query::analysis::scope;
use std::collections::BTreeMap;

async fn progress(
    tx: &Transaction<'_>,
    scope: &Scope,
    epochs: &[String],
    now: i64,
) -> Result<Option<AnalysisProgressV1>, Error> {
    let rows=tx.query("WITH sources AS(SELECT s.request_id,COALESCE(s.source_epoch,s.control_epoch) AS source_epoch,r.id AS live FROM observation_analysis_source s LEFT JOIN observation_query_request r ON r.workspace=s.workspace AND r.control_epoch=COALESCE(s.source_epoch,s.control_epoch) AND r.request_id=s.request_id AND r.session_id=s.session_id AND r.started_at_ms=s.started_at_ms AND r.id<=$4 WHERE s.workspace=$1 AND s.control_epoch=$2 AND s.scope_id=$3 AND COALESCE(s.source_epoch,s.control_epoch)=ANY($5)) SELECT s.source_epoch,count(*),count(s.live),count(d.request_id),count(*) FILTER(WHERE d.request_id IS NULL AND v.e IS NULL) FROM sources s LEFT JOIN observation_query_numeric_dirty d ON d.workspace=$1 AND d.control_epoch=s.source_epoch AND d.request_id=s.request_id LEFT JOIN observation_query_numeric_version v ON v.workspace=$1 AND v.control_epoch=s.source_epoch AND v.request_id=s.request_id AND v.superseded_at IS NULL GROUP BY s.source_epoch",&[&scope.workspace,&scope.epoch,&scope.id,&scope.source_watermark,&epochs]).await.map_err(storage)?;
    let mut total = 0u64;
    let mut pending = 0u64;
    let mut partitions = BTreeMap::<String, u64>::new();
    for row in rows {
        let count = u64::try_from(row.get::<_, i64>(1)).map_err(storage)?;
        let live = u64::try_from(row.get::<_, i64>(2)).map_err(storage)?;
        if count != live {
            return Err(Error::StalePreview);
        }
        if row.get::<_, i64>(4) != 0 {
            return Err(Error::Corrupt);
        }
        let waiting = u64::try_from(row.get::<_, i64>(3)).map_err(storage)?;
        total = total.checked_add(count).ok_or(Error::Corrupt)?;
        pending = pending.checked_add(waiting).ok_or(Error::Corrupt)?;
        if waiting > 0 {
            partitions.insert(row.get(0), waiting);
        }
    }
    if total != scope.source_count {
        return Err(Error::StalePreview);
    }
    if pending == 0 {
        return Ok(None);
    }
    let mut known = true;
    let mut stalled = false;
    let mut started = i64::MAX;
    let mut last = i64::MAX;
    let mut targets = Vec::new();
    for epoch in partitions.keys() {
        let job=tx.query_opt("SELECT p.target_sequence,p.started_ms,p.last_progress_ms,p.running,EXISTS(SELECT 1 FROM observation_analysis_source s JOIN observation_query_numeric_dirty d ON d.workspace=s.workspace AND d.control_epoch=COALESCE(s.source_epoch,s.control_epoch) AND d.request_id=s.request_id WHERE s.workspace=p.workspace AND s.control_epoch=$4 AND s.scope_id=$3 AND COALESCE(s.source_epoch,s.control_epoch)=p.control_epoch AND d.queue_sequence<=p.target_sequence) FROM observation_query_numeric_progress p WHERE workspace=$1 AND control_epoch=$2",&[&scope.workspace,&epoch,&scope.id,&scope.epoch]).await.map_err(storage)?;
        if let Some(job) = job {
            let target: i64 = job.get(0);
            let begin: i64 = job.get(1);
            let recent: i64 = job.get(2);
            if target <= 0 || begin < 0 || recent < 0 {
                return Err(Error::Corrupt);
            }
            targets.push((epoch.clone(), Some(target)));
            if job.get::<_, bool>(3) && job.get::<_, bool>(4) {
                started = started.min(begin);
                last = last.min(recent);
                known &= begin > 0 && recent > 0;
                stalled |= recent > 0 && now.saturating_sub(recent) >= 10_000;
            } else {
                known = false;
            }
        } else {
            targets.push((epoch.clone(), None));
            known = false;
        }
    }
    Ok(Some(AnalysisProgressV1 {
        status: if stalled { "stalled" } else { "pending" }.into(),
        phase: "numeric_reconciliation".into(),
        target_ref: format!(
            "analysis-target/{}",
            scope::digest(&(&scope.workspace, &scope.epoch, targets))?
        ),
        processed_requests: total - pending,
        total_requests: total,
        started_at_ms: if known { started } else { 0 },
        last_progress_at_ms: if known { last } else { 0 },
        reason: Some(
            if stalled {
                "reconciliation_stalled"
            } else if known {
                "awaiting_reconciliation_target"
            } else {
                "reconciliation_progress_unknown"
            }
            .into(),
        ),
        retry_after_ms: 500,
    }))
}

pub(super) async fn read(
    tx: &Transaction<'_>,
    reader: &ObservationReaderContext,
    scope: &Scope,
    q: &ObservationAnalysisQueryV1,
    now: i64,
    locks: Option<&crate::observation_query::analysis::recovery::MetaLocks>,
) -> Result<NumericRead, Error> {
    let captured = scope.recovery.as_ref().ok_or(Error::Corrupt)?;
    captured.validate(&scope.epoch)?;
    let pins = if let Some(pins) = &captured.numeric {
        if pins.last().copied() != scope.e {
            return Err(Error::Corrupt);
        }
        pins.clone()
    } else {
        if scope.e.is_some() {
            return Err(Error::Corrupt);
        }
        let isolation: String = tx
            .query_one("SHOW transaction_isolation", &[])
            .await
            .map_err(storage)?
            .get(0);
        // Existing orchestrator retries a deferred first pin on its original
        // deadline after taking the current lock in a read-committed transaction.
        if isolation != "read committed" {
            return Err(Error::Unavailable);
        }
        let Some(locks) = locks else {
            return Err(Error::Unavailable);
        };
        if !locks.covers(tx, &scope.workspace, &captured.epochs).await? {
            return Err(Error::Unavailable);
        }
        let rows=tx.query("SELECT COALESCE(m.numeric_revision,0) FROM unnest($2::text[]) WITH ORDINALITY e(epoch,ord) LEFT JOIN observation_query_meta m ON m.workspace=$1 AND m.control_epoch=e.epoch ORDER BY e.ord",&[&scope.workspace,&captured.epochs]).await.map_err(storage)?;
        let pins = rows
            .into_iter()
            .map(|row| u64::try_from(row.get::<_, i64>(0)).map_err(storage))
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(progress) = progress(tx, scope, &captured.epochs, now).await? {
            return Ok(NumericRead {
                watermark: *pins.last().ok_or(Error::Corrupt)?,
                progress: Some(progress),
                rows: Vec::new(),
                pins: None,
            });
        }
        pins
    };
    let signed = pins
        .iter()
        .map(|value| i64::try_from(*value).map_err(storage))
        .collect::<Result<Vec<_>, _>>()?;
    let current = i64::try_from(*pins.last().ok_or(Error::Corrupt)?).map_err(storage)?;
    let portal = tx
        .bind(
            include_str!("recovered_pinned.sql"),
            &[
                &scope.workspace,
                &scope.epoch,
                &scope.id,
                &scope.source_watermark,
                &q.request_id,
                &current,
                &q.session_id,
                &captured.epochs,
                &signed,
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
            let raw = row
                .try_get::<_, Option<&str>>(5)
                .map_err(storage)?
                .ok_or(Error::Corrupt)?;
            let mut input: AnalysisNumericRow = decode(raw)?;
            if input.request_id != row.try_get::<_, &str>(0).map_err(storage)?
                || input.session_id != row.try_get::<_, &str>(1).map_err(storage)?
                || input.at_ms != row.try_get::<_, i64>(2).map_err(storage)?
            {
                return Err(Error::Corrupt);
            }
            input.anchor_id = row.try_get(4).map_err(storage)?;
            input.source_epoch = row.try_get(6).map_err(storage)?;
            rows.push(input);
        }
        if complete {
            break;
        }
        tokio::task::yield_now().await;
    }
    Ok(NumericRead {
        watermark: *pins.last().ok_or(Error::Corrupt)?,
        progress: None,
        rows,
        pins: Some(pins),
    })
}
