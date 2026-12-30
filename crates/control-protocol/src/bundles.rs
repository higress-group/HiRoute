//! Shared deterministic manifest identity, excluding renewable manifest validity.

use prost::Message;
use sha2::{Digest, Sha256};

use crate::v1::{BundleManifest, BundleVersion};

/// Maximum protobuf message size for a GatewayControl response, excluding gRPC framing.
pub const MAX_CONTROL_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

struct Sha256Sink {
    hash: Sha256,
    scratch: [u8; 64],
}

impl Sha256Sink {
    fn new() -> Self {
        Self {
            hash: Sha256::new(),
            scratch: [0; 64],
        }
    }

    fn finalize(self) -> [u8; 32] {
        self.hash.finalize().into()
    }
}

unsafe impl prost::bytes::BufMut for Sha256Sink {
    fn remaining_mut(&self) -> usize {
        usize::MAX
    }

    unsafe fn advance_mut(&mut self, cnt: usize) {
        assert!(cnt <= self.scratch.len());
        self.hash.update(&self.scratch[..cnt]);
    }

    fn chunk_mut(&mut self) -> &mut prost::bytes::buf::UninitSlice {
        prost::bytes::buf::UninitSlice::new(&mut self.scratch)
    }

    fn put_slice(&mut self, src: &[u8]) {
        self.hash.update(src);
    }

    fn put_u8(&mut self, n: u8) {
        self.hash.update([n]);
    }
}

pub fn manifest_sha256(manifest: &BundleManifest) -> [u8; 32] {
    // Exhaustive destructuring ensures any newly added BundleManifest field is
    // explicitly included or excluded from the canonical digest.
    let BundleManifest {
        version,
        validity: _,
        publication,
        pricing,
        native_network,
        credentials,
        write_hmac_key,
        previous_read_hmac_key,
        decision_source_credentials,
        key_spending,
        managed_content_capture_enabled,
        managed_upstream_capture_enabled,
        // Old Prost readers discard this TLS-delivered, PG-sealed extension before
        // recomputing the digest. Its immutable bundle revision pins the policy.
        upstream_capture_limits: _,
    } = manifest;

    let mut sink = Sha256Sink::new();
    if let Some(version) = version {
        let canonical_version = BundleVersion {
            workspace_id: version.workspace_id.clone(),
            control_epoch: version.control_epoch.clone(),
            bundle_revision: version.bundle_revision,
            bundle_sha256: Vec::new(),
        };
        prost::encoding::message::encode(1, &canonical_version, &mut sink);
    }
    if let Some(publication) = publication {
        prost::encoding::message::encode(3, publication, &mut sink);
    }
    if let Some(pricing) = pricing {
        prost::encoding::message::encode(4, pricing, &mut sink);
    }
    if let Some(native_network) = native_network {
        prost::encoding::message::encode(5, native_network, &mut sink);
    }
    for credential in credentials {
        prost::encoding::message::encode(6, credential, &mut sink);
    }
    if let Some(write_hmac_key) = write_hmac_key {
        prost::encoding::message::encode(7, write_hmac_key, &mut sink);
    }
    if let Some(previous_read_hmac_key) = previous_read_hmac_key {
        prost::encoding::message::encode(8, previous_read_hmac_key, &mut sink);
    }
    for source in decision_source_credentials {
        prost::encoding::message::encode(10, source, &mut sink);
    }
    if let Some(key_spending) = key_spending {
        prost::encoding::message::encode(11, key_spending, &mut sink);
    }
    if let Some(enabled) = managed_content_capture_enabled {
        prost::encoding::encode_key(12, prost::encoding::WireType::Varint, &mut sink);
        prost::encoding::encode_varint(u64::from(*enabled), &mut sink);
    }
    if let Some(enabled) = managed_upstream_capture_enabled {
        prost::encoding::encode_key(13, prost::encoding::WireType::Varint, &mut sink);
        prost::encoding::encode_varint(u64::from(*enabled), &mut sink);
    }
    sink.finalize()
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

pub fn usage_record_encoded_len(record: &crate::v1::UsageRecord) -> usize {
    record.encoded_len()
}

pub fn encode_usage_record_into(record: &crate::v1::UsageRecord, output: &mut Vec<u8>) {
    output.clear();
    output.reserve(record.encoded_len());
    record
        .encode(output)
        .expect("Vec<u8> encoding never runs out of capacity");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v1::{
        CredentialLease, DecisionSourceCredentials, HmacKey, SnapshotComponent,
        UpstreamCaptureLimitsV1, Validity,
    };

    fn reference_manifest_sha256(manifest: &BundleManifest) -> [u8; 32] {
        let mut canonical = manifest.clone();
        canonical.validity = None;
        canonical.upstream_capture_limits = None;
        if let Some(version) = canonical.version.as_mut() {
            version.bundle_sha256.clear();
        }
        Sha256::digest(canonical.encode_to_vec()).into()
    }

    #[test]
    fn streaming_manifest_sha256_matches_canonical_encoding_for_all_fields() {
        let sample = |content: Option<bool>, upstream: Option<bool>| BundleManifest {
            version: Some(BundleVersion {
                workspace_id: "ws/test".into(),
                control_epoch: "epoch-1".into(),
                bundle_revision: 42,
                bundle_sha256: vec![0xaa; 32],
            }),
            validity: Some(Validity {
                issued_at_unix_ms: 100,
                expires_at_unix_ms: 200,
            }),
            publication: Some(SnapshotComponent {
                schema_version: "v3".into(),
                sha256: vec![1; 32],
                payload: vec![2; 128],
            }),
            pricing: Some(SnapshotComponent {
                schema_version: "v1".into(),
                sha256: vec![3; 32],
                payload: vec![4; 64],
            }),
            native_network: Some(SnapshotComponent {
                schema_version: "v1".into(),
                sha256: vec![5; 32],
                payload: vec![6; 64],
            }),
            credentials: vec![CredentialLease {
                credential_ref: "ref-1".into(),
                key_id: "key-1".into(),
                generation: 7,
                authorization_header: "authorization".into(),
                authorization_value: b"Bearer secret".to_vec(),
                validity: Some(Validity {
                    issued_at_unix_ms: 10,
                    expires_at_unix_ms: 90,
                }),
            }],
            write_hmac_key: Some(HmacKey {
                key_epoch: 3,
                key: vec![7; 32],
                validity: Some(Validity {
                    issued_at_unix_ms: 10,
                    expires_at_unix_ms: 90,
                }),
            }),
            previous_read_hmac_key: Some(HmacKey {
                key_epoch: 2,
                key: vec![8; 32],
                validity: Some(Validity {
                    issued_at_unix_ms: 1,
                    expires_at_unix_ms: 50,
                }),
            }),
            decision_source_credentials: vec![DecisionSourceCredentials {
                source_id: "src-1".into(),
                source_lineage_digest: "sha256:00".into(),
                credential_refs: vec!["ref-1".into()],
            }],
            key_spending: Some(SnapshotComponent {
                schema_version: "v1".into(),
                sha256: vec![9; 32],
                payload: vec![10; 32],
            }),
            managed_content_capture_enabled: content,
            managed_upstream_capture_enabled: upstream,
            upstream_capture_limits: Some(UpstreamCaptureLimitsV1 {
                request_kib: 512,
                response_kib: 1024,
            }),
        };

        for content in [None, Some(false), Some(true)] {
            for upstream in [None, Some(false), Some(true)] {
                let manifest = sample(content, upstream);
                assert_eq!(
                    manifest_sha256(&manifest),
                    reference_manifest_sha256(&manifest),
                    "content={content:?} upstream={upstream:?}"
                );
            }
        }
        assert_eq!(
            manifest_sha256(&BundleManifest::default()),
            reference_manifest_sha256(&BundleManifest::default())
        );
    }
}
