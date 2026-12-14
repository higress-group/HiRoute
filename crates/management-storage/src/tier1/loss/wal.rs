//! Read T13's registration and gap WalRecord without importing the Gateway runtime.
use base64::{Engine, engine::general_purpose::STANDARD};
use hiroute_domain::{OBSERVATION_GAP_HEARTBEAT_SCHEMA_V1, ObservationGapHeartbeatV1};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::{Declaration, Identity, LossError};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Registration {
    schema_version: String,
    possible_tail_gap: bool,
    identities: [Identity; 3],
}

pub(crate) fn registration(bytes: &[u8]) -> Result<[Identity; 3], LossError> {
    let reg: Registration = serde_json::from_slice(bytes).map_err(|_| LossError::Registration)?;
    if reg.schema_version != "hiroute.gateway.tier1-producers/v1" || !reg.possible_tail_gap {
        return Err(LossError::Registration);
    }
    // Exactly one of each channel, verified before changing any stream.
    let mut channels = reg.identities.each_ref().map(|i| i.channel.as_str());
    channels.sort_unstable();
    if channels != ["execution_fact", "native_continuation", "run_relation"]
        || reg.identities.iter().any(|i| {
            [&i.producer_id, &i.producer_epoch, &i.stream_id]
                .iter()
                .any(|v| v.trim().is_empty())
        })
    {
        return Err(LossError::Registration);
    }
    Ok(reg.identities)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GapRow {
    identity: Identity,
    sequence: u64,
    event_id: String,
    // T13 gap records have neither request nor bundle attribution.
    request_id: Option<serde::de::IgnoredAny>,
    bundle_version: Option<serde::de::IgnoredAny>,
    envelope_schema: String,
    envelope_sha256: String,
    envelope_base64: String,
    gap: bool,
}

pub(crate) fn declaration(bytes: &[u8]) -> Result<(Identity, Declaration), LossError> {
    let row: GapRow = serde_json::from_slice(bytes).map_err(|_| LossError::Declaration)?;
    if !row.gap
        || row.request_id.is_some()
        || row.bundle_version.is_some()
        || row.envelope_schema != OBSERVATION_GAP_HEARTBEAT_SCHEMA_V1
        || row.event_id.trim().is_empty()
    {
        return Err(LossError::Declaration);
    }
    let envelope = STANDARD
        .decode(row.envelope_base64)
        .map_err(|_| LossError::Declaration)?;
    if format!("{:x}", Sha256::digest(&envelope)) != row.envelope_sha256 {
        return Err(LossError::Digest);
    }
    let gap: ObservationGapHeartbeatV1 =
        serde_json::from_slice(&envelope).map_err(|_| LossError::Declaration)?;
    gap.validate().map_err(|_| LossError::Declaration)?;
    let stream = gap.producer.stream;
    if gap.channel != row.identity.channel
        || stream.producer_id.as_str() != row.identity.producer_id
        || stream.producer_epoch.as_str() != row.identity.producer_epoch
        || stream.stream_id.as_str() != row.identity.stream_id
        || gap.event_id.as_str() != row.event_id
        || gap.sequence != row.sequence
    {
        return Err(LossError::Declaration);
    }
    let loss = gap.loss_watermark;
    Ok((
        row.identity,
        Declaration {
            event_id: row.event_id,
            first_sequence: loss.first_sequence,
            last_sequence: loss.last_sequence,
            reason: loss.reason,
            envelope_sha256: row.envelope_sha256,
            envelope,
        },
    ))
}
