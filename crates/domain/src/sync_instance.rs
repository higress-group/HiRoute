//! Management's workspace-scoped view of the last successful configuration sync.
use serde::Serialize;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncInstanceStatus {
    Unconfirmed,
    Contacted,
    Unknown,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct SyncInstanceView {
    pub namespace: String,
    pub service_account: String,
    pub pod_name: String,
    pub pod_uid: String,
    pub process_epoch: String,
    pub target_control_epoch: String,
    pub target_revision: Option<u64>,
    // The confirmation and deletion cursors belong to this session's epoch.
    pub control_epoch: String,
    pub confirmed_revision: Option<u64>,
    pub delivered_through: u64,
    pub cleared_through: u64,
    pub last_contact_at_ms: u64,
    pub status: SyncInstanceStatus,
}
