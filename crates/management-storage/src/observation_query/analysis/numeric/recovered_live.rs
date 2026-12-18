//! Read routing metadata from each captured source namespace, never its owner lease namespace.
use super::{AnalysisNumericRow, Error, NumericRead, Scope, decode, live, storage, write};
use crate::observation_query::{analysis::recovery, recovery::ListParameters};
use deadpool_postgres::Transaction;
use hiroute_domain::{AnalysisViewV1, ObservationAnalysisQueryV1, ObservationReaderContext};

pub(super) async fn read(
    tx: &Transaction<'_>,
    reader: &ObservationReaderContext,
    scope: &Scope,
    q: &ObservationAnalysisQueryV1,
    now: i64,
) -> Result<NumericRead, Error> {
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
    let (prefix, requests, predicate) = recovery::request_population(
        tx,
        scope,
        from,
        scope.range.effective_to_ms,
        ListParameters {
            epochs: "$12",
            from: "$4",
            to: "$5",
            watermark: "$6",
        },
    )
    .await?;
    let sql = format!(
        "{} {} live_sources AS (SELECT r.request_id,r.session_id,r.turn_id,r.started_at_ms,r.finished_at_ms,r.plan_id,se.agent_id,r.traffic_kind,r.accepted_ordinal,r.native_model,CASE WHEN v.metadata IS NULL THEN r.valuation END,CASE WHEN v.metadata IS NULL THEN r.billing END,CASE WHEN v.metadata IS NULL THEN {facts} END,CASE WHEN v.metadata IS NULL THEN t.state END,r.outcome,r.receipt_id,m.anchor_id,v.metadata,r.control_epoch FROM analysis_members m JOIN {} r ON r.workspace=m.workspace AND r.control_epoch=m.source_epoch AND r.session_id=m.session_id JOIN observation_query_legacy_session se ON se.workspace=r.workspace AND se.control_epoch=r.control_epoch AND se.session_id=r.session_id LEFT JOIN observation_query_numeric_dirty d ON (d.workspace,d.control_epoch,d.request_id)=(r.workspace,r.control_epoch,r.request_id) LEFT JOIN observation_query_numeric_version v ON d.request_id IS NULL AND v.superseded_at IS NULL AND (v.workspace,v.control_epoch,v.request_id)=(r.workspace,r.control_epoch,r.request_id) LEFT JOIN observation_query_turn_member t ON (t.workspace,t.control_epoch,t.request_id)=(r.workspace,r.control_epoch,r.request_id) WHERE m.workspace=$1 AND m.control_epoch=$2 AND m.scope_id=$3 AND {} AND r.started_at_ms>=$4 AND r.started_at_ms<$5 AND r.id<=$6 AND ($7::text IS NULL OR r.plan_id=$7) AND ($8::text IS NULL OR se.agent_id=$8) AND ($9::text IS NULL OR r.request_id=$9) AND ($10::text IS NULL OR r.request_id=$10) AND ($11::text IS NULL OR m.anchor_id=$11 OR m.anchor_id=(SELECT sibling.anchor_id FROM analysis_members sibling WHERE sibling.session_id=$11))) SELECT * FROM live_sources ORDER BY started_at_ms,request_id",
        prefix,
        recovery::member_prefix(),
        requests,
        predicate,
        facts = write::MODEL_FACTS
    );
    let epochs = recovery::epochs(scope);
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
                &epochs,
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
                    None => live::metadata(write::project(&scope.workspace, &row)?),
                };
            if input.request_id != row.try_get::<_, &str>(0).map_err(storage)?
                || input.session_id != row.try_get::<_, &str>(1).map_err(storage)?
                || input.at_ms != row.try_get::<_, i64>(3).map_err(storage)?
            {
                return Err(Error::Corrupt);
            }
            input.anchor_id = row.try_get(16).map_err(storage)?;
            input.source_epoch = row.try_get(18).map_err(storage)?;
            rows.push(input);
        }
        if complete {
            break;
        }
        tokio::task::yield_now().await;
    }
    Ok(NumericRead {
        pins: None,
        watermark: scope.e.unwrap_or(0),
        progress: None,
        rows,
    })
}
