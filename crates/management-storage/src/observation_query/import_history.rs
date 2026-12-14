//! Explicit offline import only. No report ACK, lease or remote-producer authority.
use super::*;
use hiroute_domain::*;
use hiroute_observation::{
    receipt,
    valuation::{aggregate_projected_amounts, value_projected_attempt},
};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use tokio_postgres::Transaction;

pub(crate) async fn request(
    tx: &Transaction<'_>,
    ws: &str,
    epoch: &str,
    facts: &[ExecutionFactEnvelopeV1],
    source: &Map<String, Value>,
) -> Result<(), Error> {
    receipt::validate_projected_facts(facts)?;
    let summary = ingest::summary(facts)?;
    let first = facts.first().ok_or(Error::Corrupt)?;
    let request = first.correlation.request_id.as_str();
    let mut starts = BTreeMap::new();
    let mut usages: BTreeMap<String, Vec<ExecutionFactV1>> = BTreeMap::new();
    for fact in facts {
        if fact.correlation.workspace_id.as_str() != ws
            || fact.correlation.request_id.as_str() != request
        {
            return Err(Error::Corrupt);
        }
        if let Some(id) = &fact.attempt_id {
            match &fact.fact {
                ExecutionFactV1::AttemptStarted {
                    request_model,
                    ordinal,
                    ..
                } => {
                    if starts
                        .insert(
                            id.to_string(),
                            (
                                request_model.clone(),
                                *ordinal,
                                fact.pricing.clone(),
                                fact.trust.gateway_publication_revision.clone(),
                            ),
                        )
                        .is_some()
                    {
                        return Err(Error::Corrupt);
                    }
                }
                ExecutionFactV1::UsageAndCache { .. } => usages
                    .entry(id.to_string())
                    .or_default()
                    .push(fact.fact.clone()),
                _ => {}
            }
        }
    }
    let mut billing = Vec::new();
    for (id, (model, ordinal, pricing, publication_revision)) in starts {
        let (usage, valuation) = value_projected_attempt(
            pricing.as_ref(),
            usages.get(&id).map(Vec::as_slice).unwrap_or(&[]),
        )
        .map_err(|_| Error::Corrupt)?;
        billing.push(crate::tier1::BilledAttempt {
            attempt_id: id,
            model,
            ordinal,
            bundle_revision: 0,
            publication_revision,
            usage,
            valuation,
            pricing,
        });
    }
    billing.sort_by_key(|a| a.ordinal);
    let complete = receipt::completeness_from_facts(facts);
    let terminal = facts
        .iter()
        .any(|f| matches!(f.fact, ExecutionFactV1::RequestFinished { .. }));
    let amounts = aggregate_projected_amounts(
        &billing
            .iter()
            .filter_map(|a| a.valuation.clone())
            .collect::<Vec<_>>(),
        billing.iter().filter(|a| a.valuation.is_none()).count() as u64,
        complete != FactsCompleteness::Complete,
        terminal,
    );
    let value = ObservationValuationSummaryV2 {
        schema: "hiroute.observation.valuation-summary/v2".into(),
        request_id: first.correlation.request_id.clone(),
        input_revision: facts.len() as u64,
        settled_revision: Some(facts.len() as u64),
        pending: false,
        terminal_observed: terminal,
        facts_partial: complete != FactsCompleteness::Complete,
        unknown_attempt_count: Some(billing.iter().filter(|a| a.valuation.is_none()).count() as u64),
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
    let frozen = terminal
        .then(|| receipt::build_projected_receipt(facts, complete))
        .transpose()?;
    let receipt_id = frozen.as_ref().map(|r| r.receipt_id.to_string());
    let receipt_json = frozen.as_ref().map(encode).transpose()?;
    let plan = summary.routing_context.plan_id.clone();
    let plan_revision = match first.trust.route {
        ModelRequestRouteV2::Plan { revision, .. } => {
            Some(i64::try_from(revision).map_err(|_| Error::Corrupt)?)
        }
        _ => None,
    };
    let started = first.occurred_at_ms().map_err(|_| Error::Corrupt)?;
    let updated = facts
        .iter()
        .map(ExecutionFactEnvelopeV1::occurred_at_ms)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| Error::Corrupt)?
        .into_iter()
        .max()
        .ok_or(Error::Corrupt)?;
    let agent=tx.query_opt("SELECT agent_id FROM observation_query_legacy_session WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3",&[&ws,&epoch,&first.correlation.conversation_id.as_str()]).await.map_err(storage)?.map_or_else(String::new,|r|r.get(0));
    let finished = source.get("finished_at_ms").and_then(Value::as_i64);
    let traffic = source
        .get("traffic_kind")
        .and_then(Value::as_str)
        .ok_or(Error::Corrupt)?;
    let scope = serde_json::to_value(first.correlation.session_scope).map_err(storage)?;
    let correlation =
        serde_json::to_value(first.correlation.correlation_provenance).map_err(storage)?;
    let capture_policy = content_state::capture_policy(facts);
    tx.execute("INSERT INTO observation_query_request(workspace,control_epoch,request_id,session_id,turn_id,receipt_id,receipt,facts_completeness,started_at_ms,updated_at_ms,plan_id,plan_revision,finished_at_ms,outcome,native_model,agent_id,summary,valuation,billing,quality,timeline_facts,traffic_kind,session_scope,correlation,content_capture_enabled) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20,$20,$21,$22,$23,$24)",&[&ws,&epoch,&request,&first.correlation.conversation_id.as_str(),&first.correlation.turn_id.as_str(),&receipt_id,&receipt_json,&serde_json::to_value(complete).map_err(storage)?.as_str().ok_or(Error::Corrupt)?,&started,&updated,&plan,&plan_revision,&finished,&summary.outcome,&summary.final_native_model,&agent,&encode(&summary)?,&encode(&value)?,&encode(&billing)?,&encode(&facts)?,&traffic,&scope.as_str().ok_or(Error::Corrupt)?,&correlation.as_str().ok_or(Error::Corrupt)?,&capture_policy]).await.map_err(storage)?;
    for attempt in &billing {
        tx.execute("INSERT INTO observation_query_attempt_model(workspace,control_epoch,request_id,model) VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING",&[&ws,&epoch,&request,&attempt.model]).await.map_err(storage)?;
    }
    for fact in facts {
        turns::project(tx, ws, epoch, fact)
            .await
            .map_err(|_| Error::Corrupt)?;
    }
    analysis::reasons::project(tx, ws, epoch, facts)
        .await
        .map_err(|_| Error::Corrupt)?;
    Ok(())
}
