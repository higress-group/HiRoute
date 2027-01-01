//! Existing frozen payloads; this module defines no new network protocol.
use super::*;
use hiroute_control_protocol::v1::BundleVersion;
use hiroute_integrations::gateway::{
    project_content_payload, project_gap_payload, project_lifecycle_payload,
};
use prost::Message;

// Keep projected records inline while receiving a bounded batch, avoiding an extra allocation per record.
#[allow(clippy::large_enum_variant)]
pub(super) enum Payload {
    Content(ConversationContentEnvelopeV1),
    Lifecycle(LifecycleFactEnvelopeV2),
    Gap(ObservationGapHeartbeatV1),
}

/// Construct only through the strict Gateway→Product projection. The source
/// bundle is authenticated separately against retained PG material before use.
pub struct Tier2Record {
    pub(super) source: BundleVersion,
    pub(super) payload: Payload,
    pub(super) digest: CanonicalDigest,
    bytes: usize,
    channel: Tier2Channel,
}
impl Tier2Record {
    pub fn from_gateway_payload(bytes: &[u8], source: BundleVersion) -> Result<Self, Error> {
        #[derive(serde::Deserialize)]
        struct Header {
            schema_version: String,
            channel: String,
        }
        let header: Header = serde_json::from_slice(bytes).map_err(|_| Error::InvalidQuery)?;
        let channel = match header.channel.as_str() {
            "conversation_content" => Tier2Channel::ConversationContent,
            "lifecycle" => Tier2Channel::Lifecycle,
            _ => return Err(Error::InvalidQuery),
        };
        let payload = if header.schema_version == OBSERVATION_GAP_HEARTBEAT_SCHEMA_V1 {
            Payload::Gap(
                project_gap_payload(bytes, channel.as_str()).map_err(|_| Error::InvalidQuery)?,
            )
        } else {
            match channel {
                Tier2Channel::ConversationContent => Payload::Content(
                    project_content_payload(bytes).map_err(|_| Error::InvalidQuery)?,
                ),
                Tier2Channel::Lifecycle => Payload::Lifecycle(
                    project_lifecycle_payload(bytes).map_err(|_| Error::InvalidQuery)?,
                ),
            }
        };
        if source.workspace_id.is_empty()
            || source.control_epoch.is_empty()
            || source.bundle_revision == 0
            || source.bundle_sha256.len() != 32
        {
            return Err(Error::InvalidQuery);
        }
        let encoded_bytes = bytes
            .len()
            .checked_add(source.encoded_len())
            .ok_or(Error::InvalidQuery)?;
        let record = Self {
            source,
            payload,
            digest: CanonicalDigest::of_bytes(bytes),
            bytes: encoded_bytes,
            channel,
        };
        if record
            .workspace()
            .is_some_and(|ws| ws.as_str() != record.source.workspace_id)
        {
            return Err(Error::Unauthorized);
        }
        Ok(record)
    }
    pub fn channel(&self) -> Tier2Channel {
        self.channel
    }
    pub fn source(&self) -> &BundleVersion {
        &self.source
    }
    pub fn encoded_bytes(&self) -> usize {
        self.bytes
    }
    pub fn stream(&self) -> &ObservationStreamV1 {
        match &self.payload {
            Payload::Content(e) => &e.producer.stream,
            Payload::Lifecycle(e) => &e.producer.stream,
            Payload::Gap(e) => &e.producer.stream,
        }
    }
    pub(super) fn sequence(&self) -> u64 {
        match &self.payload {
            Payload::Content(e) => e.sequence,
            Payload::Lifecycle(e) => e.sequence,
            Payload::Gap(e) => e.sequence,
        }
    }
    pub(super) fn event_id(&self) -> &str {
        match &self.payload {
            Payload::Content(e) => e.event_id.as_str(),
            Payload::Lifecycle(e) => e.event_id.as_str(),
            Payload::Gap(e) => e.event_id.as_str(),
        }
    }
    pub(super) fn workspace(&self) -> Option<&WorkspaceId> {
        match &self.payload {
            Payload::Content(e) => Some(&e.correlation.workspace_id),
            Payload::Lifecycle(e) => Some(&e.correlation.workspace_id),
            Payload::Gap(_) => None,
        }
    }
    pub(super) fn request_id(&self) -> Option<&str> {
        match &self.payload {
            Payload::Content(e) => Some(e.correlation.request_id.as_str()),
            Payload::Lifecycle(e) => Some(e.correlation.request_id.as_str()),
            Payload::Gap(_) => None,
        }
    }
    pub(super) fn session_id(&self) -> Option<&str> {
        match &self.payload {
            Payload::Content(e) => Some(e.correlation.conversation_id.as_str()),
            Payload::Lifecycle(e) => Some(e.correlation.conversation_id.as_str()),
            Payload::Gap(_) => None,
        }
    }
    pub(super) fn loss(&self) -> Option<(u64, u64, &str)> {
        match &self.payload {
            Payload::Content(e) => e
                .loss_watermark
                .as_ref()
                .map(|v| (v.first_sequence, v.last_sequence, v.reason.as_str())),
            Payload::Lifecycle(e) => e
                .loss_watermark
                .as_ref()
                .map(|v| (v.first_sequence, v.last_sequence, v.reason.as_str())),
            Payload::Gap(e) => Some((
                e.loss_watermark.first_sequence,
                e.loss_watermark.last_sequence,
                e.loss_watermark.reason.as_str(),
            )),
        }
    }
}
