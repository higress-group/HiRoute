use super::{SessionDeletionOutcomeV1, SessionDeletionPreviewV1};
use crate::{CanonicalDigest, WorkspaceId};
use serde::{Deserialize, Serialize};
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedScopeDeletionV2 {
    pub workspace_id: WorkspaceId,
    pub task_id: String,
    pub run_id: String,
    pub visibility_generation: u64,
    pub reference_count: u64,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionDeletionPreviewV2 {
    pub session: SessionDeletionPreviewV1,
    pub through_ms: i64,
    pub managed_scopes: Vec<ManagedScopeDeletionV2>,
    pub change_digest: CanonicalDigest,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SessionDeletionOutcomeV2 {
    pub session: SessionDeletionOutcomeV1,
    pub managed_native_cleanup_pending: bool,
    pub managed_object_cleanup_pending: bool,
    /// Store-wide ordinary blob GC backlog; may include earlier deletion jobs.
    pub object_cleanup_pending: bool,
    /// Omitted by original local deployments and historical stored outcomes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub distributed_cleanup: Option<DistributedSessionDeletionProgressV1>,
}

/// Enterprise cleanup phases are independent: a committed local deletion does
/// not prove a Redis receipt or clearance of a disconnected in-memory mirror.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DistributedSessionDeletionProgressV1 {
    pub control_epoch: String,
    pub operation_id: String,
    pub deletion_sequence: u64,
    pub session_generation: u64,
    pub local_committed: bool,
    pub shared_cleanup_complete: bool,
    pub replica_cleanup_pending: u64,
    pub all_cleanup_complete: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    /// Frozen v0.6.5 local response shape (5ff9126ad88e); the enterprise-only
    /// optional progress must not add a null field to original deployments.
    #[test]
    fn original_local_deletion_outcome_keeps_its_wire_shape() {
        let old = r#"{"session":{"new_store_revision":4,"garbage_collected_blobs":0},"managed_native_cleanup_pending":false,"managed_object_cleanup_pending":false,"object_cleanup_pending":false}"#;
        let outcome: SessionDeletionOutcomeV2 = serde_json::from_str(old).unwrap();
        assert!(outcome.distributed_cleanup.is_none());
        assert_eq!(
            serde_json::to_value(outcome).unwrap(),
            serde_json::from_str::<serde_json::Value>(old).unwrap()
        );
    }
}
