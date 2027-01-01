//! An operator/producer can disclose unavailable volatile evidence without
//! manufacturing a measurable range or borrowing a later bundle identity.
use super::*;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tier2TailNotice {
    pub channel: Tier2Channel,
    pub producer_id: String,
    pub producer_epoch: String,
    pub stream_id: String,
    pub cause: Tier2TailCause,
}
