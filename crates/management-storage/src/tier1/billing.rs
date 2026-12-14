//! Minimal management query for matching a supplier call to the request-pinned
//! quote and reported token counts. Rows come only from a committed PG snapshot.
use std::collections::BTreeMap;

use hiroute_control_protocol::v1::UsageStream;
use hiroute_domain::{ExecutionFactV1, ExecutionPricingEvidenceV1};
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
        bill_records(records)
    }
}

/// The same immutable request billing projection serves the initial T94
/// reconciliation endpoint and the full management query indexes.
pub(crate) fn bill_records(
    records: Vec<hiroute_control_protocol::v1::UsageRecord>,
) -> Result<Vec<BilledAttempt>, ReportError> {
    let mut attempts = BTreeMap::new();
    for record in records
        .into_iter()
        .filter(|r| r.stream == UsageStream::ExecutionFact as i32)
    {
        let envelope =
            project_execution_payload(&record.envelope).map_err(|_| ReportError::DataLoss)?;
        let Some(id) = envelope.attempt_id else {
            continue;
        };
        match envelope.fact {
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
                    model: request_model,
                    ordinal,
                    bundle_revision: record
                        .bundle_version
                        .ok_or(ReportError::DataLoss)?
                        .bundle_revision,
                    publication_revision: envelope.trust.gateway_publication_revision,
                    pricing: envelope.pricing,
                });
            }
            fact @ ExecutionFactV1::UsageAndCache { .. } => {
                attempts
                    .entry(id.to_string())
                    .or_insert_with(|| (None, Vec::new()))
                    .1
                    .push(fact);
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
