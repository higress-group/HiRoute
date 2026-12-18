//! Immutable data survives until a segment-bound acknowledgement is durable.
use std::collections::BTreeSet;

use hiroute_diagnostics::files::{FileIdentity, VerifiedFile};
use serde::{Deserialize, Serialize};

use super::*;

#[path = "storage/prefix.rs"]
mod prefix;

const ACK_SCHEMA: &str = "hiroute.gateway.tier1-segment-ack/v1";
const MAX_ACK_BYTES: u64 = 8192;

pub(super) struct PendingSegment {
    pub records: Vec<WalRecord>,
    pub acknowledged: BTreeSet<usize>,
    path: PathBuf,
    identity: FileIdentity,
    encoded_bytes: usize,
    created: Option<std::time::SystemTime>,
}

impl PendingSegment {
    pub(super) fn metric(&self, ack: &BTreeSet<usize>) -> Option<super::metrics::SegmentMetrics> {
        let pending = self
            .records
            .iter()
            .enumerate()
            .filter(|(index, record)| !record.gap && !ack.contains(index))
            .count();
        Some(super::metrics::SegmentMetrics::new(
            pending,
            self.encoded_bytes,
            self.created?,
        ))
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SegmentAck {
    schema_version: String,
    segment: String,
    acknowledged: BTreeSet<usize>,
    sha256: String,
}

impl SegmentAck {
    fn checksum(&self) -> Result<String, WalError> {
        let bytes = serde_json::to_vec(&(&self.schema_version, &self.segment, &self.acknowledged))
            .map_err(|_| invalid())?;
        Ok(digest(&bytes))
    }
}

impl Tier1Wal {
    /// Return ordered names without decoding accumulated historical payloads.
    pub(super) fn pending_segments(&self) -> Result<Vec<PathBuf>, WalError> {
        self.check_root()?;
        let paths: Vec<_> = entries(&self.root)?
            .into_iter()
            .filter(|path| segment_name(path).is_some())
            .collect();
        // Directory enumeration may see a concurrent append after the atomic
        // rename but before its final barrier. Flush that publication before RPC.
        if !paths.is_empty() {
            self.sync_directory()?;
        }
        self.check_root()?;
        Ok(paths)
    }

    pub(super) fn read_segment(&self, path: &Path) -> Result<PendingSegment, WalError> {
        self.read_segment_inner(path)
            .inspect_err(|_| self.metrics.invalidate())
    }

    fn read_segment_inner(&self, path: &Path) -> Result<PendingSegment, WalError> {
        self.check_root()?;
        if path.parent() != Some(self.root.as_path()) {
            return Err(invalid());
        }
        let (_, expected) = segment_name(path).ok_or_else(invalid)?;
        let name = path
            .file_name()
            .and_then(|v| v.to_str())
            .ok_or_else(invalid)?;
        let (mut held, bytes) = self.read_held(name, MAX_SEGMENT_BYTES)?;
        if digest(&bytes) != expected {
            return Err(invalid());
        }
        let segment: Segment = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        if segment.schema_version != SCHEMA
            || segment.records.is_empty()
            || segment.records.len() > 32
        {
            return Err(invalid());
        }
        for record in &segment.records {
            record.validate()?;
        }
        let acknowledged = self.read_ack(name, segment.records.len())?;
        let created = if self.metrics.is_enabled() {
            fs::symlink_metadata(path)
                .ok()
                .filter(|info| info.is_file())
                .and_then(|info| info.modified().ok())
        } else {
            None
        };
        if self.metrics.is_enabled() && created.is_none() {
            self.metrics.invalidate();
        }
        held.recheck().map_err(|_| invalid())?;
        self.check_root()?;
        Ok(PendingSegment {
            records: segment.records,
            acknowledged,
            path: path.into(),
            identity: held.identity(),
            encoded_bytes: bytes.len(),
            created,
        })
    }

    /// The caller passes only indices covered by the validated response for this
    /// exact segment. Persist them before any destructive filesystem operation.
    pub(super) fn acknowledge_segment(
        &self,
        sent: &PendingSegment,
        acknowledged: &BTreeSet<usize>,
    ) -> Result<(), WalError> {
        self.acknowledge_segment_inner(sent, acknowledged)
            .inspect_err(|_| self.metrics.invalidate())
    }

    fn acknowledge_segment_inner(
        &self,
        sent: &PendingSegment,
        acknowledged: &BTreeSet<usize>,
    ) -> Result<(), WalError> {
        let _reclamation = self.reclamation.write();
        let current = self.read_segment(&sent.path)?;
        if current.identity != sent.identity
            || current.records != sent.records
            || acknowledged
                .iter()
                .any(|index| *index >= sent.records.len())
        {
            return Err(invalid());
        }
        let previously_acked = current.acknowledged.len();
        let mut combined = current.acknowledged;
        combined.extend(acknowledged);
        if combined.is_empty() {
            return Ok(());
        }
        let name = sent
            .path
            .file_name()
            .and_then(|v| v.to_str())
            .ok_or_else(invalid)?;
        let ack_name = format!("{name}.ack");
        let mut ack = SegmentAck {
            schema_version: ACK_SCHEMA.into(),
            segment: name.into(),
            acknowledged: combined,
            sha256: String::new(),
        };
        ack.sha256 = ack.checksum()?;
        let bytes = serde_json::to_vec(&ack).map_err(|_| invalid())?;
        self.publish_ack(&ack_name, &bytes)?;
        if ack.acknowledged.len() == sent.records.len() {
            self.metrics.update(&sent.path, None);
        } else if self.metrics.is_enabled() {
            self.metrics
                .update(&sent.path, sent.metric(&ack.acknowledged));
        }
        self.metrics
            .acknowledge(ack.acknowledged.len() > previously_acked);
        if ack.acknowledged.len() == sent.records.len() {
            self.check_root()?;
            self.directory
                .remove_verified(name, sent.identity)
                .map_err(|_| invalid())?;
            self.sync_directory()?;
            // After a crash between these removals an orphan ACK is harmless.
            // Its ordinal remains reserved during open(), so it cannot cover a
            // later segment at a reused name.
            let (held, _) = self.read_held(&ack_name, MAX_ACK_BYTES)?;
            self.directory
                .remove_verified(&ack_name, held.identity())
                .map_err(|_| invalid())?;
            self.sync_directory()?;
        }
        self.check_root()
    }

    fn sync_directory(&self) -> Result<(), WalError> {
        self.directory.sync().map_err(|_| invalid())?;
        // The platform WAL contract also flushes the device cache on macOS.
        #[cfg(target_os = "macos")]
        {
            self.check_root()?;
            durable::directory_barrier(&self.root)?;
        }
        self.check_root()
    }

    fn read_held(&self, name: &str, limit: u64) -> Result<(VerifiedFile, Vec<u8>), WalError> {
        self.read_optional_held(name, limit)?.ok_or_else(invalid)
    }

    fn read_optional_held(
        &self,
        name: &str,
        limit: u64,
    ) -> Result<Option<(VerifiedFile, Vec<u8>)>, WalError> {
        // Pin the owner-only object while acquiring the handle-relative reader.
        // The Windows private-file open also denies deletion during this check.
        #[cfg(windows)]
        let _private = match private_fs::open_private_file(&self.root.join(name)) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let Some(mut held) = self.directory.open_read(name).map_err(|_| invalid())? else {
            return Ok(None);
        };
        if held.len() > limit {
            return Err(invalid());
        }
        let bytes = held.read_prefix(limit).map_err(|_| invalid())?;
        if bytes.len() as u64 != held.len() {
            return Err(invalid());
        }
        held.recheck().map_err(|_| invalid())?;
        Ok(Some((held, bytes)))
    }

    fn read_ack(&self, name: &str, count: usize) -> Result<BTreeSet<usize>, WalError> {
        let ack_name = format!("{name}.ack");
        let Some((_, bytes)) = self.read_optional_held(&ack_name, MAX_ACK_BYTES)? else {
            return Ok(BTreeSet::new());
        };
        let ack: SegmentAck = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        if ack.schema_version != ACK_SCHEMA
            || ack.segment != name
            || ack.sha256 != ack.checksum()?
            || ack.acknowledged.iter().any(|index| *index >= count)
        {
            return Err(invalid());
        }
        Ok(ack.acknowledged)
    }

    fn publish_ack(&self, name: &str, bytes: &[u8]) -> Result<(), WalError> {
        self.check_root()?;
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).map_err(|_| invalid())?;
        let stage_name = format!(".hiroute-write-{}.tmp", digest(&nonce));
        let mut stage = self
            .directory
            .create_new(&stage_name)
            .map_err(|_| invalid())?;
        let result = (|| {
            stage.append(bytes).map_err(|_| invalid())?;
            stage.sync().map_err(|_| invalid())?;
            self.check_root()?;
            self.directory
                .rename_verified(&stage_name, name, stage.identity())
                .map_err(|_| invalid())?;
            self.sync_directory()?;
            self.check_root()
        })();
        if result.is_err() {
            let _ = self
                .directory
                .remove_verified(&stage_name, stage.identity());
        }
        result
    }
}

pub(super) fn ack_segment_name(path: &Path) -> Option<(u64, String)> {
    let name = path.file_name()?.to_str()?.strip_suffix(".ack")?;
    segment_name(Path::new(name))
}

pub(super) fn prefix_name(path: &Path) -> bool {
    prefix::is_prefix_name(path)
}

#[cfg(test)]
#[path = "storage_tests.rs"]
mod tests;
