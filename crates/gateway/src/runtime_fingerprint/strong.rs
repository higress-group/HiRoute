//! Key material is request-pinned and never serialized with recovery evidence.
use std::io::Read;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use super::RuntimeHash;
use crate::content_ref::ContentRef;
use crate::replay::ReplayStore;

#[derive(Clone, Default)]
pub(crate) enum FingerprintMode {
    #[default]
    Local,
    Shared(Arc<SharedKey>),
}

pub(crate) struct SharedKey {
    epoch: u64,
    bytes: Zeroizing<[u8; 32]>,
}

impl SharedKey {
    pub(super) fn epoch(&self) -> u64 {
        self.epoch
    }

    pub(super) fn bytes(&self) -> &[u8; 32] {
        &self.bytes
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FingerprintStamp {
    pub(crate) algorithm: FingerprintAlgorithm,
    pub(crate) input_version: u32,
    pub(crate) key_epoch: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) enum FingerprintAlgorithm {
    #[serde(rename = "hmac-sha256")]
    HmacSha256,
}

impl FingerprintMode {
    /// The caller admits the pinned generation's workspace/epoch and validity.
    /// Reading an old checkpoint requires a still-valid read generation; this
    /// constructor alone grants no write, migration or continuity authority.
    pub(crate) fn shared(key_epoch: u64, key: [u8; 32]) -> Self {
        Self::Shared(Arc::new(SharedKey {
            epoch: key_epoch,
            bytes: Zeroizing::new(key),
        }))
    }

    pub(crate) fn stamp(&self) -> Option<FingerprintStamp> {
        match self {
            Self::Local => None,
            Self::Shared(key) => Some(FingerprintStamp {
                algorithm: FingerprintAlgorithm::HmacSha256,
                input_version: 1,
                key_epoch: key.epoch,
            }),
        }
    }

    pub(crate) fn digest(&self, bytes: impl AsRef<[u8]>) -> [u8; 32] {
        RuntimeHash::with_mode_and_prefix(self, bytes).finalize()
    }

    pub(crate) fn reference(
        &self,
        replay: &ReplayStore,
        reference: &ContentRef,
    ) -> Option<[u8; 32]> {
        if matches!(self, Self::Local) {
            return replay.runtime_fingerprint(reference).ok();
        }
        let mut reader = replay.reader(reference).ok()?;
        let mut hash = RuntimeHash::with_mode(self);
        let mut buffer = [0; 16 * 1024];
        let mut length = 0u64;
        loop {
            let count = reader.read(&mut buffer).ok()?;
            if count == 0 {
                break;
            }
            length = length.checked_add(count as u64)?;
            hash.update(&buffer[..count]);
        }
        reader.verify_terminal().ok()?;
        (length == reference.byte_len()).then(|| hash.finalize())
    }

    pub(crate) fn bytes(&self, replay: Option<&ReplayStore>, bytes: &[u8]) -> [u8; 32] {
        match (self, replay) {
            (Self::Local, Some(replay)) => replay.runtime_bytes_fingerprint(bytes),
            _ => self.digest(bytes),
        }
    }
}

pub(crate) fn serialize_shared_stamp<S: serde::Serializer>(
    stamp: &Option<FingerprintStamp>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let stamp = stamp
        .filter(|stamp| stamp.input_version == 1)
        .ok_or_else(|| {
            serde::ser::Error::custom("Local or unsupported fingerprint is not durable evidence")
        })?;
    stamp.serialize(serializer)
}

pub(crate) fn deserialize_shared_stamp<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<FingerprintStamp>, D::Error> {
    let stamp = FingerprintStamp::deserialize(deserializer)?;
    if stamp.input_version != 1 {
        return Err(serde::de::Error::custom(
            "unsupported fingerprint input version",
        ));
    }
    Ok(Some(stamp))
}
