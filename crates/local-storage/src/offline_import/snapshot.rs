//! Capture stopped stores without opening SQLite on the source volume.
use super::DatabaseRole;
use crate::{BackupSet, LocalStorageError, migrations::LATEST_SCHEMA_VERSION};
use hiroute_platform::private_fs::{self, FileMode, OwnedDirectory};
use std::{
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
    time::SystemTime,
};
use zeroize::Zeroizing;

pub(super) struct StoppedRoot {
    pub path: PathBuf,
    directory_id: [u64; 2],
    lock: File,
}

impl StoppedRoot {
    pub fn acquire(path: &Path) -> Result<Self, LocalStorageError> {
        let directory_id = private_fs::directory_identity(path)?;
        let path = path.canonicalize()?;
        // The daemon owns this exact inode for the lifetime of its storage set.
        // Require an existing lock so an empty/wrong path is never initialized.
        let lock = private_fs::open_regular_file(&path.join("startup.lock"))?;
        private_fs::verify_single_link(&lock)?;
        fs2::FileExt::try_lock_exclusive(&lock)?;
        let root = Self {
            path,
            directory_id,
            lock,
        };
        root.recheck()?;
        for name in [
            hiroute_host_runtime::STORAGE_RECOVERY_FILE,
            "migration-set",
            "observation.upgrade.json",
            "observation.v5-target",
            ".observation.format6-reset.json",
        ] {
            if entry_present(&root.path.join(name))? {
                return Err(LocalStorageError::InvalidData);
            }
        }
        Ok(root)
    }

    pub fn recheck(&self) -> Result<(), LocalStorageError> {
        let current = private_fs::open_regular_file(&self.path.join("startup.lock"))?;
        if private_fs::directory_identity(&self.path)? != self.directory_id
            || identity(&current)? != identity(&self.lock)?
        {
            return Err(LocalStorageError::InvalidData);
        }
        Ok(())
    }
}

#[cfg(unix)]
fn identity(file: &File) -> io::Result<[u64; 2]> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata()?;
    Ok([meta.dev(), meta.ino()])
}

#[cfg(windows)]
fn identity(file: &File) -> io::Result<[u64; 2]> {
    let (volume, index) = hiroute_platform::windows::security::file_identity(file)?;
    Ok([volume.into(), index])
}

#[derive(PartialEq)]
pub(super) struct FileStamp {
    identity: [u64; 2],
    size: u64,
    modified: SystemTime,
}

impl FileStamp {
    pub(super) fn read(file: &File) -> io::Result<Self> {
        private_fs::verify_single_link(file)?;
        let meta = file.metadata()?;
        Ok(Self {
            identity: identity(file)?,
            size: meta.len(),
            modified: meta.modified()?,
        })
    }
}

fn optional_file(path: &Path) -> Result<Option<File>, LocalStorageError> {
    match private_fs::open_regular_file(path) {
        Ok(file) => Ok(Some(file)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn entry_present(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

pub(super) struct Scratch(OwnedDirectory);

impl Drop for Scratch {
    fn drop(&mut self) {
        // A killed process can leave private scratch. Every retry starts with a
        // fresh directory, so partial copies are never used as import evidence.
        let _ = self.0.remove();
    }
}

impl Scratch {
    pub fn copy_from(source: &StoppedRoot, parent: &Path) -> Result<Self, LocalStorageError> {
        private_fs::directory_identity(parent)?;
        let parent = parent.canonicalize()?;
        if parent.starts_with(&source.path) {
            return Err(LocalStorageError::InvalidData);
        }
        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce).map_err(|_| LocalStorageError::Crypto)?;
        let name = format!(
            ".hiroute-offline-import-{:032x}",
            u128::from_be_bytes(nonce)
        );
        let scratch = Self(OwnedDirectory::create(&parent.join(name))?);
        let mut captured = Vec::new();
        for group in ["live", "observation"] {
            private_fs::directory_identity(&source.path.join(group))?;
            private_fs::create_directory(&scratch.path().join(group))?;
        }
        for role in DatabaseRole::ALL {
            let base = role.relative_path();
            for suffix in ["", "-wal", "-journal"] {
                let name = format!("{base}{suffix}");
                let path = source.path.join(&name);
                let Some(mut input) = optional_file(&path)? else {
                    if suffix.is_empty() {
                        return Err(LocalStorageError::InvalidData);
                    }
                    captured.push((path, None));
                    continue;
                };
                let stamp = FileStamp::read(&input)?;
                // Rollback recovery can require writes. Leave a stopped source with a
                // nonempty rollback journal to its own matching recovery procedure.
                if suffix == "-journal" {
                    if stamp.size != 0 {
                        return Err(LocalStorageError::InvalidData);
                    }
                } else {
                    let mut output =
                        private_fs::create_file(&scratch.path().join(name), FileMode::Data)?;
                    if io::copy(&mut input, &mut output)? != stamp.size {
                        return Err(LocalStorageError::InvalidData);
                    }
                }
                captured.push((path, Some(stamp)));
            }
        }
        for (path, before) in captured {
            let after = optional_file(&path)?
                .as_ref()
                .map(FileStamp::read)
                .transpose()?;
            if before != after {
                return Err(LocalStorageError::InvalidData);
            }
        }
        source.recheck()?;
        Ok(scratch)
    }

    pub fn path(&self) -> &Path {
        self.0.path()
    }
}

pub(super) fn observation_key(root: &Path) -> Result<Zeroizing<[u8; 32]>, LocalStorageError> {
    let mut file = private_fs::open_private_file(&root.join("observation-hmac-key"))?;
    private_fs::verify_single_link(&file)?;
    if file.metadata()?.len() != 32 {
        return Err(LocalStorageError::Locked);
    }
    let mut bytes = Zeroizing::new([0; 32]);
    file.read_exact(&mut *bytes)?;
    if file.read(&mut [0u8; 1])? != 0 {
        return Err(LocalStorageError::Locked);
    }
    Ok(bytes)
}

pub(super) fn check_backup_group(
    storage: &Path,
    stores: &[super::DatabaseManifest],
    secret_key_id: &str,
) -> Result<(), LocalStorageError> {
    let backup = crate::upgrade_backup_root(storage)?;
    if !entry_present(&backup)? {
        return Ok(());
    }
    private_fs::directory_identity(&backup)?;
    // Never reconcile an interrupted manifest publication during export.
    if fs::read_dir(&backup)?.any(|entry| {
        entry.map_or(true, |e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(".backup-set.manifest.")
        })
    }) {
        return Err(LocalStorageError::InvalidData);
    }
    let expected = BackupSet::completed_current_sources(&backup, LATEST_SCHEMA_VERSION)?
        .ok_or(LocalStorageError::InvalidData)?;
    if expected[2].key_id.as_deref() != Some(secret_key_id)
        || expected
            .iter()
            .zip(stores)
            .any(|(record, store)| record.store_uuid != store.store_id)
    {
        return Err(LocalStorageError::InvalidData);
    }
    Ok(())
}
