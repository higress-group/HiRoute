//! Management-only protected PG material. No SQLite store or Gateway key file.
use std::{io::Read, path::Path, sync::Arc};

use aes_gcm::{
    Aes256Gcm, KeyInit, Nonce,
    aead::{Aead, Payload},
};
use hiroute_domain::{CanonicalDigest, PortError, PortErrorCode, PortResult, ProtectedSecret};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use zeroize::Zeroizing;

/// High-entropy root supplied by the management deployment's protected input.
/// Encryption and fingerprints use separately derived keys. Never Debug/Serialize.
#[derive(Clone)]
pub struct SnapshotProtectionKey(Arc<ProtectedSecret>);

impl SnapshotProtectionKey {
    pub fn new(secret: ProtectedSecret) -> PortResult<Self> {
        if secret.expose().len() != 32 || secret.expose().iter().all(|b| *b == 0) {
            return Err(crypto());
        }
        Ok(Self(Arc::new(secret)))
    }

    pub fn read(path: &Path) -> PortResult<Self> {
        let resolved = std::fs::canonicalize(path).map_err(|_| crypto())?;
        let file =
            hiroute_platform::private_fs::open_regular_file(&resolved).map_err(|_| crypto())?;
        let mut bytes = Zeroizing::new(Vec::new());
        file.take(33)
            .read_to_end(&mut bytes)
            .map_err(|_| crypto())?;
        Self::new(ProtectedSecret::new(std::mem::take(&mut *bytes)).map_err(|_| crypto())?)
    }

    pub fn identity(&self) -> CanonicalDigest {
        CanonicalDigest::of_bytes(self.0.expose())
    }

    fn derive(&self, label: &[u8]) -> Zeroizing<[u8; 32]> {
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(self.0.expose())
            .expect("HMAC accepts a 32-byte key");
        mac.update(b"hiroute.management-snapshot-key/v1");
        mac.update(&(label.len() as u64).to_be_bytes());
        mac.update(label);
        Zeroizing::new(mac.finalize().into_bytes().into())
    }

    pub fn fingerprint(&self, secret: &ProtectedSecret) -> PortResult<CanonicalDigest> {
        let key = self.derive(b"provider-fingerprint");
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key.as_ref()).map_err(|_| crypto())?;
        mac.update(secret.expose());
        CanonicalDigest::parse(format!("sha256:{:x}", mac.finalize().into_bytes()))
            .map_err(|_| crypto())
    }

    /// Domain-separated Management-only envelope. Redis ACLs alone are not
    /// evidence that an event was admitted by the authenticated RPC handler.
    pub fn seal_billing_event(&self, stream: &str, payload: &[u8]) -> PortResult<Vec<u8>> {
        let aad = format!("hiroute.billing.shadow/v1\0{stream}");
        let (mut bytes, ciphertext) = self.seal(aad.as_bytes(), payload)?;
        bytes.extend(ciphertext);
        Ok(bytes)
    }

    pub fn open_billing_event(&self, stream: &str, bytes: &[u8]) -> PortResult<ProtectedSecret> {
        let aad = format!("hiroute.billing.shadow/v1\0{stream}");
        let (nonce, ciphertext) = bytes.split_at_checked(12).ok_or_else(crypto)?;
        self.open(aad.as_bytes(), nonce, ciphertext)
    }

    pub(crate) fn seal(&self, aad: &[u8], bytes: &[u8]) -> PortResult<(Vec<u8>, Vec<u8>)> {
        let key = self.derive(b"pg-aes-256-gcm");
        let cipher = Aes256Gcm::new_from_slice(key.as_ref()).map_err(|_| crypto())?;
        let mut nonce = vec![0; 12];
        getrandom::fill(&mut nonce).map_err(|_| crypto())?;
        let ciphertext = cipher
            .encrypt(Nonce::from_slice(&nonce), Payload { msg: bytes, aad })
            .map_err(|_| crypto())?;
        Ok((nonce, ciphertext))
    }

    pub(crate) fn open(
        &self,
        aad: &[u8],
        nonce: &[u8],
        ciphertext: &[u8],
    ) -> PortResult<ProtectedSecret> {
        if nonce.len() != 12 {
            return Err(crypto());
        }
        let key = self.derive(b"pg-aes-256-gcm");
        let cipher = Aes256Gcm::new_from_slice(key.as_ref()).map_err(|_| crypto())?;
        ProtectedSecret::new(
            cipher
                .decrypt(
                    Nonce::from_slice(nonce),
                    Payload {
                        msg: ciphertext,
                        aad,
                    },
                )
                .map_err(|_| crypto())?,
        )
        .map_err(|_| crypto())
    }
}

fn crypto() -> PortError {
    PortError::new(PortErrorCode::Crypto, "snapshot.protected_material")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ciphertext_binds_key_workspace_generation_and_never_equals_plaintext() {
        let key = SnapshotProtectionKey::new(ProtectedSecret::new(vec![7; 32]).unwrap()).unwrap();
        let other = SnapshotProtectionKey::new(ProtectedSecret::new(vec![8; 32]).unwrap()).unwrap();
        let input = ProtectedSecret::new(b"protected-provider-key".to_vec()).unwrap();
        let (nonce, ciphertext) = key
            .seal(b"workspace/credential/generation-1", input.expose())
            .unwrap();
        assert_ne!(ciphertext, input.expose());
        assert_eq!(
            key.open(b"workspace/credential/generation-1", &nonce, &ciphertext)
                .unwrap()
                .expose(),
            input.expose()
        );
        assert!(
            key.open(
                b"other-workspace/credential/generation-1",
                &nonce,
                &ciphertext
            )
            .is_err()
        );
        assert!(
            key.open(b"workspace/credential/generation-2", &nonce, &ciphertext)
                .is_err()
        );
        assert!(
            other
                .open(b"workspace/credential/generation-1", &nonce, &ciphertext)
                .is_err()
        );
        assert!(SnapshotProtectionKey::new(ProtectedSecret::new(vec![0; 32]).unwrap()).is_err());
        assert_ne!(
            key.fingerprint(&input).unwrap(),
            other.fingerprint(&input).unwrap()
        );
    }
}
