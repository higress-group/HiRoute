//! Current routing metadata for the captured members. Routing needs earlier
//! endpoints even when an exact-request filter narrows the final transitions.
use super::{AnalysisNumericRow, Error, NumericRead, Scope, decode, storage, write};
use deadpool_postgres::Transaction;
use hiroute_domain::{AnalysisViewV1, ObservationAnalysisQueryV1, ObservationReaderContext};

pub(super) fn metadata(mut row: AnalysisNumericRow) -> AnalysisNumericRow {
    row.recorded.clear();
    for attempt in &mut row.attempts {
        attempt.pricing = None;
        attempt.usage = Default::default();
    }
    row
}

pub(super) async fn read(
    tx: &Transaction<'_>,
    reader: &ObservationReaderContext,
    scope: &Scope,
    q: &ObservationAnalysisQueryV1,
    now: i64,
) -> Result<NumericRead, Error> {
    if scope.recovery.is_some() {
        return super::recovered_live::read(tx, reader, scope, q, now).await;
    }
    let routing = matches!(q.view, AnalysisViewV1::Routing | AnalysisViewV1::Switches);
    let from = if routing {
        scope
            .expires_ms
            .saturating_sub(hiroute_observation::managed_text::RETENTION_MS)
            .saturating_add(1)
            .max(0)
    } else {
        scope.range.effective_from_ms
    };
    let (base_request, request) = if routing {
        (None, None)
    } else {
        (scope.initial_request.as_deref(), q.request_id.as_deref())
    };
    // Unreconciled requests still have authoritative committed inputs. Fetch
    // only these requests' carriers. A clean row needs no billing/fact payload.
    let sql = format!(
        "SELECT r.request_id,r.session_id,r.turn_id,r.started_at_ms,r.finished_at_ms,
          r.plan_id,s.agent_id,r.traffic_kind,r.accepted_ordinal,r.native_model,
          CASE WHEN v.metadata IS NULL THEN r.valuation END,
          CASE WHEN v.metadata IS NULL THEN r.billing END,
          CASE WHEN v.metadata IS NULL THEN {facts} END,
          CASE WHEN v.metadata IS NULL THEN t.state END,r.outcome,r.receipt_id,m.anchor_id,v.metadata
         FROM observation_analysis_member m JOIN observation_query_request r USING(workspace,control_epoch,session_id)
         JOIN observation_query_legacy_session s ON (s.workspace,s.control_epoch,s.session_id)=(r.workspace,r.control_epoch,r.session_id)
         LEFT JOIN observation_query_numeric_dirty d ON (d.workspace,d.control_epoch,d.request_id)=(r.workspace,r.control_epoch,r.request_id)
         LEFT JOIN observation_query_numeric_version v ON d.request_id IS NULL AND v.superseded_at IS NULL
           AND (v.workspace,v.control_epoch,v.request_id)=(r.workspace,r.control_epoch,r.request_id)
         LEFT JOIN observation_query_turn_member t ON (t.workspace,t.control_epoch,t.request_id)=(r.workspace,r.control_epoch,r.request_id)
         WHERE m.workspace=$1 AND m.control_epoch=$2 AND m.scope_id=$3
           AND r.started_at_ms >= $4 AND r.started_at_ms < $5 AND r.id <= $6
           AND ($7::text IS NULL OR r.plan_id=$7) AND ($8::text IS NULL OR s.agent_id=$8)
           AND ($9::text IS NULL OR r.request_id=$9) AND ($10::text IS NULL OR r.request_id=$10)
           AND ($11::text IS NULL OR m.anchor_id=$11 OR m.anchor_id=(SELECT sibling.anchor_id
             FROM observation_analysis_member sibling WHERE sibling.workspace=$1 AND sibling.control_epoch=$2
             AND sibling.scope_id=$3 AND sibling.session_id=$11))
         ORDER BY r.started_at_ms,r.request_id",facts=write::MODEL_FACTS);
    let portal = tx
        .bind(
            &sql,
            &[
                &scope.workspace,
                &scope.epoch,
                &scope.id,
                &from,
                &scope.range.effective_to_ms,
                &scope.source_watermark,
                &scope.plan,
                &scope.agent,
                &base_request,
                &request,
                &q.session_id,
            ],
        )
        .await
        .map_err(storage)?;
    let mut rows = Vec::new();
    loop {
        reader.check(now, q.view.content(), q.query.is_some())?;
        let batch = tx.query_portal(&portal, 256).await.map_err(storage)?;
        let complete = batch.len() < 256;
        for row in batch {
            let mut input: AnalysisNumericRow =
                match row.try_get::<_, Option<&str>>(17).map_err(storage)? {
                    Some(body) => decode(body)?,
                    None => metadata(write::project(&scope.workspace, &row)?),
                };
            if input.request_id != row.try_get::<_, &str>(0).map_err(storage)?
                || input.session_id != row.try_get::<_, &str>(1).map_err(storage)?
                || input.at_ms != row.try_get::<_, i64>(3).map_err(storage)?
            {
                return Err(Error::Corrupt);
            }
            input.anchor_id = row.try_get(16).map_err(storage)?;
            rows.push(input);
        }
        if complete {
            break;
        }
        tokio::task::yield_now().await;
    }
    // Non-monetary reads do not acquire a numeric lease.
    Ok(NumericRead {
        pins: None,
        watermark: scope.e.unwrap_or(0),
        progress: None,
        rows,
    })
}
