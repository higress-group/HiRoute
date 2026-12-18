//! Shared deterministic manifest identity, excluding renewable manifest validity.

use prost::Message;
use sha2::{Digest, Sha256};

use crate::v1::{BundleManifest, BundleVersion};

/// Maximum protobuf message size for a GatewayControl response, excluding gRPC framing.
pub const MAX_CONTROL_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

pub fn manifest_sha256(manifest: &BundleManifest) -> [u8; 32] {
    let mut canonical = manifest.clone();
    canonical.validity = None;
    // Old Prost readers discard this TLS-delivered, PG-sealed extension before
    // recomputing the digest. Its immutable bundle revision pins the policy.
    canonical.upstream_capture_limits = None;
    if let Some(version) = canonical.version.as_mut() {
        version.bundle_sha256.clear();
    }
    Sha256::digest(canonical.encode_to_vec()).into()
}

pub fn same_version(left: &BundleVersion, right: &BundleVersion) -> bool {
    left.workspace_id == right.workspace_id
        && left.control_epoch == right.control_epoch
        && left.bundle_revision == right.bundle_revision
        && left.bundle_sha256 == right.bundle_sha256
}

pub fn decode_sync_response(
    bytes: &[u8],
) -> Result<crate::v1::SyncConfigResponse, prost::DecodeError> {
    crate::v1::SyncConfigResponse::decode(bytes)
}

pub fn encode_sync_response(response: &crate::v1::SyncConfigResponse) -> Vec<u8> {
    response.encode_to_vec()
}
