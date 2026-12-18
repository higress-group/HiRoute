//! Management's loss view is scoped by workspace, accounting epoch and retained PVC.
//! Counts are producer stream sequences. Possible tails have no numeric bounds.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::WorkspaceId;

#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Tier1StreamIdentityV1 {
    pub channel: String,
    pub producer_id: String,
    pub producer_epoch: String,
    pub stream_id: String,
}

#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Tier1LossAlertV1 {
    PossibleTail,
    Exact { ranges: Vec<(u64, u64)>, count: u64 },
}

#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Tier1LossCursorV1 {
    pub control_epoch: String,
    pub registration_id: i64,
    /// Present while continuing details inside this registration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<Tier1LossDetailCursorV1>,
}

#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Tier1LossDetailCursorV1 {
    pub projection_sha256: String,
    pub stream_index: usize,
    pub declaration_offset: usize,
    pub range_offset: usize,
}

#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Tier1LossStreamDetailV1 {
    pub declaration_offset: usize,
    pub declarations_total: usize,
    pub range_offset: usize,
    pub ranges_total: usize,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier1LossViewV1 {
    #[default]
    Tier1LossAlerts,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Tier1LossQueryV1 {
    pub view: Tier1LossViewV1,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<Tier1LossCursorV1>,
}

#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Tier1LossDeclarationV1 {
    pub event_id: String,
    pub first_sequence: u64,
    pub last_sequence: u64,
    pub reason: String,
    pub envelope_sha256: String,
}

#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Tier1LossStreamV1 {
    pub claim_uid: String,
    pub identity: Tier1StreamIdentityV1,
    /// Absent until an ordinary stream row exists in this accounting epoch.
    pub through_sequence: Option<u64>,
    pub declarations: Vec<Tier1LossDeclarationV1>,
    pub alerts: Vec<Tier1LossAlertV1>,
    /// Partial arrays are continued by page.next. Exact.count always remains the full count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<Tier1LossStreamDetailV1>,
}

#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Tier1LossPageV1 {
    pub workspace: WorkspaceId,
    pub control_epoch: String,
    pub streams: Vec<Tier1LossStreamV1>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<Tier1LossCursorV1>,
}
