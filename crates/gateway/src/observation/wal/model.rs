use base64::Engine;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::super::{ObservationFeedbackIdentityV1, ObservationRecord};
use super::{WalError, invalid};

/// Request-frozen identity only; never a configuration recovery payload.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WalBundleVersion {
    pub workspace_id: String,
    pub control_epoch: String,
    pub bundle_revision: u64,
    pub bundle_sha256: Vec<u8>,
}

impl From<&hiroute_control_protocol::v1::BundleVersion> for WalBundleVersion {
    fn from(value: &hiroute_control_protocol::v1::BundleVersion) -> Self {
        Self {
            workspace_id: value.workspace_id.clone(),
            control_epoch: value.control_epoch.clone(),
            bundle_revision: value.bundle_revision,
            bundle_sha256: value.bundle_sha256.clone(),
        }
    }
}

impl WalBundleVersion {
    pub(in super::super) fn accounted_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.workspace_id.len()
            + self.control_epoch.len()
            + self.bundle_sha256.len()
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WalRecord {
    pub identity: ObservationFeedbackIdentityV1,
    pub sequence: u64,
    pub event_id: String,
    pub request_id: Option<String>,
    pub bundle_version: Option<WalBundleVersion>,
    pub envelope_schema: String,
    pub envelope_sha256: String,
    pub envelope_base64: String,
    pub gap: bool,
}

impl WalRecord {
    pub(super) fn capture(record: &ObservationRecord) -> Result<Self, WalError> {
        let (event_id, request_id, schema) = envelope_identity(
            &record.feedback_identity(),
            record.stamp().sequence,
            record.payload(),
            record.is_gap_heartbeat(),
        )?;
        let value = Self {
            identity: record.feedback_identity(),
            sequence: record.stamp().sequence,
            event_id,
            request_id,
            bundle_version: record.stamp().bundle_version.as_deref().cloned(),
            envelope_schema: schema,
            envelope_sha256: digest(record.payload()),
            envelope_base64: base64::engine::general_purpose::STANDARD.encode(record.payload()),
            gap: record.is_gap_heartbeat(),
        };
        value.validate()?;
        Ok(value)
    }

    pub fn envelope(&self) -> Result<Vec<u8>, WalError> {
        base64::engine::general_purpose::STANDARD
            .decode(&self.envelope_base64)
            .map_err(|_| invalid())
    }

    pub(super) fn validate(&self) -> Result<(), WalError> {
        self.identity.validate().map_err(|_| invalid())?;
        if self.sequence == 0
            || self.event_id.is_empty()
            || self.request_id.as_ref().is_some_and(String::is_empty)
        {
            return Err(invalid());
        }
        let bytes = self.envelope()?;
        let (event, request, schema) =
            envelope_identity(&self.identity, self.sequence, &bytes, self.gap)?;
        if self.envelope_sha256 != digest(&bytes)
            || self.event_id != event
            || self.request_id != request
            || self.envelope_schema != schema
        {
            return Err(invalid());
        }
        if let Some(version) = &self.bundle_version {
            if version.workspace_id.is_empty()
                || version.control_epoch.is_empty()
                || version.bundle_revision == 0
                || version.bundle_sha256.len() != 32
            {
                return Err(invalid());
            }
        } else if !self.gap {
            return Err(invalid());
        }
        Ok(())
    }
}

fn envelope_identity(
    identity: &ObservationFeedbackIdentityV1,
    sequence: u64,
    bytes: &[u8],
    gap: bool,
) -> Result<(String, Option<String>, String), WalError> {
    use super::super::schema::*;
    if !matches!(
        identity.channel.as_str(),
        "execution_fact" | "run_relation" | "native_continuation"
    ) {
        return Err(invalid());
    }
    if gap {
        let envelope: ObservationGapHeartbeatV1 =
            serde_json::from_slice(bytes).map_err(|_| invalid())?;
        if envelope.schema_version != OBSERVATION_GAP_HEARTBEAT_SCHEMA
            || envelope.channel != identity.channel
            || envelope.producer.producer_id != identity.producer_id
            || envelope.producer.producer_epoch != identity.producer_epoch
            || envelope.producer.stream_id != identity.stream_id
            || envelope.sequence != sequence
            || envelope.loss_watermark.first_sequence == 0
            || envelope.loss_watermark.first_sequence > envelope.loss_watermark.last_sequence
            || envelope.loss_watermark.last_sequence != sequence
        {
            return Err(invalid());
        }
        return Ok((envelope.event_id, None, envelope.schema_version));
    }
    match identity.channel.as_str() {
        "execution_fact" => {
            let envelope: ExecutionFactEnvelopeV1 =
                serde_json::from_slice(bytes).map_err(|_| invalid())?;
            if envelope.schema_version != EXECUTION_FACT_SCHEMA
                || envelope.sequence != sequence
                || envelope.channel != identity.channel
                || envelope.producer.producer_id != identity.producer_id
                || envelope.producer.producer_epoch != identity.producer_epoch
                || envelope.producer.stream_id != identity.stream_id
            {
                return Err(invalid());
            }
            Ok((
                envelope.event_id,
                Some(envelope.correlation.request_id),
                envelope.schema_version,
            ))
        }
        "run_relation" => {
            let envelope: hiroute_domain::RunObservationLink =
                serde_json::from_slice(bytes).map_err(|_| invalid())?;
            if envelope.producer_epoch != identity.producer_epoch {
                return Err(invalid());
            }
            Ok((
                envelope.source_event_id,
                Some(envelope.request_id.to_string()),
                "hiroute.domain.run-observation-link/v1".into(),
            ))
        }
        "native_continuation" => {
            let envelope: hiroute_domain::NativeContinuationEvidenceV1 =
                serde_json::from_slice(bytes).map_err(|_| invalid())?;
            if envelope.schema_version != hiroute_domain::NATIVE_CONTINUATION_SCHEMA_V1
                || envelope.sequence != sequence
                || envelope.producer_id != identity.producer_id
                || envelope.producer_epoch != identity.producer_epoch
                || envelope.stream_id != identity.stream_id
            {
                return Err(invalid());
            }
            Ok((
                envelope.event_id,
                Some(envelope.request_id),
                envelope.schema_version,
            ))
        }
        _ => Err(invalid()),
    }
}

pub(super) fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Segment {
    pub schema_version: String,
    pub records: Vec<WalRecord>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProducerRegistration {
    pub schema_version: String,
    pub identities: Vec<ObservationFeedbackIdentityV1>,
    /// No durable shutdown seal exists yet; never infer a complete volatile tail.
    pub possible_tail_gap: bool,
}
