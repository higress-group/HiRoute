//! Thin captured population first; only a returned page hydrates current content
//! and reason evidence. All request/model transitions use Observation's reducer.
use super::{
    numeric::AnalysisNumericRow,
    scope::{self, Scope},
};
use crate::observation_query::{PgObservationStore, decode, storage};
use deadpool_postgres::Transaction;
use hiroute_domain::*;
use hiroute_observation::query_v2::ProjectedAnalysisRoutingRow;
use std::collections::{BTreeMap, BTreeSet};

pub(super) async fn rows(
    tx: &Transaction<'_>,
    s: &Scope,
    numeric: Vec<AnalysisNumericRow>,
) -> Result<Vec<ProjectedAnalysisRoutingRow>, ObservationQueryError> {
    let members = scope::members(tx, s)
        .await?
        .into_iter()
        .map(|m| (m.id.clone(), m))
        .collect::<BTreeMap<_, _>>();
    let mut rows = Vec::with_capacity(numeric.len());
    for n in numeric {
        let member = members
            .get(&n.session_id)
            .ok_or(ObservationQueryError::Corrupt)?;
        let models = n
            .attempts
            .iter()
            .filter_map(|a| a.native_model.as_deref())
            .collect::<BTreeSet<_>>();
        let count = u32::try_from(models.len()).map_err(storage)?;
        let turn = n.turn;
        rows.push(ProjectedAnalysisRoutingRow {
            request: AnalysisRequestV1 {
                request: ObservedRequestSummary {
                    session_id: n.session_id,
                    request_id: n.request_id,
                    started_at_ms: n.at_ms,
                    outcome: n.outcome,
                    receipt_id: n.receipt_id,
                    run_id: None,
                    parent_context_ref: None,
                    native_turn_id: turn.as_ref().map(|t| t.agent_turn_id.clone()),
                    relation_conflicted: false,
                    routing_context: ObservationRoutingContextV1::unavailable(),
                    native_auxiliary: None,
                    attempted_model_count: count,
                    within_request_fallback: (count > 0).then_some(count > 1),
                    final_native_model: n.model.native_model.clone(),
                    between_turn_model_change: None,
                    previous_native_turn_id: None,
                    previous_turn_model: None,
                    turn_final_native_model: None,
                },
                model: n.model,
                finished_at_ms: n.finished_at_ms,
                content: vec![],
                content_partial: false,
                content_state: "not_observed".into(),
            },
            anchor: member.anchor.clone(),
            predecessor: member.predecessor.clone(),
            gap: member.gap.clone(),
            turn: turn.as_ref().map(|t| t.agent_turn_id.clone()),
            ordinal: turn.as_ref().map(|t| t.ordinal),
            epoch: turn.as_ref().map(|t| t.producer_epoch.clone()),
            turn_partial: turn.as_ref().is_none_or(|t| t.partial),
            turn_first_request: turn.as_ref().and_then(|t| t.first_request_id.clone()),
            turn_last_request: turn.as_ref().and_then(|t| t.last_request_id.clone()),
            terminal: n.terminal,
            credential_relay: n.credential_relay,
        });
    }
    rows.sort_by(|a, b| {
        a.request
            .request
            .started_at_ms
            .cmp(&b.request.request.started_at_ms)
            .then_with(|| {
                a.request
                    .request
                    .request_id
                    .cmp(&b.request.request.request_id)
            })
    });
    Ok(rows)
}

pub(super) async fn conversations(
    tx: &Transaction<'_>,
    s: &Scope,
    q: &ObservationAnalysisQueryV1,
) -> Result<Vec<AnalysisConversationV1>, ObservationQueryError> {
    let sql = "SELECT m.anchor_id,min(r.started_at_ms),max(r.started_at_ms),count(*),count(DISTINCT m.session_id),bool_or(m.gap IS NOT NULL) FROM observation_query_request r JOIN observation_query_legacy_session se ON se.workspace=r.workspace AND se.control_epoch=r.control_epoch AND se.session_id=r.session_id JOIN observation_analysis_member m ON m.workspace=r.workspace AND m.control_epoch=r.control_epoch AND m.scope_id=$3 AND m.session_id=r.session_id WHERE r.workspace=$1 AND r.control_epoch=$2 AND r.started_at_ms>=$4 AND r.started_at_ms<$5 AND r.id<=$6 AND ($7::text IS NULL OR r.plan_id=$7) AND ($8::text IS NULL OR se.agent_id=$8) AND ($9::text IS NULL OR r.request_id=$9) AND ($10::text IS NULL OR m.anchor_id=$10 OR m.anchor_id=(SELECT anchor_id FROM observation_analysis_member WHERE workspace=$1 AND control_epoch=$2 AND scope_id=$3 AND session_id=$10)) AND ($11::text IS NULL OR r.request_id=$11) GROUP BY m.anchor_id ORDER BY max(r.started_at_ms) DESC,m.anchor_id";
    let rows = tx
        .query(
            sql,
            &[
                &s.workspace,
                &s.epoch,
                &s.id,
                &s.range.effective_from_ms,
                &s.range.effective_to_ms,
                &s.source_watermark,
                &s.plan,
                &s.agent,
                &s.initial_request,
                &q.session_id,
                &q.request_id,
            ],
        )
        .await
        .map_err(storage)?;
    rows.into_iter()
        .map(|r| {
            Ok(AnalysisConversationV1 {
                analysis_session_id: r.get(0),
                members: vec![],
                member_count: u64::try_from(r.get::<_, i64>(4)).map_err(storage)?,
                members_partial: false,
                first_at_ms: r.get(1),
                last_at_ms: r.get(2),
                request_count: u64::try_from(r.get::<_, i64>(3)).map_err(storage)?,
                lineage_partial: r.get(5),
            })
        })
        .collect()
}
pub(super) async fn group_members(
    tx: &Transaction<'_>,
    s: &Scope,
    q: &ObservationAnalysisQueryV1,
    groups: &mut [AnalysisConversationV1],
) -> Result<(), ObservationQueryError> {
    if groups.is_empty() {
        return Ok(());
    }
    let anchors: Vec<&str> = groups
        .iter()
        .map(|g| g.analysis_session_id.as_str())
        .collect();
    let rows = tx
        .query(
            "SELECT m.anchor_id,m.session_id,m.predecessor,m.gap
             FROM observation_analysis_member m
             WHERE m.workspace=$1 AND m.control_epoch=$2 AND m.scope_id=$3
               AND m.anchor_id=ANY($4::text[])
               AND EXISTS(
                   SELECT 1 FROM observation_query_request r
                   JOIN observation_query_legacy_session se
                     ON se.workspace=r.workspace AND se.control_epoch=r.control_epoch AND se.session_id=r.session_id
                   WHERE r.workspace=m.workspace AND r.control_epoch=m.control_epoch AND r.session_id=m.session_id
                     AND r.started_at_ms>=$5 AND r.started_at_ms<$6 AND r.id<=$7
                     AND ($8::text IS NULL OR r.plan_id=$8)
                     AND ($9::text IS NULL OR se.agent_id=$9)
                     AND ($10::text IS NULL OR r.request_id=$10)
                     AND ($11::text IS NULL OR r.request_id=$11)
               )
             ORDER BY m.anchor_id, m.session_id",
            &[
                &s.workspace,
                &s.epoch,
                &s.id,
                &anchors,
                &s.range.effective_from_ms,
                &s.range.effective_to_ms,
                &s.source_watermark,
                &s.plan,
                &s.agent,
                &s.initial_request,
                &q.request_id,
            ],
        )
        .await
        .map_err(storage)?;
    let mut by_anchor: BTreeMap<String, Vec<AnalysisMemberV1>> = BTreeMap::new();
    for r in rows {
        by_anchor
            .entry(r.get::<_, String>(0))
            .or_default()
            .push(AnalysisMemberV1 {
                session_id: r.get(1),
                predecessor_session_id: r.get(2),
                gap_before: r.get(3),
            });
    }
    let mut remaining = 512usize;
    for g in groups {
        let limit = remaining.min(usize::try_from(g.member_count).map_err(storage)?);
        let mut members = by_anchor
            .remove(&g.analysis_session_id)
            .unwrap_or_default();
        members.truncate(limit);
        remaining -= members.len();
        g.members_partial = (members.len() as u64) < g.member_count;
        g.members = members;
    }
    Ok(())
}
pub(super) async fn contexts(
    tx: &Transaction<'_>,
    reader: &ObservationReaderContext,
    epoch: &str,
    rows: &mut [AnalysisRequestV1],
) -> Result<(), ObservationQueryError> {
    if rows.is_empty() {
        return Ok(());
    }
    let ids: Vec<&str> = rows.iter().map(|r| r.request.request_id.as_str()).collect();
    let fetched = tx
        .query(
            "SELECT k.id, f.safe_fact
             FROM unnest($3::text[]) AS k(id)
             CROSS JOIN LATERAL (
                 SELECT safe_fact FROM observation_query_fact
                 WHERE workspace=$1 AND control_epoch=$2 AND request_id=k.id
                 ORDER BY id LIMIT 1
             ) f",
            &[&reader.workspace().as_str(), &epoch, &ids],
        )
        .await
        .map_err(storage)?;
    let mut by_id: BTreeMap<String, String> = BTreeMap::new();
    for row in fetched {
        by_id.insert(row.get(0), row.get(1));
    }
    for r in rows {
        r.request.routing_context = by_id
            .get(&r.request.request_id)
            .and_then(|body| decode::<ObservationSafeFactV2>(body).ok())
            .and_then(|f| f.routing_context)
            .filter(|c| c.valid())
            .unwrap_or_else(ObservationRoutingContextV1::unavailable);
    }
    Ok(())
}
pub(super) async fn content(
    tx: &Transaction<'_>,
    store: &PgObservationStore,
    reader: &ObservationReaderContext,
    rows: &mut [AnalysisRequestV1],
    now: i64,
) -> Result<(), ObservationQueryError> {
    if rows.is_empty() {
        return Ok(());
    }
    let ids: Vec<&str> = rows.iter().map(|r| r.request.request_id.as_str()).collect();
    let visible = crate::observation_query::capture_storage::visible_content_sql("r", "c", "$4");
    let catalog_rows = tx
        .query(
            &format!(
                "SELECT request_id, catalog FROM (
                     SELECT c.request_id, c.catalog,
                            ROW_NUMBER() OVER (PARTITION BY c.request_id ORDER BY c.id) AS rn
                     FROM observation_query_content c
                     JOIN observation_query_request r USING(workspace,control_epoch,request_id)
                     WHERE c.workspace=$1 AND c.control_epoch=$2 AND c.request_id=ANY($3::text[])
                       AND {visible} AND c.catalog IS NOT NULL
                       AND c.catalog::jsonb->>'kind' NOT IN('provider_state','reasoning_delta','reasoning_finished')
                 ) ranked WHERE rn <= 17 ORDER BY request_id, rn"
            ),
            &[&reader.workspace().as_str(), &store.epoch, &ids, &now],
        )
        .await
        .map_err(storage)?;
    let mut parts_by_id: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for row in catalog_rows {
        parts_by_id
            .entry(row.get::<_, String>(0))
            .or_default()
            .push(row.get::<_, String>(1));
    }
    let deleted_rows = tx
        .query(
            "SELECT request_id FROM observation_query_tombstone WHERE workspace=$1 AND control_epoch=$2 AND request_id=ANY($3::text[])",
            &[&reader.workspace().as_str(), &store.epoch, &ids],
        )
        .await
        .map_err(storage)?;
    let deleted_ids: BTreeSet<String> = deleted_rows
        .into_iter()
        .map(|row| row.get::<_, String>(0))
        .collect();
    let mut remaining = 128 * 1024usize;
    for r in rows {
        reader.check(now, true, false)?;
        let parts = parts_by_id
            .remove(&r.request.request_id)
            .unwrap_or_default();
        let deleted = deleted_ids.contains(&r.request.request_id);
        r.content_partial = parts.len() > 16;
        r.content_state = if deleted {
            "deleted"
        } else if parts.is_empty() {
            "not_observed"
        } else if r.content_partial {
            "partial"
        } else {
            "complete"
        }
        .into();
        if parts.is_empty() {
            r.content_partial = true;
        }
        for catalog in parts.into_iter().take(16) {
            let p: ObservationCatalogEntryV2 = decode(&catalog)?;
            let mut c = AnalysisContentV1 {
                content_id: p.content_id,
                message_occurrence_id: p.message_occurrence_id,
                direction: p.direction,
                kind: p.kind,
                media_type: p.media_type,
                text: None,
                next_cursor: None,
                completeness: p.state,
            };
            if remaining >= 128 * 1024 && c.completeness == "complete" {
                let q = ObservationContentQueryV2 {
                    request_id: LogicalRequestId::parse(&r.request.request_id).map_err(storage)?,
                    content_id: c.content_id.clone(),
                    cursor: None,
                    anchor_offset: None,
                };
                match crate::observation_query::content::page(
                    tx,
                    reader,
                    &q,
                    &store.epoch,
                    &store.authority,
                    now,
                )
                .await
                {
                    Ok((page, _)) => {
                        let text = page.chunks.into_iter().map(|p| p.text).collect::<String>();
                        remaining = remaining.saturating_sub(text.len());
                        if serde_json::to_vec(&text).map_err(storage)?.len() <= 256 * 1024 {
                            c.text = Some(text);
                        } else {
                            c.completeness = "reference_only".into();
                            r.content_partial = true;
                            r.content_state = "partial".into();
                        }
                        c.next_cursor = page.next_cursor;
                        if c.next_cursor.is_some() {
                            r.content_partial = true;
                            c.completeness = "partial".into();
                            r.content_state = "partial".into();
                        }
                    }
                    Err(ObservationQueryError::Unavailable) => {
                        c.completeness = "unavailable".into();
                        r.content_partial = true;
                    }
                    Err(e) => return Err(e),
                }
            } else {
                r.content_partial = true;
                if c.completeness == "complete" {
                    c.completeness = "reference_only".into();
                    r.content_state = "partial".into();
                }
            }
            r.content.push(c);
        }
    }
    Ok(())
}
pub(super) fn paginate<T: Clone>(
    store: &PgObservationStore,
    s: &Scope,
    q: &ObservationAnalysisQueryV1,
    values: &[T],
    offset: u64,
) -> Result<(Vec<T>, Option<String>), ObservationQueryError> {
    let start = usize::try_from(offset).map_err(storage)?.min(values.len());
    let end = (start + usize::from(q.limit)).min(values.len());
    Ok((
        values[start..end].to_vec(),
        if end < values.len() {
            Some(scope::next(store, s, q, end as u64)?)
        } else {
            None
        },
    ))
}
