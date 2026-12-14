//! Source-owned body inventory. SQL rows retain visibility barriers and unfinished work.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use hiroute_observation::DigestAuthority;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::LocalStorageError;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AssetKind {
    ContentBlob,
    ContentChunk,
    ManagedTextChunk,
    ManagedArtifact,
    RestoreMaterial,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AssetAvailability {
    Present,
    PendingWrite,
    PendingGc,
}

/// Paths are portable and relative to the selected storage root. An absent object
/// retains its SQL journal state and must never be synthesized by the target.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AssetManifest {
    pub relative_path: String,
    pub kind: AssetKind,
    pub availability: AssetAvailability,
    pub byte_count: u64,
    pub sha256: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ControlAssetInventory {
    pub assets: Vec<AssetManifest>,
    pub restore_key_id: Option<hiroute_domain::CanonicalDigest>,
    pub required_marker_count: u64,
    pub native_rebind_required: bool,
}

/// Inventory only product-owned control directories. Native Agent targets are
/// represented by their retained SQL/restore records and require target rebinding.
pub fn collect_control_assets(
    storage_root: &Path,
    scratch_control_path: &Path,
) -> Result<ControlAssetInventory, LocalStorageError> {
    let mut assets = BTreeMap::new();
    for (name, kind) in [
        ("managed-artifacts", AssetKind::ManagedArtifact),
        ("artifact-restores", AssetKind::RestoreMaterial),
    ] {
        let path = storage_root.join(name);
        match std::fs::symlink_metadata(&path) {
            Ok(_) => collect_directory_assets(storage_root, &path, &kind, &mut assets)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    let audit = crate::control::offline_import::audit(storage_root, scratch_control_path)?;
    // Retained restore records need their key even if no current journal head
    // happens to reference one. This matches the normal restore-key admission.
    if audit.key_id.is_none()
        && assets
            .values()
            .any(|a| a.kind == AssetKind::RestoreMaterial)
    {
        return Err(LocalStorageError::Locked);
    }
    Ok(ControlAssetInventory {
        assets: assets.into_values().collect(),
        restore_key_id: audit.key_id,
        required_marker_count: audit.required_marker_count,
        native_rebind_required: audit.native_rebind_required,
    })
}

fn collect_directory_assets(
    storage_root: &Path,
    path: &Path,
    kind: &AssetKind,
    assets: &mut BTreeMap<String, AssetManifest>,
) -> Result<(), LocalStorageError> {
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        return Err(LocalStorageError::Permission);
    }
    if metadata.is_dir() {
        for entry in std::fs::read_dir(path)? {
            collect_directory_assets(storage_root, &entry?.path(), kind, assets)?;
        }
    } else if metadata.is_file() {
        let relative = portable_relative(
            path.strip_prefix(storage_root)
                .map_err(|_| LocalStorageError::InvalidData)?,
        )?;
        insert_asset(
            assets,
            inspect_asset(
                storage_root,
                &relative,
                kind.clone(),
                metadata.len(),
                None,
                |_| Ok(()),
            )?,
        )?;
    } else {
        return Err(LocalStorageError::Permission);
    }
    Ok(())
}

/// The caller holds stopped-source exclusion and read transactions for the entire
/// capture. Reuse `captured_at_ms` on retries so expiry does not change the inventory.
pub fn collect_observation_assets(
    storage_root: &Path,
    connection: &Connection,
    authority: &DigestAuthority,
    captured_at_ms: i64,
) -> Result<Vec<AssetManifest>, LocalStorageError> {
    if captured_at_ms < 0 {
        return Err(LocalStorageError::InvalidData);
    }
    let observation_root = storage_root.join("observation");
    let invalid_managed: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM managed_text_refs r
           WHERE r.state NOT IN('pending','complete','deleted') OR r.created_ms<0
             OR r.deadline_ms<r.created_ms OR r.chunk_count<0 OR
             (r.state!='deleted' AND r.deadline_ms>?1 AND (
               r.chunk_count!=(SELECT COUNT(*) FROM managed_text_chunks c
                 WHERE c.ref_id=r.id AND c.ready=1) OR
               EXISTS(SELECT 1 FROM managed_text_chunks c WHERE c.ref_id=r.id AND (
                 (c.ready=1 AND c.ordinal>=r.chunk_count) OR
                 (c.ready=0 AND (c.ordinal!=r.chunk_count OR r.state='complete')))))))
         OR EXISTS(SELECT 1 FROM managed_text_chunks WHERE ready NOT IN(0,1))",
        [captured_at_ms],
        |row| row.get(0),
    )?;
    if invalid_managed {
        return Err(LocalStorageError::InvalidData);
    }
    let missing_live_blob: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM content_instances_v2 c
         WHERE c.state='complete' AND NOT EXISTS(
           SELECT 1 FROM content_blobs_v2 b WHERE b.workspace_id=c.workspace_id
             AND b.blob_digest=c.content_blob_digest AND b.state='complete'))",
        [],
        |row| row.get(0),
    )?;
    if missing_live_blob {
        return Err(LocalStorageError::InvalidData);
    }
    let mut assets = BTreeMap::new();
    let mut blobs = connection.prepare(
        "SELECT b.object_path,b.byte_count,b.media_type,b.blob_digest,b.state,
         EXISTS(SELECT 1 FROM content_instances_v2 c WHERE c.workspace_id=b.workspace_id
           AND c.content_blob_digest=b.blob_digest AND c.state='complete')
         FROM content_blobs_v2 b ORDER BY b.workspace_id,b.blob_digest",
    )?;
    let mut rows = blobs.query([])?;
    while let Some(row) = rows.next()? {
        let locator: String = row.get(0)?;
        let expected_size = nonnegative(row.get(1)?)?;
        let media_type: String = row.get(2)?;
        let expected_digest: String = row.get(3)?;
        let state: String = row.get(4)?;
        let required: bool = row.get(5)?;
        if state != "complete" {
            return Err(LocalStorageError::InvalidData);
        }
        let relative_path = content_locator(&observation_root, &locator)?;
        let mut accumulator = authority.content_accumulator(&media_type);
        let asset = inspect_asset(
            storage_root,
            &relative_path,
            AssetKind::ContentBlob,
            expected_size,
            (!required).then_some(AssetAvailability::PendingGc),
            |bytes| {
                accumulator.update(bytes);
                Ok(())
            },
        )?;
        if asset.availability == AssetAvailability::Present {
            let (actual_digest, count) = accumulator.finish();
            if actual_digest.as_str() != expected_digest || count != expected_size {
                return Err(LocalStorageError::InvalidData);
            }
        }
        insert_asset(&mut assets, asset)?;
    }
    let mut chunks = connection.prepare(
        "SELECT k.object_path,k.byte_count,EXISTS(
           SELECT 1 FROM content_instances_v2 c
           JOIN observation_capacity_pending_v5 p ON p.workspace=c.workspace_id AND p.request=c.request_id
           JOIN observation_request_tombstones_v2 t ON t.workspace_id=p.workspace AND t.request_id=p.request
           WHERE c.workspace_id=k.workspace_id AND c.content_id=k.content_id AND p.step=0
             AND NOT EXISTS(SELECT 1 FROM logical_requests r WHERE r.workspace_id=p.workspace AND r.request_id=p.request))
         FROM content_chunks_v2 k ORDER BY k.workspace_id,k.content_id,k.chunk_ordinal",
    )?;
    let mut rows = chunks.query([])?;
    while let Some(row) = rows.next()? {
        let locator: String = row.get(0)?;
        let expected_size = nonnegative(row.get(1)?)?;
        let retired: bool = row.get(2)?;
        let relative_path = content_locator(&observation_root, &locator)?;
        insert_asset(
            &mut assets,
            inspect_asset(
                storage_root,
                &relative_path,
                AssetKind::ContentChunk,
                expected_size,
                retired.then_some(AssetAvailability::PendingGc),
                |_| Ok(()),
            )?,
        )?;
    }
    let mut chunks = connection.prepare(
        "SELECT c.ref_id,c.ordinal,c.digest,c.size,c.ready,r.state,r.deadline_ms
         FROM managed_text_chunks c JOIN managed_text_refs r ON r.id=c.ref_id
         ORDER BY c.ref_id,c.ordinal",
    )?;
    let mut rows = chunks.query([])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let ordinal = nonnegative(row.get(1)?)?;
        let expected_digest: String = row.get(2)?;
        let expected_size = nonnegative(row.get(3)?)?;
        let ready: bool = row.get(4)?;
        let state: String = row.get(5)?;
        let deadline_ms: i64 = row.get(6)?;
        if expected_size == 0
            || expected_size > hiroute_observation::managed_text::CHUNK_BYTES as u64
            || !matches!(state.as_str(), "pending" | "complete" | "deleted")
        {
            return Err(LocalStorageError::InvalidData);
        }
        let missing = if !ready {
            Some(AssetAvailability::PendingWrite)
        } else if state == "deleted" || deadline_ms <= captured_at_ms {
            Some(AssetAvailability::PendingGc)
        } else {
            None
        };
        let relative_path = format!(
            "observation/conversation-content/blobs/managed-{:x}-{ordinal}",
            Sha256::digest(id.as_bytes())
        );
        let asset = inspect_asset(
            storage_root,
            &relative_path,
            AssetKind::ManagedTextChunk,
            expected_size,
            missing,
            |_| Ok(()),
        )?;
        if ready
            && asset.availability == AssetAvailability::Present
            && asset.sha256.as_deref() != Some(expected_digest.as_str())
        {
            return Err(LocalStorageError::InvalidData);
        }
        insert_asset(&mut assets, asset)?;
    }
    // Progress bodies live inside SQLite and need the same content-integrity check.
    let mut progress = connection.prepare(
        "SELECT bytes,digest,start,end FROM managed_text_progress_blocks
         ORDER BY scope,segment,start",
    )?;
    let mut rows = progress.query([])?;
    while let Some(row) = rows.next()? {
        let bytes: Vec<u8> = row.get(0)?;
        let expected: String = row.get(1)?;
        let start = nonnegative(row.get(2)?)?;
        let end = nonnegative(row.get(3)?)?;
        if bytes.is_empty()
            || bytes.len() > hiroute_observation::managed_text::CHUNK_BYTES
            || end.checked_sub(start) != Some(bytes.len() as u64)
            || format!("{:x}", Sha256::digest(&bytes)) != expected
        {
            return Err(LocalStorageError::InvalidData);
        }
    }
    Ok(assets.into_values().collect())
}

/// Stream into the target's confidential, uncommitted staging sink. Publish after success,
/// because digest validation completes after the final byte reaches the sink.
pub fn stream_asset(
    storage_root: &Path,
    asset: &AssetManifest,
    output: &mut impl Write,
) -> Result<(), LocalStorageError> {
    if asset.availability != AssetAvailability::Present || asset.sha256.is_none() {
        return Err(LocalStorageError::InvalidData);
    }
    let observed = inspect_asset(
        storage_root,
        &asset.relative_path,
        asset.kind.clone(),
        asset.byte_count,
        None,
        |bytes| output.write_all(bytes),
    )?;
    if &observed != asset {
        return Err(LocalStorageError::InvalidData);
    }
    Ok(())
}

fn nonnegative(value: i64) -> Result<u64, LocalStorageError> {
    value.try_into().map_err(|_| LocalStorageError::InvalidData)
}

fn content_locator(observation_root: &Path, stored: &str) -> Result<String, LocalStorageError> {
    let path = Path::new(stored);
    let relative = if path.is_absolute() {
        match path.strip_prefix(observation_root) {
            Ok(relative) => relative,
            Err(_) => {
                // A stopped producer may have persisted a system alias such as
                // /var while the import caller selected /private/var. Resolve
                // only the root alias, retaining object components for no-link
                // admission when the file is opened.
                let canonical_root = observation_root.canonicalize()?;
                let mut matched = None;
                for ancestor in path.ancestors() {
                    if ancestor
                        .file_name()
                        .is_some_and(|name| name == "conversation-content")
                        && let Some(parent) = ancestor.parent()
                        && parent.canonicalize()? == canonical_root
                    {
                        matched = Some(
                            path.strip_prefix(parent)
                                .map_err(|_| LocalStorageError::InvalidData)?,
                        );
                        break;
                    }
                }
                matched.ok_or(LocalStorageError::InvalidData)?
            }
        }
    } else {
        path
    };
    if !relative.starts_with("conversation-content") {
        return Err(LocalStorageError::InvalidData);
    }
    let relative = portable_relative(relative)?;
    Ok(format!("observation/{relative}"))
}

fn portable_relative(path: &Path) -> Result<String, LocalStorageError> {
    path.components()
        .map(|component| match component {
            Component::Normal(value) => value
                .to_str()
                .filter(|value| !value.contains('\\') && !value.contains(':'))
                .map(str::to_owned)
                .ok_or(LocalStorageError::InvalidData),
            _ => Err(LocalStorageError::InvalidData),
        })
        .collect::<Result<Vec<_>, _>>()
        .map(|components| components.join("/"))
}

fn open_asset(storage_root: &Path, relative: &str) -> Result<File, LocalStorageError> {
    if portable_relative(Path::new(relative))? != relative
        || !(relative.starts_with("observation/conversation-content/")
            || relative.starts_with("managed-artifacts/")
            || relative.starts_with("artifact-restores/"))
    {
        return Err(LocalStorageError::InvalidData);
    }
    let mut path = PathBuf::from(storage_root);
    for component in Path::new(relative)
        .parent()
        .ok_or(LocalStorageError::InvalidData)?
        .components()
    {
        path.push(component.as_os_str());
        let metadata = std::fs::symlink_metadata(&path)?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err(LocalStorageError::Permission);
        }
    }
    let file = hiroute_platform::private_fs::open_regular_file(&storage_root.join(relative))?;
    hiroute_platform::private_fs::verify_single_link(&file)?;
    Ok(file)
}

fn inspect_asset(
    storage_root: &Path,
    relative_path: &str,
    kind: AssetKind,
    expected_size: u64,
    missing: Option<AssetAvailability>,
    mut consume: impl FnMut(&[u8]) -> std::io::Result<()>,
) -> Result<AssetManifest, LocalStorageError> {
    let mut file = match open_asset(storage_root, relative_path) {
        Ok(file) => file,
        Err(LocalStorageError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(AssetManifest {
                relative_path: relative_path.to_owned(),
                kind,
                availability: missing.ok_or(LocalStorageError::InvalidData)?,
                byte_count: expected_size,
                sha256: None,
            });
        }
        Err(error) => return Err(error),
    };
    let mut sha256 = Sha256::new();
    let stamp = super::snapshot::FileStamp::read(&file)?;
    let mut byte_count = 0_u64;
    let mut buffer = zeroize::Zeroizing::new([0_u8; 64 * 1024]);
    loop {
        let count = file.read(&mut buffer[..])?;
        if count == 0 {
            break;
        }
        byte_count = byte_count
            .checked_add(count as u64)
            .ok_or(LocalStorageError::InvalidData)?;
        sha256.update(&buffer[..count]);
        consume(&buffer[..count])?;
    }
    if byte_count != expected_size && missing != Some(AssetAvailability::PendingWrite) {
        return Err(LocalStorageError::InvalidData);
    }
    if super::snapshot::FileStamp::read(&file)? != stamp
        || super::snapshot::FileStamp::read(&open_asset(storage_root, relative_path)?)? != stamp
    {
        return Err(LocalStorageError::InvalidData);
    }
    Ok(AssetManifest {
        relative_path: relative_path.to_owned(),
        kind,
        availability: AssetAvailability::Present,
        byte_count,
        sha256: Some(format!("{:x}", sha256.finalize())),
    })
}

fn insert_asset(
    assets: &mut BTreeMap<String, AssetManifest>,
    asset: AssetManifest,
) -> Result<(), LocalStorageError> {
    if let Some(previous) = assets.insert(asset.relative_path.clone(), asset.clone())
        && previous != asset
    {
        return Err(LocalStorageError::InvalidData);
    }
    Ok(())
}

#[cfg(test)]
#[path = "assets_tests.rs"]
mod tests;
