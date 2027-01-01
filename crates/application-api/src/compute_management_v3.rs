//! Versioned source presentation. V2 operations keep their strict published response shape.
use crate::{ComputeManagedSourceViewV2, ComputeManagementRuntimeReadStateV2};
use hiroute_domain::{NativeNetworkModeV1, RevisionSetV1};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const LIST_COMPUTE_OPERATION_V3: &str = "ListComputeV3";
pub const GET_COMPUTE_OPERATION_V3: &str = "GetComputeV3";
pub const COMPUTE_MANAGEMENT_SNAPSHOT_SCHEMA_V3: &str = "hiroute.compute-management-snapshot/v3";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputeSubscriptionModeV1 {
    NativeBorrowed,
    CpaManaged,
}

/// Joined only to the same source revision; this presentation grants no access authority.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ComputeSubscriptionModeViewV1 {
    pub source_id: String,
    pub source_revision: u64,
    pub mode: ComputeSubscriptionModeV1,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ComputeManagementSnapshotV3 {
    pub schema: String,
    pub revisions: RevisionSetV1,
    pub runtime_state: ComputeManagementRuntimeReadStateV2,
    pub sources: Vec<ComputeManagedSourceViewV2>,
    /// Saved policy modes from the same source snapshot, when projected by the host.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub source_network_modes: BTreeMap<String, NativeNetworkModeV1>,
    pub subscription_modes: Vec<ComputeSubscriptionModeViewV1>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscription_api_links: Option<Vec<hiroute_domain::ComputeSubscriptionApiLinkV1>>,
}

impl ComputeManagementSnapshotV3 {
    /// Compatibility projection for the still-published ListCompute/GetCompute operations.
    pub fn into_v2(self) -> crate::ComputeManagementSnapshotV2 {
        crate::ComputeManagementSnapshotV2 {
            schema: crate::COMPUTE_MANAGEMENT_SNAPSHOT_SCHEMA_V2.into(),
            revisions: self.revisions,
            runtime_state: self.runtime_state,
            sources: self.sources,
        }
    }
}
