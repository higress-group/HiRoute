//! Assemble T12 authority from a management-owned view of mounts and producer registrations.
//! Both inputs must come from trusted management state for the same fenced snapshot.

use std::collections::HashMap;

use super::{InvalidAssignment, UsageAuthority, WalClaim, WalProducer};
use crate::WorkloadIdentity;

/// Immutable PVC UID in the accounting generation in which management admitted the binding.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct WalVolume {
    pub workspace_id: String,
    pub control_epoch: String,
    pub claim_uid: String,
}

/// Current exclusive holder, independently established by the management mount owner.
pub struct WalMount {
    pub volume: WalVolume,
    pub holder: WorkloadIdentity,
}

/// Original producer coordinates and their volume of record, as registered by management.
pub struct ProducerBinding {
    pub volume: WalVolume,
    pub producer: WalProducer,
}

impl UsageAuthority {
    /// A live snapshot names the current process for each admitted volume. The
    /// reviewed holder can replay original producers from that same volume.
    pub fn from_live_registrations(
        workspace_id: String,
        control_epoch: String,
        mounts: Vec<WalMount>,
        bindings: Vec<ProducerBinding>,
        sessions: HashMap<String, String>,
    ) -> Result<Self, InvalidAssignment> {
        if sessions.len() != mounts.len()
            || mounts.iter().any(|mount| {
                sessions
                    .get(&mount.volume.claim_uid)
                    .is_none_or(String::is_empty)
            })
        {
            return Err(InvalidAssignment);
        }
        Self::from_management_registrations(workspace_id, control_epoch, mounts, bindings)
            .map(|authority| authority.bind_sessions(sessions))
    }

    /// Join by exact workspace, accounting epoch and PVC UID. The active scope comes
    /// independently from management recovery. An unmatched binding or ambiguous
    /// assignment rejects the entire snapshot. An empty snapshot grants no producers.
    pub fn from_management_registrations(
        workspace_id: String,
        control_epoch: String,
        mounts: Vec<WalMount>,
        bindings: Vec<ProducerBinding>,
    ) -> Result<Self, InvalidAssignment> {
        let mut volumes = HashMap::new();
        for mount in mounts {
            if mount.volume.workspace_id != workspace_id
                || mount.volume.control_epoch != control_epoch
            {
                return Err(InvalidAssignment);
            }
            if volumes
                .insert(mount.volume, (mount.holder, Vec::new()))
                .is_some()
            {
                return Err(InvalidAssignment);
            }
        }
        for binding in bindings {
            let (_, producers) = volumes.get_mut(&binding.volume).ok_or(InvalidAssignment)?;
            producers.push(binding.producer);
        }
        let claims = volumes
            .into_iter()
            .map(|(volume, (holder, producers))| WalClaim {
                claim_uid: volume.claim_uid,
                holder,
                producers,
            })
            .collect();
        Self::new(workspace_id, control_epoch, claims)
    }
}
