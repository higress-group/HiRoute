//! Query indexes and Direct events become visible at the same transaction commit.
pub(crate) use super::retention::retire_deleted_session;
use super::*;
use crate::tier1::{BilledAttempt, ReportError, rebill_retained_attempts};
use hiroute_control_protocol::v1::{UsageRecord, UsageStream};
use hiroute_domain::*;
use hiroute_integrations::gateway::project_execution_payload;
use hiroute_observation::{
    receipt, store::project_safe_fact, valuation::aggregate_projected_amounts,
};
use std::collections::{BTreeMap, BTreeSet};
use tokio_postgres::Transaction;

mod committed;
mod publish;
pub(crate) use committed::session_tombstones;

pub(crate) async fn enabled(
    tx: &impl deadpool_postgres::GenericClient,
    schema: &str,
) -> Result<bool, tokio_postgres::Error> {
    Ok(tx
        .query_one(
            "SELECT to_regclass($1)::text",
            &[&format!("{schema}.observation_query_meta")],
        )
        .await?
        .get::<_, Option<String>>(0)
        .is_some())
}
/// Writers share a deletion fence until commit. Retention and other owners
/// still take the exclusive fence before `observation_query_meta FOR UPDATE`,
/// so erasure cannot interleave with event insertion and cannot queue on
/// `observation_query_meta`'s tuple lock ahead of an in-flight writer's
/// `FOR NO KEY UPDATE` projection upgrade (which would otherwise form a
/// 3-way PostgreSQL `LockTuple`/`MultiXact` deadlock).
pub(crate) async fn begin_direct(
    tx: &deadpool_postgres::Transaction<'_>,
    ws: &str,
    epoch: &str,
) -> Result<(), tokio_postgres::Error> {
    let lock_stmt = tx
        .prepare_cached(
            "SELECT pg_advisory_xact_lock_shared(
                hashtextextended(jsonb_build_array('hiroute.observation_query.fence', $1::text, $2::text)::text, 0)
             )",
        )
        .await?;
    tx.query_one(&lock_stmt, &[&ws, &epoch]).await?;
    let meta_stmt = tx
        .prepare_cached(
            "SELECT revision FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2 FOR KEY SHARE",
        )
        .await?;
    if tx.query_opt(&meta_stmt, &[&ws, &epoch]).await?.is_none() {
        ensure_meta(tx, ws, epoch).await?;
        tx.query_one(&meta_stmt, &[&ws, &epoch]).await?;
    }
    Ok(())
}

async fn ensure_meta(
    tx: &Transaction<'_>,
    ws: &str,
    epoch: &str,
) -> Result<(), tokio_postgres::Error> {
    tx.execute("INSERT INTO observation_query_meta(workspace,control_epoch) VALUES($1,$2) ON CONFLICT DO NOTHING",&[&ws,&epoch]).await?;
    Ok(())
}

pub(crate) async fn lock(
    tx: &Transaction<'_>,
    ws: &str,
    epoch: &str,
) -> Result<(), tokio_postgres::Error> {
    tx.query_one(
        "SELECT pg_advisory_xact_lock(
            hashtextextended(jsonb_build_array('hiroute.observation_query.fence', $1::text, $2::text)::text, 0)
         )",
        &[&ws, &epoch],
    )
    .await?;
    if tx
        .query_opt(
            "SELECT revision FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2 FOR UPDATE",
            &[&ws, &epoch],
        )
        .await?
        .is_none()
    {
        ensure_meta(tx, ws, epoch).await?;
        tx.query_one("SELECT revision FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2 FOR UPDATE",&[&ws,&epoch]).await?;
    }
    Ok(())
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RequestErasure {
    ContentOnly,
    Full,
}

pub(crate) async fn erasures(
    tx: &deadpool_postgres::Transaction<'_>,
    ws: &str,
    epoch: &str,
    requests: &[&str],
) -> Result<BTreeMap<String, RequestErasure>, tokio_postgres::Error> {
    if requests.is_empty() {
        return Ok(BTreeMap::new());
    }
    let stmt = tx
        .prepare_cached(
            "SELECT request_id, content_only FROM observation_query_tombstone WHERE workspace=$1 AND control_epoch=$2 AND request_id=ANY($3::text[])",
        )
        .await?;
    let rows = tx.query(&stmt, &[&ws, &epoch, &requests]).await?;
    Ok(rows
        .into_iter()
        .map(|row| {
            (
                row.get(0),
                if row.get(1) {
                    RequestErasure::ContentOnly
                } else {
                    RequestErasure::Full
                },
            )
        })
        .collect())
}

pub(crate) type AffectedRequests<'a> = BTreeMap<String, Vec<(i64, &'a UsageRecord)>>;

pub(crate) async fn refresh(
    tx: &deadpool_postgres::Transaction<'_>,
    ws: &str,
    epoch: &str,
    requests: &AffectedRequests<'_>,
) -> Result<(), crate::tier1::ReportError> {
    if requests.is_empty() {
        return Ok(());
    }
    // The deletion fence and sorted request/event locks already isolate raw
    // history, billing, safe facts and relations. Delay the workspace row lock
    // until we have to allocate request IDs or touch cross-request state.
    let mut pending = publish::Batch::default();
    let mut quality_changes = 0_i64;
    let mut memberships = Vec::new();
    let mut changed = false;
    let request_ids: Vec<&str> = requests.keys().map(String::as_str).collect();
    let erased = erasures(tx, ws, epoch, &request_ids).await?;
    for (request, late) in requests {
        let content_only = match erased.get(request).copied() {
            Some(RequestErasure::Full) => continue,
            Some(RequestErasure::ContentOnly) => true,
            None => false,
        };
        let (mut facts, billing) = if content_only {
            let Some((facts, billing)) =
                apply_late_accounting(tx, ws, epoch, request, late).await?
            else {
                continue;
            };
            (facts, Ok(billing))
        } else {
            // Rebuild billing from the complete committed history while only
            // persisting facts whose safe projection is still missing.
            changed = true;
            let Some(committed) = committed::load(tx, ws, epoch, request).await? else {
                continue;
            };
            committed::persist_missing(tx, ws, epoch, &committed).await?;
            let billing = committed::bill(&committed);
            let mut facts = Vec::new();
            for committed::Record { record, fact, .. } in committed {
                if record.stream == UsageStream::RunRelation as i32 {
                    let link: RunObservationLink = serde_json::from_slice(&record.envelope)
                        .map_err(|_| crate::tier1::ReportError::DataLoss)?;
                    let scope = CanonicalDigest::of(&(
                        &link.task_id,
                        &link.run_id,
                        &link.plan_id,
                        &link.plan_revision,
                        &link.publication_ref,
                        &link.harness_id,
                        &link.protocol_kind,
                        &link.native_session_id,
                        &link.native_turn_id,
                        &link.parent_context_ref,
                        &link.continued_from_run_id,
                    ))
                    .map_err(|_| crate::tier1::ReportError::DataLoss)?
                    .to_string();
                    let body = serde_json::to_string(&link)
                        .map_err(|_| crate::tier1::ReportError::DataLoss)?;
                    let relation_stmt = tx
                        .prepare_cached(
                            "INSERT INTO observation_query_relation(workspace,control_epoch,request_id,body,scope_digest,run_id) VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT(workspace,control_epoch,request_id) DO UPDATE SET conflicted=observation_query_relation.conflicted OR observation_query_relation.scope_digest<>excluded.scope_digest",
                        )
                        .await?;
                    tx.execute(
                        &relation_stmt,
                        &[&ws, &epoch, &request, &body, &scope, &link.run_id],
                    )
                    .await?;
                } else if let Some(fact) = fact {
                    facts.push(fact);
                }
            }
            (facts, billing)
        };
        if facts.is_empty() {
            continue;
        }
        facts.sort_by_key(|f| f.sequence);
        receipt::validate_projected_facts(&facts)
            .map_err(|_| crate::tier1::ReportError::DataLoss)?;
        changed = true;
        let first = &facts[0];
        let started = first
            .occurred_at_ms()
            .map_err(|_| crate::tier1::ReportError::DataLoss)?;
        let updated = facts
            .iter()
            .filter_map(|f| f.occurred_at_ms().ok())
            .max()
            .unwrap_or(started);
        let mut summary = summary(&facts).map_err(|_| crate::tier1::ReportError::DataLoss)?;
        let complete = receipt::completeness_from_facts(&facts);
        let billing = billing?;
        let billing = if content_only {
            rebill_retained_attempts(billing, &facts)?
        } else {
            billing
        };
        let terminal = summary.outcome.is_some();
        let attempts = billing
            .iter()
            .filter_map(|a| a.valuation.clone())
            .collect::<Vec<_>>();
        let unknown = billing.iter().filter(|a| a.valuation.is_none()).count() as u64;
        let amounts = aggregate_projected_amounts(
            &attempts,
            unknown,
            complete != FactsCompleteness::Complete,
            terminal,
        );
        let input_revision = facts
            .iter()
            .filter(|f| {
                matches!(
                    f.fact,
                    ExecutionFactV1::RouteDecision(_)
                        | ExecutionFactV1::AttemptStarted { .. }
                        | ExecutionFactV1::UsageAndCache { .. }
                        | ExecutionFactV1::RequestFinished { .. }
                )
            })
            .count() as u64;
        let valuation = ObservationValuationSummaryV2 {
            schema: "hiroute.observation.valuation-summary/v2".into(),
            request_id: first.correlation.request_id.clone(),
            input_revision,
            settled_revision: Some(input_revision),
            pending: false,
            terminal_observed: terminal,
            facts_partial: complete != FactsCompleteness::Complete,
            unknown_attempt_count: Some(unknown),
            amounts: amounts
                .into_iter()
                .map(|v| ObservationValuationAmountV2 {
                    currency: v.currency,
                    valuation_kind: v.valuation_kind,
                    known_sum_micros: v.known_sum_micros,
                    coverage: match v.coverage {
                        hiroute_observation::valuation::MetricCoverage::Complete => {
                            ObservationMetricCoverageV2::Complete
                        }
                        hiroute_observation::valuation::MetricCoverage::Partial => {
                            ObservationMetricCoverageV2::Partial
                        }
                        _ => ObservationMetricCoverageV2::Unknown,
                    },
                    missing_attempt_count: v.missing_attempt_count,
                })
                .collect(),
        };
        let terminal_metadata = facts.iter().find_map(|f| match f.fact {
            ExecutionFactV1::RequestFinished {
                accepted_attempt_ordinal,
                ..
            } => Some((f.occurred_at_ms(), accepted_attempt_ordinal)),
            _ => None,
        });
        let finished_at_ms = terminal_metadata
            .as_ref()
            .map(|(at, _)| *at)
            .transpose()
            .map_err(|_| crate::tier1::ReportError::DataLoss)?;
        let accepted_ordinal = terminal_metadata
            .and_then(|(_, ordinal)| ordinal)
            .map(i32::try_from)
            .transpose()
            .map_err(|_| crate::tier1::ReportError::DataLoss)?;

        let facts_completeness = serde_json::to_value(complete)
            .map_err(|_| crate::tier1::ReportError::DataLoss)?
            .as_str()
            .ok_or(crate::tier1::ReportError::DataLoss)?
            .to_owned();
        let turn_id = first.correlation.turn_id.to_string();
        let session = summary.session_id.clone();
        let model = summary.final_native_model.clone();
        let outcome = summary.outcome.clone();
        let receipt_json = if content_only {
            // The content eraser removed the receipt body. Keep only an ID that
            // already belonged to the retained request.
            let receipt_stmt = tx
                .prepare_cached(
                    "SELECT receipt_id FROM observation_query_request
                 WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",
                )
                .await?;
            summary.receipt_id = tx
                .query_one(&receipt_stmt, &[&ws, &epoch, &request])
                .await?
                .get(0);
            None
        } else if terminal {
            let frozen = receipt::build_projected_receipt(&facts, complete)
                .map_err(|_| ReportError::DataLoss)?;
            summary.receipt_id = Some(frozen.receipt_id.to_string());
            Some(serde_json::to_string(&frozen).map_err(|_| ReportError::DataLoss)?)
        } else {
            None
        };
        let json =
            serde_json::to_string(&summary).map_err(|_| crate::tier1::ReportError::DataLoss)?;
        let value =
            serde_json::to_string(&valuation).map_err(|_| crate::tier1::ReportError::DataLoss)?;
        let timeline_facts =
            serde_json::to_string(&facts).map_err(|_| crate::tier1::ReportError::DataLoss)?;
        let billed =
            serde_json::to_string(&billing).map_err(|_| crate::tier1::ReportError::DataLoss)?;
        let relation = tx.query_opt(&tx.prepare_cached(
            "SELECT conflicted FROM observation_query_relation WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3"
        ).await?, &[&ws, &epoch, &request]).await?;
        let linked = relation.as_ref().is_some_and(|r| !r.get::<_, bool>(0));
        let conflicted = relation.as_ref().is_some_and(|r| r.get::<_, bool>(0));
        let explicit = facts.iter().find_map(|f| match f.fact {
            ExecutionFactV1::ValueSnapshot { traffic_kind, .. } => Some(traffic_kind),
            _ => None,
        });
        let traffic = receipt::projected_traffic_kind(
            explicit,
            linked,
            facts
                .iter()
                .any(|f| matches!(f.fact, ExecutionFactV1::UsageAndCache { .. })),
            conflicted,
        )
        .map_err(|_| crate::tier1::ReportError::DataLoss)?;
        let mut prepared = publish::Request {
            request,
            session,
            updated,
            outcome,
            model,
            json,
            value,
            billed,
            traffic,
            finished_at_ms,
            accepted_ordinal,
            timeline_facts,
            facts_completeness,
            detail: None,
        };
        if content_only {
            pending.push(tx, ws, epoch, prepared).await?;
            continue;
        }
        let previous = tx.query_opt(&tx.prepare_cached(
            "SELECT quality FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3"
        ).await?, &[&ws, &epoch, &request]).await?;
        let new_request = previous.is_none();
        let old_quality = previous
            .and_then(|row| row.get::<_, Option<String>>(0))
            .map(|body| serde_json::from_str::<Vec<ExecutionFactEnvelopeV1>>(&body))
            .transpose()
            .map_err(|_| ReportError::DataLoss)?
            .unwrap_or_default();
        if quality_effects(&old_quality)? != quality_effects(&facts)? {
            quality_changes += 1;
        }
        memberships.extend(
            facts
                .iter()
                .filter(|f| {
                    matches!(
                        f.fact,
                        ExecutionFactV1::AgentTurnAdmitted(_)
                            | ExecutionFactV1::AgentTurnFinished { .. }
                            | ExecutionFactV1::RouteDecision(_)
                    )
                })
                .cloned(),
        );
        if !billing.is_empty() {
            let models = billing
                .iter()
                .map(|attempt| attempt.model.as_str())
                .collect::<Vec<_>>();
            let statement=tx.prepare_cached(
                "INSERT INTO observation_query_attempt_model(workspace,control_epoch,request_id,model)
                 SELECT $1,$2,$3,model FROM unnest($4::text[]) AS m(model) ON CONFLICT DO NOTHING"
            ).await?;
            tx.execute(&statement, &[&ws, &epoch, &request, &models])
                .await?;
        }
        quality_members(tx, ws, epoch, &facts).await?;
        let plan = summary.routing_context.plan_id.clone();
        let plan_revision = match first.trust.route {
            hiroute_domain::ModelRequestRouteV2::Plan { revision, .. } => {
                Some(i64::try_from(revision).map_err(|_| crate::tier1::ReportError::DataLoss)?)
            }
            _ => None,
        };
        let quality = serde_json::to_string(
            &facts
                .iter()
                .filter(|f| {
                    matches!(
                        f.fact,
                        ExecutionFactV1::RouteDecision(_)
                            | ExecutionFactV1::AgentTurnAdmitted(_)
                            | ExecutionFactV1::CandidateDecision(_)
                            | ExecutionFactV1::AgentTurnFinished { .. }
                            | ExecutionFactV1::BranchAssessmentRecorded { .. }
                            | ExecutionFactV1::StageAssessmentRecorded(_)
                    )
                })
                .collect::<Vec<_>>(),
        )
        .map_err(|_| crate::tier1::ReportError::DataLoss)?;
        let correlation = serde_json::to_value(first.correlation.correlation_provenance)
            .map_err(|_| crate::tier1::ReportError::DataLoss)?
            .as_str()
            .ok_or(crate::tier1::ReportError::DataLoss)?
            .to_owned();
        let session_scope = serde_json::to_value(first.correlation.session_scope)
            .map_err(|_| crate::tier1::ReportError::DataLoss)?
            .as_str()
            .ok_or(crate::tier1::ReportError::DataLoss)?
            .to_owned();
        let capture_policy = super::content_state::capture_policy(&facts);
        prepared.detail = Some(publish::Detail {
            started,
            plan,
            quality,
            correlation,
            session_scope,
            plan_revision,
            turn_id,
            receipt_id: summary.receipt_id,
            receipt_json,
            capture_policy,
            new_request,
        });
        pending.push(tx, ws, epoch, prepared).await?;
    }
    if !changed {
        return Ok(());
    }
    pending.flush(tx, ws, epoch).await?;
    // Merge owner witnesses in request order before ordering turn membership
    // by delivery. Independent requests may refer to the same segment.
    quality_owners(tx, ws, epoch, &memberships).await?;
    super::delivery::order(tx, ws, epoch, &mut memberships, true)
        .await
        .map_err(|_| ReportError::DataLoss)?;
    for fact in &memberships {
        super::turns::project(tx, ws, epoch, fact).await?;
    }
    super::analysis::reasons::project(tx, ws, epoch, &memberships).await?;
    super::analysis::numeric::reconcile_locked(tx, ws, epoch, 200)
        .await
        .map_err(|e| match e {
            Error::Corrupt => crate::tier1::ReportError::DataLoss,
            _ => crate::tier1::ReportError::Storage(PgError::Database),
        })?;
    let revision = tx.prepare_cached(
        "UPDATE observation_query_meta SET revision=revision+1,quality_revision=quality_revision+$3
         WHERE workspace=$1 AND control_epoch=$2"
    ).await?;
    tx.execute(&revision, &[&ws, &epoch, &quality_changes])
        .await?;
    Ok(())
}

fn safe_fact_json(
    fact: &ExecutionFactEnvelopeV1,
    original: &[u8],
    sensitive_fields_deleted: bool,
) -> Result<String, ReportError> {
    let mut safe = project_safe_fact(fact, &CanonicalDigest::of_bytes(original))
        .map_err(|_| ReportError::DataLoss)?;
    safe.sensitive_fields_deleted = sensitive_fields_deleted;
    serde_json::to_string(&safe).map_err(|_| ReportError::DataLoss)
}

async fn apply_late_accounting(
    tx: &deadpool_postgres::Transaction<'_>,
    ws: &str,
    epoch: &str,
    request: &str,
    late: &[(i64, &UsageRecord)],
) -> Result<Option<(Vec<ExecutionFactEnvelopeV1>, Vec<BilledAttempt>)>, ReportError> {
    if late.is_empty() {
        return Ok(None);
    }
    // A session fence can also create a tombstone for a previously unseen
    // request. Require the retained projection marked by the actual eraser.
    let select_stmt = tx
        .prepare_cached(
            "SELECT r.timeline_facts,r.billing FROM observation_query_request r
         JOIN observation_query_tombstone t USING(workspace,control_epoch,request_id,session_id)
         WHERE r.workspace=$1 AND r.control_epoch=$2 AND r.request_id=$3
           AND r.timeline_facts IS NOT NULL AND r.billing IS NOT NULL
           AND EXISTS(SELECT 1 FROM observation_query_fact f
               WHERE (f.workspace,f.control_epoch,f.request_id)=(r.workspace,r.control_epoch,r.request_id)
                 AND f.safe_fact::jsonb->>'sensitive_fields_deleted'='true')",
        )
        .await?;
    let Some(row) = tx.query_opt(&select_stmt, &[&ws, &epoch, &request]).await? else {
        return Ok(None);
    };
    let mut facts: Vec<ExecutionFactEnvelopeV1> =
        serde_json::from_str(row.get(0)).map_err(|_| ReportError::DataLoss)?;
    let billing: Vec<BilledAttempt> =
        serde_json::from_str(row.get(1)).map_err(|_| ReportError::DataLoss)?;
    let original_count = facts.len();
    for &(stream_id, record) in late {
        let fact =
            project_execution_payload(&record.envelope).map_err(|_| ReportError::DataLoss)?;
        match &fact.fact {
            // Pricing and attempt identity come from the retained start.
            ExecutionFactV1::UsageAndCache { .. } => {
                let attempt = fact.attempt_id.as_ref().ok_or(ReportError::DataLoss)?;
                if !facts.iter().any(|start| {
                    start.sequence < fact.sequence
                        && start.attempt_id == fact.attempt_id
                        && matches!(start.fact, ExecutionFactV1::AttemptStarted { .. })
                }) {
                    continue;
                }
                if !billing
                    .iter()
                    .any(|start| start.attempt_id == attempt.as_str())
                {
                    return Err(ReportError::DataLoss);
                }
            }
            // The optional failure reason is a validated closed code.
            ExecutionFactV1::RequestFinished { .. } => {}
            _ => continue,
        }
        let first = facts.first().ok_or(ReportError::DataLoss)?;
        if fact.producer != first.producer
            || fact.correlation != first.correlation
            || fact.trust != first.trust
        {
            return Err(ReportError::DataLoss);
        }
        let safe = safe_fact_json(&fact, &record.envelope, true)?;
        let insert_stmt = tx
            .prepare_cached(
                "INSERT INTO observation_query_fact(workspace,control_epoch,request_id,stream_id,sequence,safe_fact)
             VALUES($1,$2,$3,$4,$5::text::numeric,$6) ON CONFLICT DO NOTHING",
            )
            .await?;
        tx.execute(
            &insert_stmt,
            &[
                &ws,
                &epoch,
                &fact.correlation.request_id.as_str(),
                &stream_id,
                &fact.sequence.to_string(),
                &safe,
            ],
        )
        .await?;
        facts.push(fact);
    }
    Ok((facts.len() > original_count).then_some((facts, billing)))
}

pub(super) fn summary(facts: &[ExecutionFactEnvelopeV1]) -> Result<ObservedRequestSummary, Error> {
    let first = facts.first().ok_or(Error::NotFound)?;
    let mut models = BTreeSet::new();
    let mut by_ordinal = BTreeMap::new();
    let mut outcome = None;
    let mut accepted = None;
    for e in facts {
        match &e.fact {
            ExecutionFactV1::AttemptStarted {
                ordinal,
                request_model,
                ..
            } => {
                models.insert(request_model.clone());
                by_ordinal.insert(*ordinal, request_model.clone());
            }
            ExecutionFactV1::RequestFinished {
                outcome: o,
                accepted_attempt_ordinal,
                ..
            } => {
                outcome = Some(
                    serde_json::to_value(o)
                        .map_err(storage)?
                        .as_str()
                        .ok_or(Error::Corrupt)?
                        .into(),
                );
                accepted = *accepted_attempt_ordinal;
            }
            _ => {}
        }
    }
    Ok(ObservedRequestSummary {
        session_id: first.correlation.conversation_id.to_string(),
        request_id: first.correlation.request_id.to_string(),
        started_at_ms: first.occurred_at_ms().map_err(storage)?,
        outcome,
        receipt_id: None,
        run_id: None,
        parent_context_ref: None,
        native_turn_id: None,
        relation_conflicted: false,
        routing_context: ObservationRoutingContextV1::from_execution_trust(&first.trust),
        native_auxiliary: None,
        attempted_model_count: models.len() as u32,
        within_request_fallback: if models.is_empty() {
            None
        } else {
            Some(models.len() > 1)
        },
        final_native_model: accepted.and_then(|i| by_ordinal.get(&i).cloned()),
        between_turn_model_change: None,
        previous_native_turn_id: None,
        previous_turn_model: None,
        turn_final_native_model: None,
    })
}

fn quality_effects(facts: &[ExecutionFactEnvelopeV1]) -> Result<String, crate::tier1::ReportError> {
    let effects = facts
        .iter()
        .filter(|f| match &f.fact {
            ExecutionFactV1::AgentTurnFinished { .. }
            | ExecutionFactV1::StageAssessmentRecorded(_)
            | ExecutionFactV1::BranchAssessmentRecorded { .. } => true,
            ExecutionFactV1::RouteDecision(d) => d
                .complexity
                .as_ref()
                .is_some_and(|c| c.competence_trigger.is_some()),
            _ => false,
        })
        .collect::<Vec<_>>();
    serde_json::to_string(&effects).map_err(|_| crate::tier1::ReportError::DataLoss)
}
async fn quality_members(
    tx: &deadpool_postgres::Transaction<'_>,
    ws: &str,
    epoch: &str,
    facts: &[ExecutionFactEnvelopeV1],
) -> Result<(), crate::tier1::ReportError> {
    let mut segments = Vec::new();
    let mut request_ids = Vec::new();
    for fact in facts {
        let segment = match &fact.fact {
            ExecutionFactV1::AgentTurnFinished { segment_id, .. }
            | ExecutionFactV1::BranchAssessmentRecorded { segment_id, .. } => {
                Some(segment_id.as_str())
            }
            ExecutionFactV1::StageAssessmentRecorded(a) => Some(a.segment_id.as_str()),
            ExecutionFactV1::RouteDecision(d) => d
                .complexity
                .as_ref()
                .and_then(|c| c.competence_trigger.as_ref())
                .map(|t| t.segment_id.as_str()),
            _ => None,
        };
        if let Some(segment) = segment {
            segments.push(segment);
            request_ids.push(fact.correlation.request_id.as_str());
        }
    }
    if !segments.is_empty() {
        let stmt = tx
            .prepare_cached(
                "INSERT INTO observation_query_quality_member(workspace,control_epoch,segment_id,request_id)
                 SELECT $1,$2,u.segment_id,u.request_id
                 FROM unnest($3::text[],$4::text[]) AS u(segment_id,request_id)
                 ON CONFLICT DO NOTHING",
            )
            .await?;
        tx.execute(&stmt, &[&ws, &epoch, &segments, &request_ids])
            .await?;
    }
    Ok(())
}

async fn quality_owners(
    tx: &deadpool_postgres::Transaction<'_>,
    ws: &str,
    epoch: &str,
    facts: &[ExecutionFactEnvelopeV1],
) -> Result<(), ReportError> {
    let mut select_stmt = None;
    let mut upsert_stmt = None;
    for fact in facts {
        if let ExecutionFactV1::AgentTurnFinished {
            segment_id,
            ordinal,
            first_request_id,
            plan_id,
            ..
        } = &fact.fact
        {
            let select = match &select_stmt {
                Some(stmt) => stmt,
                None => select_stmt.insert(
                    tx.prepare_cached(
                        "SELECT session_id,plan_id,execution_witness FROM observation_query_quality_owner WHERE workspace=$1 AND control_epoch=$2 AND segment_id=$3",
                    )
                    .await?,
                ),
            };
            let existing = tx.query_opt(select, &[&ws, &epoch, &segment_id]).await?;
            let old_witness = if let Some(row) = existing {
                if row
                    .try_get::<_, String>(0)
                    .map_err(|_| crate::tier1::ReportError::DataLoss)?
                    != fact.correlation.conversation_id.as_str()
                    || row
                        .try_get::<_, String>(1)
                        .map_err(|_| crate::tier1::ReportError::DataLoss)?
                        != plan_id.as_str()
                {
                    return Err(crate::tier1::ReportError::DataLoss);
                }
                row.get::<_, Option<String>>(2)
            } else {
                None
            };
            let witness = if let Some(old) = old_witness {
                let old: ExecutionFactEnvelopeV1 =
                    serde_json::from_str(&old).map_err(|_| crate::tier1::ReportError::DataLoss)?;
                super::witness::merge(&old, fact)?
            } else {
                fact.clone()
            };
            let witness =
                serde_json::to_string(&witness).map_err(|_| crate::tier1::ReportError::DataLoss)?;
            let upsert = match &upsert_stmt {
                Some(stmt) => stmt,
                None => upsert_stmt.insert(
                    tx.prepare_cached(
                        "INSERT INTO observation_query_quality_owner(workspace,control_epoch,segment_id,first_request_id,first_turn_ordinal,session_id,plan_id,execution_witness)
                         VALUES($1,$2,$3,$4,$5::text::numeric,$6,$7,$8)
                         ON CONFLICT(workspace,control_epoch,segment_id) DO UPDATE SET
                           first_request_id=CASE WHEN excluded.first_turn_ordinal<observation_query_quality_owner.first_turn_ordinal THEN excluded.first_request_id ELSE observation_query_quality_owner.first_request_id END,
                           first_turn_ordinal=CASE WHEN excluded.first_turn_ordinal<observation_query_quality_owner.first_turn_ordinal THEN excluded.first_turn_ordinal ELSE observation_query_quality_owner.first_turn_ordinal END,
                           execution_witness=excluded.execution_witness",
                    )
                    .await?,
                ),
            };
            tx.execute(
                upsert,
                &[
                    &ws,
                    &epoch,
                    &segment_id,
                    &first_request_id.as_ref().map(|r| r.as_str()),
                    &ordinal.to_string(),
                    &fact.correlation.conversation_id.as_str(),
                    &plan_id.as_str(),
                    &witness,
                ],
            )
            .await?;
        }
    }
    Ok(())
}
