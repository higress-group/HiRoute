//! Node keys remain private to their process or explicitly selected identity directory.
use super::ManagementChannelError;
use hiroute_platform::{durable, private_fs};
use rcgen::{CertificateParams, KeyPair};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};
use zeroize::Zeroizing;

pub(super) const MAX_IDENTITY_BYTES: u64 = 128 * 1024;

pub(super) struct NodeKey {
    pub key: KeyPair,
    pub node_id: String,
    pub csr_der: Vec<u8>,
}

impl NodeKey {
    pub fn generate() -> Result<Self, ManagementChannelError> {
        Self::from_key(KeyPair::generate().map_err(|_| ManagementChannelError::IdentityInvalid)?)
    }
    pub fn from_pem(pem: &str) -> Result<Self, ManagementChannelError> {
        Self::from_key(KeyPair::from_pem(pem).map_err(|_| ManagementChannelError::IdentityInvalid)?)
    }
    fn from_key(key: KeyPair) -> Result<Self, ManagementChannelError> {
        let node_id = Sha256::digest(key.public_key_der())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let csr = CertificateParams::new(Vec::<String>::new())
            .map_err(|_| ManagementChannelError::IdentityInvalid)?
            .serialize_request(&key)
            .map_err(|_| ManagementChannelError::IdentityInvalid)?;
        Ok(Self {
            key,
            node_id,
            csr_der: csr.der().to_vec(),
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SavedIdentity {
    pub version: u32,
    pub origin: String,
    pub private_key_pem: String,
    pub workspace_id: Option<String>,
    pub certificate_pem: Option<String>,
    pub expires_at_ms: Option<u64>,
}
impl Drop for SavedIdentity {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.private_key_pem.zeroize();
    }
}

pub(super) struct IdentityDirectory {
    path: PathBuf,
    _lock: File,
}
impl IdentityDirectory {
    pub fn open(path: &Path) -> Result<Self, ManagementChannelError> {
        private_fs::prepare_storage_directory(path)
            .map_err(|_| ManagementChannelError::IdentityStorage)?;
        let lock_path = path.join("identity.lock");
        match durable::write_private_new(&lock_path, b"") {
            Ok(()) => durable::directory_barrier(path)
                .map_err(|_| ManagementChannelError::IdentityStorage)?,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
            Err(_) => return Err(ManagementChannelError::IdentityStorage),
        }
        let lock = private_fs::open_private_file(&lock_path)
            .map_err(|_| ManagementChannelError::IdentityStorage)?;
        private_fs::verify_single_link(&lock)
            .map_err(|_| ManagementChannelError::IdentityStorage)?;
        fs2::FileExt::try_lock_exclusive(&lock)
            .map_err(|_| ManagementChannelError::IdentityInUse)?;
        Ok(Self {
            path: path.to_owned(),
            _lock: lock,
        })
    }
    pub fn load(&self) -> Result<Option<SavedIdentity>, ManagementChannelError> {
        let path = self.path.join("node.json");
        let file = match private_fs::open_private_file(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(ManagementChannelError::IdentityStorage),
        };
        private_fs::verify_single_link(&file)
            .map_err(|_| ManagementChannelError::IdentityStorage)?;
        let mut bytes = Zeroizing::new(Vec::new());
        file.take(MAX_IDENTITY_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| ManagementChannelError::IdentityStorage)?;
        if bytes.len() as u64 > MAX_IDENTITY_BYTES {
            return Err(ManagementChannelError::IdentityInvalid);
        }
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| ManagementChannelError::IdentityInvalid)
    }
    pub fn save(&self, state: &SavedIdentity) -> Result<(), ManagementChannelError> {
        let bytes = Zeroizing::new(
            serde_json::to_vec(state).map_err(|_| ManagementChannelError::IdentityInvalid)?,
        );
        durable::write_private_atomic(&self.path.join("node.json"), &bytes)
            .map_err(|_| ManagementChannelError::IdentityStorage)
    }
}
