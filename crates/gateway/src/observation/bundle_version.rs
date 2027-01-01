use serde::{Deserialize, Serialize};

/// Request-frozen identity only; never a configuration recovery payload.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RequestBundleVersion {
    pub workspace_id: String,
    pub control_epoch: String,
    pub bundle_revision: u64,
    pub bundle_sha256: Vec<u8>,
}

impl From<&hiroute_control_protocol::v1::BundleVersion> for RequestBundleVersion {
    fn from(value: &hiroute_control_protocol::v1::BundleVersion) -> Self {
        Self {
            workspace_id: value.workspace_id.clone(),
            control_epoch: value.control_epoch.clone(),
            bundle_revision: value.bundle_revision,
            bundle_sha256: value.bundle_sha256.clone(),
        }
    }
}

impl RequestBundleVersion {
    pub(super) fn accounted_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.workspace_id.len()
            + self.control_epoch.len()
            + self.bundle_sha256.len()
    }
}
