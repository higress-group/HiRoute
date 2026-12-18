//! One original deadline spans native admission, E/P capture, thin views and
//! current evidence hydration. No Local database is opened by this adapter.
use super::{cost, native, numeric, prices, reasons, recovery, scope, views};
use crate::{
    PgPool,
    observation_query::{PgObservationStore, read_deadline, storage},
};
use hiroute_domain::*;
use std::collections::BTreeSet;

fn validate(
    reader: &ObservationReaderContext,
    q: &ObservationAnalysisQueryV1,
    now: i64,
) -> Result<(), ObservationQueryError> {
    reader.check(now, q.view.content(), q.query.is_some())?;
    if reader.allowed_runs().is_some() {
        return Err(ObservationQueryError::Unauthorized);
    }
    if q.limit == 0
        || q.limit > 200
        || [
            &q.session_id,
            &q.request_id,
            &q.plan_id,
            &q.agent_id,
            &q.currency,
            &q.reference_binding_id,
        ]
        .into_iter()
        .flatten()
        .any(|v| v.is_empty() || v.len() > 256 || v.chars().any(char::is_control))
        || q.query.as_ref().is_some_and(|k| {
            k.trim().is_empty()
                || k.chars().count() > 256
                || q.view != AnalysisViewV1::Conversations
        })
    {
        return Err(ObservationQueryError::InvalidQuery);
    }
    Ok(())
}
impl PgObservationStore {
    pub(crate) fn analysis_read(
        &self,
        reader: &ObservationReaderContext,
        q: &ObservationAnalysisQueryV1,
        range: Option<&AnalysisTimeRangeV1>,
        capture: Option<&AnalysisPricesV1>,
        now: i64,
    ) -> Result<ObservationAnalysisPageV1, ObservationQueryError> {
        validate(reader, q, now)?;
        if q.analysis_scope.is_none() && q.cursor.is_none() && range.is_none() {
            return Err(ObservationQueryError::InvalidQuery);
        }
        let deadline = read_deadline(reader).ok_or(ObservationQueryError::ReadTimeout)?;
        let reader = reader.clone().with_query_deadline(deadline);
        let q = q.clone();
        let range = range.cloned();
        let capture = capture.cloned();
        let store = self.clone();
        self.bridge.run(Some(deadline), move |pool| async move {
            let result = once(
                &pool,
                &store,
                &reader,
                &q,
                range.as_ref(),
                capture.as_ref(),
                now,
                false,
            )
            .await;
            // A deferred first E pin can race a namespace writer under snapshot
            // isolation. Retry the same known scope once after locking first;
            // the caller's absolute deadline and pinned state are unchanged.
            if result
                .as_ref()
                .is_err_and(|e| *e == ObservationQueryError::Unavailable)
                && q.view.monetary()
                && (q.analysis_scope.is_some() || q.cursor.is_some())
                && capture.is_none()
            {
                once(&pool, &store, &reader, &q, range.as_ref(), None, now, true).await
            } else {
                result
            }
        })
    }
}
#[allow(clippy::too_many_arguments)] // One admitted request, with a single retry policy and original deadline.
async fn once(
    pool: &PgPool,
    store: &PgObservationStore,
    reader: &ObservationReaderContext,
    q: &ObservationAnalysisQueryV1,
    range: Option<&AnalysisTimeRangeV1>,
    capture: Option<&AnalysisPricesV1>,
    now: i64,
    force_lock: bool,
) -> Result<ObservationAnalysisPageV1, ObservationQueryError> {
    reader.check(now, q.view.content(), q.query.is_some())?;
    let initial = q.analysis_scope.is_none() && q.cursor.is_none();
    let writer = initial || capture.is_some() || force_lock;
    let mut db = pool.get().await.map_err(storage)?;
    let tx = db
        .build_transaction()
        .isolation_level(if writer {
            tokio_postgres::IsolationLevel::ReadCommitted
        } else {
            tokio_postgres::IsolationLevel::RepeatableRead
        })
        .start()
        .await
        .map_err(storage)?;
    let admitted = recovery::capture(&tx, store, reader).await?;
    let locks = if writer {
        tx.batch_execute("SET LOCAL synchronous_commit=on")
            .await
            .map_err(storage)?;
        let locks = recovery::lock_lineage(&tx, reader.workspace().as_str(), &admitted).await?;
        let pg: &tokio_postgres::Transaction<'_> = &tx;
        admitted.check(pg).await?;
        Some(locks)
    } else {
        None
    };
    super::check_native_ready(&tx, reader.workspace().as_str(), &store.epoch).await?;
    let (mut s, offset) = if initial {
        let mut range = range.ok_or(ObservationQueryError::InvalidQuery)?.clone();
        let expiry = now
            .checked_add(scope::LIFETIME_MS)
            .ok_or(ObservationQueryError::InvalidQuery)?;
        let stable = expiry
            .saturating_sub(hiroute_observation::managed_text::RETENTION_MS)
            .saturating_add(1);
        range.effective_from_ms = range
            .requested_from_ms
            .max(stable)
            .min(range.effective_to_ms);
        let population = if admitted.recovered() {
            recovery::resolve(&tx, store, reader, &admitted, q, &range, stable).await?
        } else {
            let rows=tx.query("SELECT DISTINCT r.session_id FROM observation_query_request r JOIN observation_query_legacy_session s ON s.workspace=r.workspace AND s.control_epoch=r.control_epoch AND s.session_id=r.session_id WHERE r.workspace=$1 AND r.control_epoch=$2 AND r.started_at_ms>=$3 AND r.started_at_ms<$4 AND ($5::text IS NULL OR r.plan_id=$5) AND ($6::text IS NULL OR s.agent_id=$6) AND ($7::text IS NULL OR r.request_id=$7)",&[&reader.workspace().as_str(),&store.epoch,&range.effective_from_ms,&range.effective_to_ms,&q.plan_id,&q.agent_id,&q.request_id]).await.map_err(storage)?;
            let mut physical = rows
                .into_iter()
                .map(|r| r.get::<_, String>(0))
                .collect::<BTreeSet<_>>();
            if let Some(session) = &q.session_id {
                let known:bool=tx.query_one("SELECT EXISTS(SELECT 1 FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3 AND started_at_ms>=$4)",&[&reader.workspace().as_str(),&store.epoch,&session,&stable]).await.map_err(storage)?.get(0);
                if known {
                    physical.insert(session.clone());
                }
            }
            native::resolve(
                &tx,
                reader,
                &store.epoch,
                &physical,
                stable,
                q.session_id.as_deref(),
                None,
                false,
            )
            .await?
        };
        (
            scope::create(&tx, store, reader, q, range, population, now).await?,
            0,
        )
    } else {
        scope::load(&tx, store, reader, q, now).await?
    };
    if recovery::epochs(&s) != admitted.epochs {
        return Err(ObservationQueryError::StalePreview);
    }
    if s.recovery.is_some() {
        scope::check_live(&tx, &s).await?;
    }
    native::check_live(&tx, &s, now).await?;
    let original_scope = scope::digest(&s)?;
    let mut page = ObservationAnalysisPageV1 {
        analysis_scope: Some(scope::token(store, &s)?),
        time: Some(s.range.clone()),
        expires_at_ms: Some(s.expires_ms),
        relation_watermark: Some(s.r),
        numeric_watermark: s.e,
        price_capture_ref: s.p.clone(),
        basis: s.basis,
        ..Default::default()
    };
    let mut complete_view = true;
    if q.view.monetary() {
        if s.basis.is_none() {
            s.basis = Some(
                q.basis
                    .unwrap_or(if q.view == AnalysisViewV1::SavingsSummary {
                        AnalysisCostBasisV1::ApiEquivalent
                    } else {
                        AnalysisCostBasisV1::Recorded
                    }),
            );
        }
        if s.currency.is_none() {
            s.currency = q.currency.clone();
        }
        if s.valuation_kind.is_none() {
            s.valuation_kind = q.valuation_kind;
        }
        if s.reference.is_none() {
            s.reference = q.reference_binding_id.clone();
        }
        page.basis = s.basis;
        let values =
            numeric::read_with_locks(&tx, reader, &store.epoch, &s, q, now, locks.as_ref()).await?;
        if let Some(progress) = values.progress {
            page.status = AnalysisStatusV1::Pending;
            page.progress = Some(progress);
            complete_view = false;
        } else {
            scope::pin_numeric(&mut s, values.watermark);
            if let Some(pins) = values.pins {
                s.recovery
                    .as_mut()
                    .ok_or(ObservationQueryError::Corrupt)?
                    .numeric = Some(pins);
            }
            page.numeric_watermark = s.e;
            if s.basis == Some(AnalysisCostBasisV1::ApiEquivalent) && s.p.is_none() {
                if let Some(capture) = capture {
                    prices::capture(&tx, &mut s, capture).await?;
                    if s.reference.is_none() {
                        s.reference = capture.reference_binding_id.clone();
                    }
                } else {
                    page.status = AnalysisStatusV1::ChoicesRequired;
                    page.price_capture_request = Some(AnalysisPriceCaptureRequestV1 {
                        currency: s.currency.clone(),
                        plan_id: s.plan.clone(),
                        reference_binding_id: s.reference.clone(),
                    });
                    complete_view = false;
                }
            }
            if complete_view {
                let captured = prices::load(&tx, &s).await?;
                let report = cost::evaluate(&s, q, captured.as_ref(), values.rows, reader, now)?;
                (page.costs, page.next_cursor) =
                    views::paginate(store, &s, q, &report.rows, offset)?;
                page.savings = report.savings;
                page.choices = report.choices;
                if !page.choices.is_empty() {
                    page.status = AnalysisStatusV1::ChoicesRequired;
                }
                page.price_capture_ref = s.p.clone();
            }
        }
    } else {
        match q.view {
            AnalysisViewV1::Conversations => {
                let values = views::conversations(&tx, &s, q).await?;
                (page.conversations, page.next_cursor) =
                    views::paginate(store, &s, q, &values, offset)?;
                views::group_members(&tx, &s, q, &mut page.conversations).await?;
            }
            AnalysisViewV1::Conversation => {
                let values =
                    numeric::read_with_locks(&tx, reader, &store.epoch, &s, q, now, locks.as_ref())
                        .await?;
                let rows = views::rows(&tx, &s, values.rows).await?;
                let values = rows
                    .into_iter()
                    .filter(|r| {
                        q.request_id
                            .as_ref()
                            .is_none_or(|id| id == &r.request.request.request_id)
                    })
                    .map(|r| r.request)
                    .collect::<Vec<_>>();
                (page.requests, page.next_cursor) = views::paginate(store, &s, q, &values, offset)?;
                if s.recovery.is_some() {
                    recovery::contexts(&tx, reader, &s, &mut page.requests).await?;
                } else {
                    views::contexts(&tx, reader, &store.epoch, &mut page.requests).await?;
                }
            }
            AnalysisViewV1::Routing | AnalysisViewV1::Switches => {
                let values =
                    numeric::read_with_locks(&tx, reader, &store.epoch, &s, q, now, locks.as_ref())
                        .await?;
                let transitions = if s.recovery.is_some() {
                    recovery::transitions(&tx, &s, values.rows).await?
                } else {
                    let rows = views::rows(&tx, &s, values.rows).await?;
                    hiroute_observation::query_v2::project_analysis_transitions(&rows)
                };
                let transitions = transitions
                    .into_iter()
                    .filter(|t| {
                        t.at_ms >= s.range.effective_from_ms
                            && t.at_ms < s.range.effective_to_ms
                            && s.initial_request
                                .as_ref()
                                .is_none_or(|id| id == &t.request_id)
                    })
                    .collect::<Vec<_>>();
                for t in &transitions {
                    let key = serde_json::to_value(t.kind)
                        .map_err(storage)?
                        .as_str()
                        .ok_or(ObservationQueryError::Corrupt)?
                        .to_owned();
                    *page.transition_counts.entry(key).or_default() += 1;
                }
                let values = transitions
                    .into_iter()
                    .filter(|t| q.request_id.as_ref().is_none_or(|id| id == &t.request_id))
                    .filter(|t| {
                        q.view != AnalysisViewV1::Switches
                            || matches!(
                                t.kind,
                                AnalysisTransitionKindV1::BetweenTurnChange
                                    | AnalysisTransitionKindV1::WithinRequestFallback
                                    | AnalysisTransitionKindV1::CredentialRelay
                                    | AnalysisTransitionKindV1::ReasoningChange
                                    | AnalysisTransitionKindV1::ContinuationBoundary
                            )
                    })
                    .collect::<Vec<_>>();
                (page.transitions, page.next_cursor) =
                    views::paginate(store, &s, q, &values, offset)?;
                if s.recovery.is_some() {
                    recovery::reasons(
                        &tx,
                        store,
                        reader,
                        &s,
                        &mut page.transitions,
                        q.include_decision_failure,
                        now,
                    )
                    .await?;
                } else {
                    reasons::hydrate(
                        &tx,
                        reader,
                        &store.epoch,
                        &mut page.transitions,
                        q.include_decision_failure,
                        now,
                    )
                    .await?;
                }
                if page.transitions.iter().any(|t| t.reason.is_none()) {
                    page.gaps.push("recorded_reason_unavailable".into());
                    page.status = AnalysisStatusV1::Partial;
                }
                if page
                    .transitions
                    .iter()
                    .any(|t| t.completeness != "complete")
                {
                    page.gaps.push("routing_evidence_partial".into());
                    page.status = AnalysisStatusV1::Partial;
                }
            }
            AnalysisViewV1::CostRanking | AnalysisViewV1::SavingsSummary => {
                return Err(ObservationQueryError::Corrupt);
            }
        }
    }
    if scope::digest(&s)? != original_scope {
        tx.batch_execute("SET LOCAL synchronous_commit=on")
            .await
            .map_err(storage)?;
        scope::save(&tx, &mut s).await?;
    }
    tx.commit().await.map_err(storage)?;
    if complete_view {
        if q.view.content() {
            let tx = db
                .build_transaction()
                .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
                .read_only(true)
                .start()
                .await
                .map_err(storage)?;
            if s.recovery.is_some() {
                recovery::content(&tx, store, reader, &s, &mut page.requests, now).await?;
            } else {
                views::content(&tx, store, reader, &mut page.requests, now).await?;
            }
            tx.commit().await.map_err(storage)?;
        }
        finish_page(store, &s, q, &mut page, offset)?;
    }
    // Scope-source leases and native proof leases are independent. The fresh
    // visibility point additionally fences sensitive page data under deletion.
    let live = db
        .build_transaction()
        .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
        .await
        .map_err(storage)?;
    super::check_native_ready(&live, &s.workspace, &s.epoch).await?;
    scope::check_live(&live, &s).await?;
    native::check_live(&live, &s, now).await?;
    live.commit().await.map_err(storage)?;
    admitted.check(&**db).await?;
    reader.check(now, q.view.content(), q.query.is_some())?;
    Ok(page)
}
fn frame_prefix<T: serde::Serialize>(values: &[T]) -> Result<usize, ObservationQueryError> {
    let mut bytes = 32 * 1024;
    for (index, value) in values.iter().enumerate() {
        bytes += serde_json::to_vec(value).map_err(storage)?.len() + 1;
        if bytes > 768 * 1024 {
            return if index == 0 {
                Err(ObservationQueryError::Unavailable)
            } else {
                Ok(index)
            };
        }
    }
    Ok(values.len())
}
fn finish_page(
    store: &PgObservationStore,
    s: &scope::Scope,
    q: &ObservationAnalysisQueryV1,
    page: &mut ObservationAnalysisPageV1,
    offset: u64,
) -> Result<(), ObservationQueryError> {
    if s.range.effective_from_ms == s.range.effective_to_ms {
        page.gaps.push("no_retained_stable_interval".into());
        page.status = AnalysisStatusV1::Partial;
    }
    if s.range.clipped_for_retention {
        page.gaps.push("retention_prefix_clipped".into());
        if page.status == AnalysisStatusV1::Ready {
            page.status = AnalysisStatusV1::Partial;
        }
    }
    if s.index_partial {
        page.gaps.push("index_unavailable".into());
        if page.status == AnalysisStatusV1::Ready {
            page.status = AnalysisStatusV1::Partial;
        }
    }
    let returned = match q.view {
        AnalysisViewV1::Conversation => Some(frame_prefix(&page.requests)?),
        AnalysisViewV1::Routing | AnalysisViewV1::Switches => {
            Some(frame_prefix(&page.transitions)?)
        }
        _ => None,
    };
    if let Some(returned) = returned {
        let previous = if q.view == AnalysisViewV1::Conversation {
            page.requests.len()
        } else {
            page.transitions.len()
        };
        if returned < previous {
            page.requests.truncate(returned);
            page.transitions.truncate(returned);
            page.next_cursor = Some(scope::next(store, s, q, offset + returned as u64)?);
        }
    }
    if page.conversations.iter().any(|c| c.lineage_partial) {
        page.gaps.push("native_grouping_partial".into());
        if page.status == AnalysisStatusV1::Ready {
            page.status = AnalysisStatusV1::Partial;
        }
    }
    if (page.requests.iter().any(|r| r.content_partial)
        || page
            .costs
            .iter()
            .any(|r| r.coverage != ObservationMetricCoverageV2::Complete))
        && page.status == AnalysisStatusV1::Ready
    {
        page.status = AnalysisStatusV1::Partial;
    }
    Ok(())
}
