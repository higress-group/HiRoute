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
    let members = if s.recovery.is_some() {
        super::recovery::members(tx, s).await?
    } else {
        scope::members(tx, s)
            .await?
            .into_iter()
            .map(|member| super::recovery::EpochMember {
                epoch: s.epoch.clone(),
                member,
            })
            .collect()
    };
    let members = members
        .into_iter()
        .map(|m| ((m.epoch, m.member.id.clone()), m.member))
        .collect::<BTreeMap<_, _>>();
    let mut rows = Vec::with_capacity(numeric.len());
    for n in numeric {
        let source_epoch = if n.source_epoch.is_empty() {
            &s.epoch
        } else {
            &n.source_epoch
        };
        let member = members
            .get(&(source_epoch.clone(), n.session_id.clone()))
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
    if s.recovery.is_some() {
        return super::recovery::conversations(tx, s, q).await;
    }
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
    if s.recovery.is_some() {
        return super::recovery::group_members(tx, s, q, groups).await;
    }
    let mut remaining = 512usize;
    for g in groups {
        let limit = remaining.min(usize::try_from(g.member_count).map_err(storage)?);
        let rows=tx.query("SELECT m.session_id,m.predecessor,m.gap FROM observation_analysis_member m WHERE m.workspace=$1 AND m.control_epoch=$2 AND m.scope_id=$3 AND m.anchor_id=$4 AND EXISTS(SELECT 1 FROM observation_query_request r JOIN observation_query_legacy_session se ON se.workspace=r.workspace AND se.control_epoch=r.control_epoch AND se.session_id=r.session_id WHERE r.workspace=m.workspace AND r.control_epoch=m.control_epoch AND r.session_id=m.session_id AND r.started_at_ms>=$5 AND r.started_at_ms<$6 AND r.id<=$7 AND ($8::text IS NULL OR r.plan_id=$8) AND ($9::text IS NULL OR se.agent_id=$9) AND ($10::text IS NULL OR r.request_id=$10) AND ($11::text IS NULL OR r.request_id=$11)) ORDER BY m.session_id LIMIT $12",&[&s.workspace,&s.epoch,&s.id,&g.analysis_session_id,&s.range.effective_from_ms,&s.range.effective_to_ms,&s.source_watermark,&s.plan,&s.agent,&s.initial_request,&q.request_id,&(limit as i64)]).await.map_err(storage)?;
        g.members = rows
            .into_iter()
            .map(|r| AnalysisMemberV1 {
                session_id: r.get(0),
                predecessor_session_id: r.get(1),
                gap_before: r.get(2),
            })
            .collect();
        remaining -= g.members.len();
        g.members_partial = (g.members.len() as u64) < g.member_count;
    }
    Ok(())
}
pub(super) async fn contexts(
    tx: &Transaction<'_>,
    reader: &ObservationReaderContext,
    epoch: &str,
    rows: &mut [AnalysisRequestV1],
) -> Result<(), ObservationQueryError> {
    for r in rows {
        let body=tx.query_opt("SELECT safe_fact FROM observation_query_fact WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 ORDER BY id LIMIT 1",&[&reader.workspace().as_str(),&epoch,&r.request.request_id]).await.map_err(storage)?;
        r.request.routing_context = body
            .and_then(|r| decode::<ObservationSafeFactV2>(&r.get::<_, String>(0)).ok())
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
    let mut remaining = 128 * 1024usize;
    for r in rows {
        reader.check(now, true, false)?;
        let parts=tx.query("SELECT c.catalog FROM observation_query_content c WHERE c.workspace=$1 AND c.control_epoch=$2 AND c.request_id=$3 AND c.expires_at_ms>$4 AND c.catalog IS NOT NULL AND c.catalog::jsonb->>'kind' NOT IN('provider_state','reasoning_delta','reasoning_finished') ORDER BY c.id LIMIT 17",&[&reader.workspace().as_str(),&store.epoch,&r.request.request_id,&now]).await.map_err(storage)?;
        let deleted:bool=tx.query_one("SELECT EXISTS(SELECT 1 FROM observation_query_tombstone WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3)",&[&reader.workspace().as_str(),&store.epoch,&r.request.request_id]).await.map_err(storage)?.get(0);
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
        for row in parts.into_iter().take(16) {
            let p: ObservationCatalogEntryV2 = decode(&row.get::<_, String>(0))?;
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
