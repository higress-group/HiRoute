//! Content-free billing evidence. Management stamps the authenticated source;
//! Gateway never supplies a serialized identity envelope for persistence.
use hiroute_domain::{ExecutionPricingEvidenceV1, KeySpendUsageV1};
use serde::{Deserialize, Serialize};

pub const MAX_EVENT_BYTES: usize = 64 * 1024;
pub const MAX_ENVELOPE_BYTES: usize = MAX_EVENT_BYTES + 4096;
pub const SHADOW_HEADER: &str = "hiroute-billing-shadow";
pub const SHADOW_VERSION: &str = "v1";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallKind {
    Model,
    Classification,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum BillingKind {
    Intent,
    Unsent,
    Unknown,
    Usage(KeySpendUsageV1),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BillingEvent {
    pub request_id: String,
    pub attempt_id: String,
    pub session_id: Option<String>,
    pub occurred_at_ms: i64,
    pub model: String,
    pub provider_id: String,
    pub provider_request_id: Option<String>,
    pub usage_complete: bool,
    pub key_id: Option<String>,
    pub reservation_id: Option<String>,
    pub pricing: Option<ExecutionPricingEvidenceV1>,
    pub call: CallKind,
    pub kind: BillingKind,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthenticatedBillingEvent {
    pub version: u32,
    pub workspace_id: String,
    pub control_epoch: String,
    pub node_id: String,
    pub process_epoch: String,
    pub node_generation: u64,
    pub bundle_revision: u64,
    pub event: BillingEvent,
}

fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 512
        && !value.chars().any(|c| c.is_control() || c.is_whitespace())
}

impl BillingEvent {
    fn valid(&self) -> bool {
        self.occurred_at_ms > 0
            && [&self.request_id, &self.attempt_id, &self.provider_id]
                .into_iter()
                .all(|id| identifier(id))
            && !self.model.trim().is_empty()
            && self.model.len() <= 512
            && !self.model.chars().any(char::is_control)
            && [&self.session_id, &self.key_id, &self.reservation_id]
                .into_iter()
                .flatten()
                .all(|id| identifier(id))
            && self.provider_request_id.as_ref().is_none_or(|id| {
                !id.is_empty()
                    && id.len() <= 256
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
            })
            && self.pricing.as_ref().is_none_or(|p| p.validate().is_ok())
            && (!self.usage_complete
                || matches!(&self.kind, BillingKind::Usage(u) if u.input_tokens.is_some() && u.output_tokens.is_some()))
    }

    pub fn encode(&self) -> Option<Vec<u8>> {
        self.valid()
            .then(|| serde_json::to_vec(self).ok())
            .flatten()
            .filter(|b| b.len() <= MAX_EVENT_BYTES)
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() > MAX_EVENT_BYTES {
            return None;
        }
        serde_json::from_slice::<Self>(bytes)
            .ok()
            .filter(Self::valid)
    }
}

impl AuthenticatedBillingEvent {
    fn valid(&self) -> bool {
        self.version == 1
            && self.bundle_revision > 0
            && self.node_generation > 0
            && self.node_id.len() == 64
            && self
                .node_id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            && identifier(&self.workspace_id)
            && identifier(&self.control_epoch)
            && identifier(&self.process_epoch)
            && self.process_epoch.len() <= 256
            && self.event.encode().is_some()
    }

    pub fn encode(&self) -> Option<Vec<u8>> {
        self.valid()
            .then(|| serde_json::to_vec(self).ok())
            .flatten()
            .filter(|b| b.len() <= MAX_ENVELOPE_BYTES)
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() > MAX_ENVELOPE_BYTES {
            return None;
        }
        serde_json::from_slice::<Self>(bytes)
            .ok()
            .filter(Self::valid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn billing_scope_is_stamped_separately_and_incomplete_is_not_zero() {
        let mut e = BillingEvent {
            request_id: "request".into(),
            attempt_id: "attempt".into(),
            session_id: None,
            occurred_at_ms: 1,
            model: "model".into(),
            provider_id: "provider".into(),
            provider_request_id: None,
            key_id: None,
            reservation_id: None,
            pricing: None,
            call: CallKind::Model,
            kind: BillingKind::Unknown,
            usage_complete: false,
        };
        assert_eq!(BillingEvent::decode(&e.encode().unwrap()).unwrap(), e);
        let mut forged = serde_json::to_value(&e).unwrap();
        forged["workspace_id"] = "another".into();
        assert!(BillingEvent::decode(&serde_json::to_vec(&forged).unwrap()).is_none());
        e.usage_complete = true;
        assert!(e.encode().is_none());
        e.kind = BillingKind::Usage(KeySpendUsageV1 {
            input_tokens: Some(0),
            output_tokens: Some(0),
            ..Default::default()
        });
        assert!(e.encode().is_some());
        e.provider_request_id = Some("bad\nheader".into());
        assert!(e.encode().is_none());
        assert!(BillingEvent::decode(&vec![0; MAX_EVENT_BYTES + 1]).is_none());
    }
}
