//! Minimal management query for matching a supplier call to the request-pinned
//! quote and reported token counts. Rows come only from a committed PG snapshot.
use std::{borrow::Borrow, collections::BTreeMap};

use hiroute_control_protocol::v1::{UsageRecord, UsageStream};
use hiroute_domain::{ExecutionFactEnvelopeV1, ExecutionFactV1, ExecutionPricingEvidenceV1};
use hiroute_integrations::gateway::project_execution_payload;
use hiroute_observation::valuation::{
    AttemptValuationV2, ReportedAttemptUsage, value_projected_attempt,
};

use super::{PgPool, ReportError};

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct BilledAttempt {
    pub attempt_id: String,
    pub model: String,
    pub ordinal: u32,
    pub bundle_revision: u64,
    pub publication_revision: String,
    pub usage: ReportedAttemptUsage,
    pub valuation: Option<AttemptValuationV2>,
    #[serde(default)]
    pub pricing: Option<ExecutionPricingEvidenceV1>,
}

struct Started {
    model: String,
    ordinal: u32,
    bundle_revision: u64,
    publication_revision: String,
    pricing: Option<ExecutionPricingEvidenceV1>,
}

impl PgPool {
    pub async fn tier1_request_billing(
        &self,
        workspace: &str,
        control_epoch: &str,
        request_id: &str,
    ) -> Result<Vec<BilledAttempt>, ReportError> {
        let records = self
            .tier1_request_records(workspace, control_epoch, request_id)
            .await?;
        if records.is_empty() {
            let db = self.get().await?;
            if crate::observation_query::ingest::enabled(&db, &self.config.schema).await?
                && let Some(row) = db.query_opt(
                    "SELECT r.billing FROM observation_query_request r
                     JOIN observation_query_tombstone t USING(workspace,control_epoch,request_id,session_id)
                     WHERE r.workspace=$1 AND r.control_epoch=$2 AND r.request_id=$3
                       AND t.content_only AND r.billing IS NOT NULL
                       AND EXISTS(SELECT 1 FROM observation_query_fact f
                           WHERE (f.workspace,f.control_epoch,f.request_id)=(r.workspace,r.control_epoch,r.request_id)
                             AND f.safe_fact::jsonb->>'sensitive_fields_deleted'='true')",
                    &[&workspace, &control_epoch, &request_id],
                ).await?
            {
                let body: String = row.get(0);
                return serde_json::from_str(&body).map_err(|_| ReportError::DataLoss);
            }
        }
        bill_records(records)
    }
}

fn bill_records(records: Vec<UsageRecord>) -> Result<Vec<BilledAttempt>, ReportError> {
    bill_projected_facts(
        records
            .into_iter()
            .filter(|record| record.stream == UsageStream::ExecutionFact as i32)
            .map(|record| {
                let fact = project_execution_payload(&record.envelope)
                    .map_err(|_| ReportError::DataLoss)?;
                Ok((
                    fact,
                    record.bundle_version.map(|bundle| bundle.bundle_revision),
                ))
            }),
    )
}

/// The same immutable request billing projection serves the initial T94
/// reconciliation endpoint and the full management query indexes. Each
/// fact carries the revision from its source bundle, in storage order.
pub(crate) fn bill_projected_facts<F: Borrow<ExecutionFactEnvelopeV1>>(
    facts: impl IntoIterator<Item = Result<(F, Option<u64>), ReportError>>,
) -> Result<Vec<BilledAttempt>, ReportError> {
    let mut attempts = BTreeMap::new();
    for fact in facts {
        let (envelope, bundle_revision) = fact?;
        let envelope = envelope.borrow();
        let Some(id) = &envelope.attempt_id else {
            continue;
        };
        match &envelope.fact {
            ExecutionFactV1::AttemptStarted {
                request_model,
                ordinal,
                ..
            } => {
                let (start, _) = attempts
                    .entry(id.to_string())
                    .or_insert_with(|| (None, Vec::new()));
                if start.is_some() {
                    return Err(ReportError::DataLoss);
                }
                *start = Some(Started {
                    model: request_model.clone(),
                    ordinal: *ordinal,
                    bundle_revision: bundle_revision.ok_or(ReportError::DataLoss)?,
                    publication_revision: envelope.trust.gateway_publication_revision.clone(),
                    pricing: envelope.pricing.clone(),
                });
            }
            fact @ ExecutionFactV1::UsageAndCache { .. } => {
                attempts
                    .entry(id.to_string())
                    .or_insert_with(|| (None, Vec::new()))
                    .1
                    .push(fact.clone());
            }
            _ => {}
        }
    }
    let mut result = Vec::new();
    for (attempt_id, (start, events)) in attempts {
        // Do not synthesize a supplier call from a usage event received before its start.
        let Some(start) = start else { continue };
        let (usage, valuation) = value_projected_attempt(start.pricing.as_ref(), &events)
            .map_err(|_| ReportError::DataLoss)?;
        result.push(BilledAttempt {
            attempt_id,
            model: start.model,
            ordinal: start.ordinal,
            bundle_revision: start.bundle_revision,
            publication_revision: start.publication_revision,
            usage,
            valuation,
            pricing: start.pricing,
        });
    }
    result.sort_by_key(|attempt| attempt.ordinal);
    Ok(result)
}

/// Start and price authority already live in billing. Reapply the ordered
/// retained usage frames with the same cumulative/delta reducer after erasure.
pub(crate) fn rebill_retained_attempts(
    mut attempts: Vec<BilledAttempt>,
    facts: &[ExecutionFactEnvelopeV1],
) -> Result<Vec<BilledAttempt>, ReportError> {
    let mut frames = BTreeMap::<&str, Vec<ExecutionFactV1>>::new();
    for fact in facts {
        if let Some(id) = &fact.attempt_id
            && matches!(fact.fact, ExecutionFactV1::UsageAndCache { .. })
        {
            frames
                .entry(id.as_str())
                .or_default()
                .push(fact.fact.clone());
        }
    }
    for attempt in &mut attempts {
        if let Some(events) = frames.get(attempt.attempt_id.as_str()) {
            (attempt.usage, attempt.valuation) =
                value_projected_attempt(attempt.pricing.as_ref(), events)
                    .map_err(|_| ReportError::DataLoss)?;
        }
    }
    Ok(attempts)
}
