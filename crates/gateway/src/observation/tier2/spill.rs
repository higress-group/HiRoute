//! Exclusive, disposable Content backing for enterprise observation workers.
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use hiroute_diagnostics::files::{PrivateDir, WRITER_LOCK_FILE};
use hiroute_platform::private_fs;
use thiserror::Error;

use crate::replay::{MAX_CONTENT_SEGMENTS, OverflowFactory, OverflowQuota, ReplayError};

pub const CONTENT_EMPTY_DIR_BYTES: usize = 512 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
pub struct ContentSpillRecovery {
    pub discarded_directories: usize,
    pub discarded_file_bytes: u64,
    /// A replaced process or emptyDir can lose data beyond every observed file.
    pub possible_tail_gap: bool,
}

#[derive(Debug, Error)]
pub enum ContentSpillError {
    #[error("Content emptyDir must be exclusive and separate from Tier 1 WAL and Replay")]
    InvalidRoot,
    #[error("Content emptyDir contains unsafe or unreclaimed prior-process scratch")]
    RecoveryPending,
    #[error("Content emptyDir operation failed")]
    Io(#[from] std::io::Error),
    #[error("Content emptyDir backing failed")]
    Backing(#[from] ReplayError),
}

/// Construct once during background/startup assembly, before admitting traffic.
/// Payload encoding, backing IO and reclamation stay in the existing workers.
pub struct Tier2ContentSpill {
    root: PathBuf,
    factory: OverflowFactory,
    recovery: ContentSpillRecovery,
}

impl Tier2ContentSpill {
    #[cfg(test)]
    pub(crate) fn open(root: &Path, tier1_root: &Path) -> Result<Self, ContentSpillError> {
        let replay = root
            .parent()
            .ok_or(ContentSpillError::InvalidRoot)?
            .join("replay");
        Self::open_isolated(root, tier1_root, &replay)
    }

    pub fn open_isolated(
        root: &Path,
        tier1_root: &Path,
        replay_root: &Path,
    ) -> Result<Self, ContentSpillError> {
        let root = canonical_target(root)?;
        let tier1_root = resolved_target(tier1_root)?;
        let replay_root = resolved_target(replay_root)?;
        if overlaps(&root, &tier1_root)?
            || overlaps(&root, &replay_root)?
            || overlaps(&tier1_root, &replay_root)?
        {
            return Err(ContentSpillError::InvalidRoot);
        }
        // The root-level lock covers startup orphan disposal and every clone of
        // the factory, including ranges surviving their original request.
        let directory =
            PrivateDir::open_or_create(&root).map_err(|_| ContentSpillError::InvalidRoot)?;
        let identity = directory
            .storage_identity()
            .map_err(|_| ContentSpillError::InvalidRoot)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let metadata = fs::symlink_metadata(&root)?;
            if metadata.uid() != rustix::process::geteuid().as_raw()
                || metadata.permissions().mode() & 0o077 != 0
            {
                return Err(ContentSpillError::InvalidRoot);
            }
        }
        let lock = directory
            .open_lock(WRITER_LOCK_FILE)
            .map_err(|_| ContentSpillError::InvalidRoot)?;
        lock.try_lock_exclusive()
            .map_err(|_| ContentSpillError::InvalidRoot)?;
        let factory = OverflowFactory::open_content_root(
            &root,
            Arc::new(lock),
            OverflowQuota::new(CONTENT_EMPTY_DIR_BYTES),
            identity,
        )?;
        let (recovery, orphans) = inspect_orphans(&root)?;
        for (name, expected) in orphans {
            factory.discard_content_orphan(&name, expected)?;
        }
        directory
            .recheck_identity()
            .map_err(|_| ContentSpillError::InvalidRoot)?;
        if private_fs::directory_identity(&root)? != identity {
            return Err(ContentSpillError::InvalidRoot);
        }
        // Failed cleanup cannot reset the 512 MiB accounting while old bytes
        // still occupy the mount. Preserve these entries for diagnosis.
        for entry in fs::read_dir(&root)? {
            if entry?.file_name() != WRITER_LOCK_FILE {
                return Err(ContentSpillError::RecoveryPending);
            }
        }
        Ok(Self {
            root,
            factory,
            recovery,
        })
    }

    pub fn recovery(&self) -> ContentSpillRecovery {
        self.recovery
    }

    pub(crate) fn factory(&self) -> OverflowFactory {
        self.factory.clone()
    }

    pub(crate) fn check_tier1_root(&self, root: &Path) -> Result<(), ContentSpillError> {
        let root = resolved_target(root)?;
        if overlaps(&self.root, &root)? {
            return Err(ContentSpillError::InvalidRoot);
        }
        Ok(())
    }
}

/// Check the durable and request-owned roots before either owner's startup IO.
pub(crate) fn check_wal_replay_roots(
    tier1_root: &Path,
    replay_root: &Path,
) -> Result<(), ContentSpillError> {
    let tier1_root = resolved_target(tier1_root)?;
    let replay_root = resolved_target(replay_root)?;
    if overlaps(&tier1_root, &replay_root)? {
        return Err(ContentSpillError::InvalidRoot);
    }
    Ok(())
}

fn canonical_target(path: &Path) -> Result<PathBuf, ContentSpillError> {
    let canonical = resolved_target(path)?;
    if canonical != path {
        return Err(ContentSpillError::InvalidRoot);
    }
    Ok(canonical)
}

fn resolved_target(path: &Path) -> Result<PathBuf, ContentSpillError> {
    if !path.is_absolute()
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
    {
        return Err(ContentSpillError::InvalidRoot);
    }
    let mut ancestor = path;
    while !ancestor.try_exists()? {
        ancestor = ancestor.parent().ok_or(ContentSpillError::InvalidRoot)?;
    }
    Ok(fs::canonicalize(ancestor)?.join(
        path.strip_prefix(ancestor)
            .map_err(|_| ContentSpillError::InvalidRoot)?,
    ))
}

fn overlaps(left: &Path, right: &Path) -> Result<bool, ContentSpillError> {
    if left.starts_with(right) || right.starts_with(left) {
        return Ok(true);
    }
    // Canonical path strings cover symlink aliases. Native identities also
    // reject bind mounts exposing the same directory under different names.
    for (path, other) in [(left, right), (right, left)] {
        if other.try_exists()? {
            let expected = private_fs::directory_identity(other)?;
            for ancestor in path.ancestors() {
                if ancestor.try_exists()? && private_fs::directory_identity(ancestor)? == expected {
                    return Ok(true);
                }
            }
        }
    }
    // Both leaves may still be absent under aliases of an existing mount.
    let existing_parent = |path: &Path| -> Result<PathBuf, ContentSpillError> {
        for ancestor in path.ancestors() {
            if ancestor.try_exists()? {
                return Ok(ancestor.into());
            }
        }
        Err(ContentSpillError::InvalidRoot)
    };
    let left_parent = existing_parent(left)?;
    let right_parent = existing_parent(right)?;
    if private_fs::directory_identity(&left_parent)?
        == private_fs::directory_identity(&right_parent)?
    {
        let left_tail = left
            .strip_prefix(left_parent)
            .map_err(|_| ContentSpillError::InvalidRoot)?;
        let right_tail = right
            .strip_prefix(right_parent)
            .map_err(|_| ContentSpillError::InvalidRoot)?;
        return Ok(left_tail.starts_with(right_tail) || right_tail.starts_with(left_tail));
    }
    Ok(false)
}

type ContentOrphanDirectory = (String, [u64; 2]);

fn inspect_orphans(
    root: &Path,
) -> Result<(ContentSpillRecovery, Vec<ContentOrphanDirectory>), ContentSpillError> {
    let mut recovery = ContentSpillRecovery {
        possible_tail_gap: true,
        ..Default::default()
    };
    let mut segments = 0;
    let mut orphans = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == WRITER_LOCK_FILE {
            continue;
        }
        if !owned_name(&name.to_string_lossy(), "req-", "", 32) || !entry.file_type()?.is_dir() {
            return Err(ContentSpillError::RecoveryPending);
        }
        recovery.discarded_directories += 1;
        if recovery.discarded_directories > MAX_CONTENT_SEGMENTS {
            return Err(ContentSpillError::RecoveryPending);
        }
        orphans.push((
            name.to_string_lossy().into_owned(),
            private_fs::directory_identity(&entry.path())?,
        ));
        for child in fs::read_dir(entry.path())? {
            let child = child?;
            if !owned_name(
                &child.file_name().to_string_lossy(),
                "stream-",
                ".content",
                24,
            ) || !child.file_type()?.is_file()
            {
                return Err(ContentSpillError::RecoveryPending);
            }
            let file = private_fs::open_private_file(&child.path())?;
            private_fs::verify_single_link(&file)?;
            recovery.discarded_file_bytes = recovery
                .discarded_file_bytes
                .checked_add(file.metadata()?.len())
                .ok_or(ContentSpillError::RecoveryPending)?;
            segments += 1;
            if segments > MAX_CONTENT_SEGMENTS
                || recovery.discarded_file_bytes > CONTENT_EMPTY_DIR_BYTES as u64
            {
                return Err(ContentSpillError::RecoveryPending);
            }
        }
    }
    Ok((recovery, orphans))
}

fn owned_name(name: &str, prefix: &str, suffix: &str, digits: usize) -> bool {
    name.strip_prefix(prefix)
        .and_then(|name| name.strip_suffix(suffix))
        .is_some_and(|name| {
            name.len() == digits
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        })
}

#[cfg(test)]
#[path = "spill_tests.rs"]
mod tests;
