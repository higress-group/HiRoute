//! Bind RPC identity to the original envelope before admitting a direct usage record.
use hiroute_control_protocol::v1::{UsageRecord, UsageStream};
use hiroute_domain::{
    NATIVE_CONTINUATION_SCHEMA_V1, NativeContinuationEvidenceV1, RunObservationLink,
};
use hiroute_integrations::gateway::project_execution_payload;

use crate::tier1::ReportError;

pub(crate) fn validate_record(record: &UsageRecord) -> Result<Option<(String, i64)>, ReportError> {
    let mut session = None;
    let workspace = &record
        .bundle_version
        .as_ref()
        .ok_or(ReportError::WrongScope)?
        .workspace_id;
    let valid = match UsageStream::try_from(record.stream) {
        Ok(UsageStream::ExecutionFact) => {
            // Use the same strict wire-to-product projection as the one-process daemon.
            let fact = project_execution_payload(&record.envelope)
                .map_err(|_| ReportError::InvalidRecord)?;
            session = Some((
                fact.correlation.conversation_id.to_string(),
                fact.occurred_at_ms().map_err(|_| ReportError::DataLoss)?,
            ));
            record.envelope_schema == "hiroute.observation.execution-fact-envelope/v3"
                && fact.correlation.workspace_id.as_str() == workspace
                && fact.producer.stream.producer_epoch.as_str() == record.producer_epoch
                && fact.correlation.request_id.as_str() == record.request_id
                && fact.sequence == record.sequence
                && fact.event_id.as_str() == record.event_id
        }
        Ok(UsageStream::RunRelation) => {
            let link: RunObservationLink =
                serde_json::from_slice(&record.envelope).map_err(|_| ReportError::InvalidRecord)?;
            hiroute_observation::writer::validate_run_link(&link)
                .map_err(|_| ReportError::InvalidRecord)?;
            record.envelope_schema == "hiroute.domain.run-observation-link/v1"
                && link.workspace_id.as_str() == workspace
                && link.request_id.as_str() == record.request_id
                && link.producer_epoch == record.producer_epoch
                && link.source_event_id == record.event_id
        }
        Ok(UsageStream::NativeContinuation) => {
            let fact: NativeContinuationEvidenceV1 =
                serde_json::from_slice(&record.envelope).map_err(|_| ReportError::InvalidRecord)?;
            hiroute_observation::writer::validate_native_continuation(&fact)
                .map_err(|_| ReportError::InvalidRecord)?;
            record.envelope_schema == NATIVE_CONTINUATION_SCHEMA_V1
                && fact.schema_version == record.envelope_schema
                && fact.workspace_id == *workspace
                && fact.producer_epoch == record.producer_epoch
                && fact.sequence == record.sequence
                && fact.request_id == record.request_id
                && fact.event_id == record.event_id
        }
        _ => false,
    };
    if valid {
        Ok(session)
    } else {
        Err(ReportError::InvalidRecord)
    }
}
