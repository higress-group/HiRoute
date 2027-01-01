//! Encoded observation overflow. Temporary writes never acknowledge durable content.
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use hiroute_diagnostics::files::VerifiedFile;
use sha2::{Digest, Sha256};

use super::{ReplayError, ReplayStore, lock, secure_path};

const MAGIC: &[u8; 8] = b"HRCTSP01";
const HEADER_BYTES: usize = 24;
const DIGEST_BYTES: usize = 32;
const IO_BYTES: usize = 16 * 1024;
pub(crate) const MAX_CONTENT_SEGMENTS: usize = 4096;

#[derive(Clone)]
pub(crate) struct OverflowFactory {
    root: Arc<secure_path::SecureRoot>,
    // Every writer/range retains the Content root lock until its backing closes.
    content_lock: Option<Arc<VerifiedFile>>,
    content_quota: Option<Arc<OverflowQuota>>,
    segment_limit: usize,
}

impl ReplayStore {
    /// Share only the secure root, not the request's raw streams or their TTL.
    pub(crate) fn overflow_factory(&self) -> OverflowFactory {
        OverflowFactory {
            root: Arc::clone(self.inner.directory.root()),
            content_lock: None,
            content_quota: None,
            segment_limit: usize::MAX,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct OverflowStats {
    pub reserved_disk_bytes: usize,
    pub retained_file_bytes: u64,
    pub written_bytes: u64,
    pub read_bytes: u64,
    pub peak_reserved_bytes: usize,
    pub live_segments: usize,
    pub created_segments: usize,
    pub cleanup_failures: usize,
}

pub(crate) struct OverflowQuota {
    limit: usize,
    reserved: AtomicUsize,
    retained: AtomicU64,
    written: AtomicU64,
    read: AtomicU64,
    peak: AtomicUsize,
    live_segments: AtomicUsize,
    created_segments: AtomicUsize,
    cleanup_failures: AtomicUsize,
}

impl OverflowQuota {
    pub(crate) fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit,
            reserved: AtomicUsize::new(0),
            retained: AtomicU64::new(0),
            written: AtomicU64::new(0),
            read: AtomicU64::new(0),
            peak: AtomicUsize::new(0),
            live_segments: AtomicUsize::new(0),
            created_segments: AtomicUsize::new(0),
            cleanup_failures: AtomicUsize::new(0),
        })
    }

    fn reserve(&self, bytes: usize) -> Result<(), ReplayError> {
        let mut live = self.reserved.load(Ordering::Acquire);
        loop {
            let next = live.checked_add(bytes).ok_or(ReplayError::LengthOverflow)?;
            if next > self.limit {
                return Err(ReplayError::StructureLimit);
            }
            match self.reserved.compare_exchange_weak(
                live,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    self.peak.fetch_max(next, Ordering::Relaxed);
                    return Ok(());
                }
                Err(actual) => live = actual,
            }
        }
    }

    fn reserve_segment(&self, limit: usize) -> Result<(), ReplayError> {
        self.live_segments
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |live| {
                live.checked_add(1).filter(|next| *next <= limit)
            })
            .map(|_| ())
            .map_err(|_| ReplayError::StructureLimit)
    }

    fn released(&self, reserved: usize, retained: u64) {
        self.reserved.fetch_sub(reserved, Ordering::AcqRel);
        self.retained.fetch_sub(retained, Ordering::AcqRel);
    }

    pub(crate) fn snapshot(&self) -> OverflowStats {
        OverflowStats {
            reserved_disk_bytes: self.reserved.load(Ordering::Acquire),
            retained_file_bytes: self.retained.load(Ordering::Acquire),
            written_bytes: self.written.load(Ordering::Relaxed),
            read_bytes: self.read.load(Ordering::Relaxed),
            peak_reserved_bytes: self.peak.load(Ordering::Relaxed),
            live_segments: self.live_segments.load(Ordering::Acquire),
            created_segments: self.created_segments.load(Ordering::Relaxed),
            cleanup_failures: self.cleanup_failures.load(Ordering::Relaxed),
        }
    }
}

struct DirectoryOwner {
    directory: Arc<secure_path::SecureDirectory>,
    quota: Arc<OverflowQuota>,
    failed_reserved: AtomicUsize,
    failed_retained: AtomicU64,
    failed_segments: AtomicUsize,
    content_lock: Option<Arc<VerifiedFile>>,
}

impl Drop for DirectoryOwner {
    fn drop(&mut self) {
        // All segment handles have closed before the last directory owner.
        // Do not report disk released when owner cleanup actually failed.
        if secure_path::remove_request_directory(&self.directory).is_ok() {
            self.quota.released(
                self.failed_reserved.load(Ordering::Relaxed),
                self.failed_retained.load(Ordering::Relaxed),
            );
            self.quota.live_segments.fetch_sub(
                self.failed_segments.load(Ordering::Relaxed),
                Ordering::AcqRel,
            );
        } else {
            self.quota.cleanup_failures.fetch_add(1, Ordering::Relaxed);
        }
    }
}

struct Segment {
    directory: Arc<DirectoryOwner>,
    entry: secure_path::SecureFile,
    file: Mutex<Option<File>>,
    reserved: AtomicUsize,
    retained: AtomicU64,
}

impl Segment {
    fn note_length(&self, length: u64) {
        let previous = self.retained.fetch_max(length, Ordering::AcqRel);
        if length > previous {
            self.directory
                .quota
                .retained
                .fetch_add(length - previous, Ordering::AcqRel);
        }
    }

    fn write_at(&self, offset: u64, bytes: &[u8]) -> Result<(), ReplayError> {
        for (index, part) in bytes.chunks(IO_BYTES).enumerate() {
            let at = offset
                .checked_add((index * IO_BYTES) as u64)
                .ok_or(ReplayError::LengthOverflow)?;
            let mut handle = lock(&self.file);
            let file = handle.as_mut().ok_or(ReplayError::AfterTerminal)?;
            file.seek(SeekFrom::Start(at))?;
            if let Err(error) = file.write_all(part) {
                if let Ok(metadata) = file.metadata() {
                    self.note_length(metadata.len());
                }
                return Err(error.into());
            }
            self.note_length(at + part.len() as u64);
            self.directory
                .quota
                .written
                .fetch_add(part.len() as u64, Ordering::Relaxed);
        }
        Ok(())
    }

    fn read_at(&self, offset: u64, bytes: &mut [u8]) -> Result<(), ReplayError> {
        for (index, part) in bytes.chunks_mut(IO_BYTES).enumerate() {
            let at = offset
                .checked_add((index * IO_BYTES) as u64)
                .ok_or(ReplayError::LengthOverflow)?;
            let mut handle = lock(&self.file);
            let file = handle.as_mut().ok_or(ReplayError::AfterTerminal)?;
            file.seek(SeekFrom::Start(at))?;
            file.read_exact(part)?;
            self.directory
                .quota
                .read
                .fetch_add(part.len() as u64, Ordering::Relaxed);
        }
        Ok(())
    }
}

impl Drop for Segment {
    fn drop(&mut self) {
        let file = self
            .file
            .get_mut()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        let removed = file.as_ref().is_some_and(|file| {
            secure_path::remove_file(&self.directory.directory, &self.entry, file).is_ok()
        });
        drop(file);
        let reserved = self.reserved.load(Ordering::Relaxed);
        let retained = self.retained.load(Ordering::Relaxed);
        if removed {
            self.directory.quota.released(reserved, retained);
            self.directory
                .quota
                .live_segments
                .fetch_sub(1, Ordering::AcqRel);
        } else {
            self.directory
                .failed_reserved
                .fetch_add(reserved, Ordering::Relaxed);
            self.directory
                .failed_retained
                .fetch_add(retained, Ordering::Relaxed);
            if self.directory.content_lock.is_some() {
                self.directory
                    .failed_segments
                    .fetch_add(1, Ordering::Relaxed);
            } else {
                self.directory
                    .quota
                    .live_segments
                    .fetch_sub(1, Ordering::AcqRel);
            }
            self.directory
                .quota
                .cleanup_failures
                .fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[derive(Clone)]
pub(crate) struct OverflowRange {
    segment: Arc<Segment>,
    offset: u64,
    length: usize,
    sequence: u64,
    digest: [u8; DIGEST_BYTES],
}

impl OverflowRange {
    pub(crate) fn len(&self) -> usize {
        self.length
    }

    /// The caller owns independent drain scratch. This never needs queue credit.
    pub(crate) fn read(&self) -> Result<Vec<u8>, ReplayError> {
        if self.segment.directory.content_lock.is_some() {
            self.segment
                .directory
                .directory
                .root()
                .recheck_content_identity()?;
        }
        let mut header = [0; HEADER_BYTES];
        self.segment.read_at(self.offset, &mut header)?;
        if header[..8] != *MAGIC
            || u64::from_be_bytes(header[8..16].try_into().unwrap()) != self.sequence
            || u64::from_be_bytes(header[16..24].try_into().unwrap()) != self.length as u64
        {
            return Err(ReplayError::Integrity);
        }
        let mut payload = Vec::new();
        payload
            .try_reserve_exact(self.length)
            .map_err(|_| std::io::Error::other("content drain allocation unavailable"))?;
        payload.resize(self.length, 0);
        let payload_at = self
            .offset
            .checked_add(HEADER_BYTES as u64)
            .ok_or(ReplayError::LengthOverflow)?;
        self.segment.read_at(payload_at, &mut payload)?;
        let mut trailer = [0; DIGEST_BYTES];
        self.segment.read_at(
            payload_at
                .checked_add(self.length as u64)
                .ok_or(ReplayError::LengthOverflow)?,
            &mut trailer,
        )?;
        let mut hash = Sha256::new();
        hash.update(header);
        hash.update(&payload);
        let digest: [u8; DIGEST_BYTES] = hash.finalize().into();
        if digest != self.digest || digest != trailer {
            return Err(ReplayError::Integrity);
        }
        Ok(payload)
    }
}

struct WriterState {
    segment: Option<Arc<Segment>>,
    offset: usize,
}

pub(crate) struct OverflowWriter {
    factory: OverflowFactory,
    quota: Arc<OverflowQuota>,
    segment_bytes: usize,
    directory: OnceLock<Arc<DirectoryOwner>>,
    state: Mutex<WriterState>,
}

impl OverflowFactory {
    /// Open the exclusive Content-only root. Startup holds the lock while
    /// discarding previous-process scratch, whose sequence tail is uncertain.
    pub(crate) fn open_content_root(
        root: &Path,
        content_lock: Arc<VerifiedFile>,
        quota: Arc<OverflowQuota>,
        expected_root: [u64; 2],
    ) -> Result<Self, ReplayError> {
        let root = secure_path::prepare_content_root(root, expected_root)?;
        Ok(Self {
            root,
            content_lock: Some(content_lock),
            content_quota: Some(quota),
            segment_limit: MAX_CONTENT_SEGMENTS,
        })
    }

    pub(crate) fn quota(&self) -> Option<Arc<OverflowQuota>> {
        self.content_quota.clone()
    }

    pub(crate) fn discard_content_orphan(
        &self,
        name: &str,
        expected: [u64; 2],
    ) -> Result<(), ReplayError> {
        if self.content_lock.is_none() {
            return Err(ReplayError::UnsafePath);
        }
        secure_path::discard_content_orphan(&self.root, name, expected)
    }

    #[cfg(test)]
    pub(crate) fn with_segment_limit_for_test(mut self, limit: usize) -> Self {
        assert!(self.content_quota.is_some());
        self.segment_limit = limit;
        self
    }

    pub(crate) fn writer(&self, quota: Arc<OverflowQuota>, segment_bytes: usize) -> OverflowWriter {
        OverflowWriter {
            factory: self.clone(),
            quota: self.quota().unwrap_or(quota),
            segment_bytes: segment_bytes.max(HEADER_BYTES + DIGEST_BYTES),
            directory: OnceLock::new(),
            state: Mutex::new(WriterState {
                segment: None,
                offset: 0,
            }),
        }
    }
}

impl OverflowWriter {
    pub(crate) fn append(
        &self,
        sequence: u64,
        payload: &[u8],
    ) -> Result<OverflowRange, ReplayError> {
        if self.factory.content_lock.is_some() {
            self.factory.root.recheck_content_identity()?;
        }
        let length = HEADER_BYTES
            .checked_add(payload.len())
            .and_then(|bytes| bytes.checked_add(DIGEST_BYTES))
            .ok_or(ReplayError::LengthOverflow)?;
        let directory = if let Some(directory) = self.directory.get() {
            Arc::clone(directory)
        } else {
            // Filesystem creation and disposal never span the offset/state lock.
            let created = Arc::new(DirectoryOwner {
                directory: secure_path::create_request_directory(&self.factory.root)?,
                quota: Arc::clone(&self.quota),
                failed_reserved: AtomicUsize::new(0),
                failed_retained: AtomicU64::new(0),
                failed_segments: AtomicUsize::new(0),
                content_lock: self.factory.content_lock.clone(),
            });
            let _ = self.directory.set(Arc::clone(&created));
            let retained = Arc::clone(self.directory.get().unwrap());
            drop(created);
            retained
        };
        let mut spare = None;
        let (segment, offset) = loop {
            let mut state = lock(&self.state);
            let needs_segment = state.segment.is_none()
                || (state.offset != 0 && state.offset.saturating_add(length) > self.segment_bytes);
            if needs_segment {
                let Some(replacement) = spare.take() else {
                    drop(state);
                    self.quota.reserve_segment(self.factory.segment_limit)?;
                    let created = secure_path::create_file(&directory.directory, "content");
                    let (entry, file) = match created {
                        Ok(created) => created,
                        Err(error) => {
                            // A failed create/verification may have left an
                            // entry. Keep its slot until directory cleanup.
                            if self.factory.content_lock.is_some() {
                                directory.failed_segments.fetch_add(1, Ordering::Relaxed);
                            } else {
                                self.quota.live_segments.fetch_sub(1, Ordering::AcqRel);
                            }
                            return Err(error);
                        }
                    };
                    self.quota.created_segments.fetch_add(1, Ordering::Relaxed);
                    spare = Some(Arc::new(Segment {
                        directory: Arc::clone(&directory),
                        entry,
                        file: Mutex::new(Some(file)),
                        reserved: AtomicUsize::new(0),
                        retained: AtomicU64::new(0),
                    }));
                    continue;
                };
                let retired = state.segment.replace(replacement);
                state.offset = 0;
                drop(state);
                drop(retired);
                continue;
            }
            let next = state
                .offset
                .checked_add(length)
                .ok_or(ReplayError::LengthOverflow)?;
            self.quota.reserve(length)?;
            let segment = Arc::clone(state.segment.as_ref().unwrap());
            segment.reserved.fetch_add(length, Ordering::Relaxed);
            let offset = state.offset as u64;
            state.offset = next;
            break (segment, offset);
        };
        drop(spare);
        // No sequence, pending, quota, or writer-state lock spans encoded IO.
        let mut header = [0; HEADER_BYTES];
        header[..8].copy_from_slice(MAGIC);
        header[8..16].copy_from_slice(&sequence.to_be_bytes());
        header[16..24].copy_from_slice(&(payload.len() as u64).to_be_bytes());
        let mut hash = Sha256::new();
        hash.update(header);
        hash.update(payload);
        let digest: [u8; DIGEST_BYTES] = hash.finalize().into();
        segment.write_at(offset, &header)?;
        let payload_at = offset
            .checked_add(HEADER_BYTES as u64)
            .ok_or(ReplayError::LengthOverflow)?;
        segment.write_at(payload_at, payload)?;
        segment.write_at(
            payload_at
                .checked_add(payload.len() as u64)
                .ok_or(ReplayError::LengthOverflow)?,
            &digest,
        )?;
        {
            let mut handle = lock(&segment.file);
            handle.as_mut().ok_or(ReplayError::AfterTerminal)?.flush()?;
        }
        if self.factory.content_lock.is_some() {
            self.factory.root.recheck_content_identity()?;
        }
        Ok(OverflowRange {
            segment,
            offset,
            length: payload.len(),
            sequence,
            digest,
        })
    }

    /// Release the writer's current segment; ranges keep only their own backing.
    pub(crate) fn seal(&self) {
        let consumed = {
            let mut state = lock(&self.state);
            state.offset = 0;
            state.segment.take()
        };
        drop(consumed);
    }
}

#[cfg(test)]
#[path = "overflow_tests.rs"]
mod tests;
