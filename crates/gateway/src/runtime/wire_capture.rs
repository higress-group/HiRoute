//! Optional managed capture of actual upstream entities, independent of semantic
//! observation. No headers, local files, parsing, encoding or network I/O occur here.
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use hiroute_control_protocol::upstream_capture::{LEGACY_BODY_BYTES, LEGACY_UPLOAD_SCHEMA};
use hiroute_gateway_core::runtime::attempt::{
    AttemptError, AttemptRequestBodyReader, AttemptResponseObserver,
};
use hiroute_gateway_core::runtime::body::ChargedBytes;
use serde::Serialize;

use crate::server::core_runtime::observation::upstream_capture::UpstreamCaptureSender;

// Bound live foreground copies as well as the sender's completed-work queue.
const MAX_ACTIVE_CAPTURES: usize = 16;
const MAX_ACTIVE_BYTES: usize = MAX_ACTIVE_CAPTURES * 2 * LEGACY_BODY_BYTES;
// One atomic word holds both occupancies. A failed byte check never takes a
// temporary slot that could reject another capture or inflate the peak.
const SLOT_CHARGE: usize = 2 * MAX_ACTIVE_BYTES;
static ACTIVE_CAPTURES: ActiveCaptureBudget = ActiveCaptureBudget::new();

pub(crate) enum ActiveCaptureRejection {
    Slots,
    Bytes,
}

pub(crate) struct ActiveCaptureResources {
    pub(crate) slots: usize,
    pub(crate) reserved_bytes: usize,
    pub(crate) peak_slots: usize,
    pub(crate) peak_reserved_bytes: usize,
}

pub(crate) fn active_capture_resources() -> ActiveCaptureResources {
    ACTIVE_CAPTURES.resources()
}

struct ActiveCaptureBudget {
    used: AtomicUsize,
    peak_slots: AtomicUsize,
    peak_reserved_bytes: AtomicUsize,
}

impl ActiveCaptureBudget {
    const fn new() -> Self {
        Self {
            used: AtomicUsize::new(0),
            peak_slots: AtomicUsize::new(0),
            peak_reserved_bytes: AtomicUsize::new(0),
        }
    }

    fn reserve(&self, bytes: usize) -> Result<ActiveCapturePermit<'_>, ActiveCaptureRejection> {
        let previous = self
            .used
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                let slots = used / SLOT_CHARGE;
                let reserved_bytes = used % SLOT_CHARGE;
                if slots == MAX_ACTIVE_CAPTURES || bytes > MAX_ACTIVE_BYTES - reserved_bytes {
                    return None;
                }
                Some(used + SLOT_CHARGE + bytes)
            })
            .map_err(|used| {
                if used / SLOT_CHARGE == MAX_ACTIVE_CAPTURES {
                    ActiveCaptureRejection::Slots
                } else {
                    ActiveCaptureRejection::Bytes
                }
            })?;
        let slots = previous / SLOT_CHARGE + 1;
        let reserved_bytes = previous % SLOT_CHARGE + bytes;
        if slots > self.peak_slots.load(Ordering::Relaxed) {
            self.peak_slots.fetch_max(slots, Ordering::Relaxed);
        }
        if reserved_bytes > self.peak_reserved_bytes.load(Ordering::Relaxed) {
            self.peak_reserved_bytes
                .fetch_max(reserved_bytes, Ordering::Relaxed);
        }
        Ok(ActiveCapturePermit {
            budget: self,
            charge: SLOT_CHARGE + bytes,
        })
    }

    fn resources(&self) -> ActiveCaptureResources {
        let used = self.used.load(Ordering::Relaxed);
        let slots = used / SLOT_CHARGE;
        let reserved_bytes = used % SLOT_CHARGE;
        ActiveCaptureResources {
            slots,
            reserved_bytes,
            // Include the sampled occupancy even if its reservation is still
            // publishing the high-water marks on another thread.
            peak_slots: self.peak_slots.load(Ordering::Relaxed).max(slots),
            peak_reserved_bytes: self
                .peak_reserved_bytes
                .load(Ordering::Relaxed)
                .max(reserved_bytes),
        }
    }
}

struct ActiveCapturePermit<'a> {
    budget: &'a ActiveCaptureBudget,
    charge: usize,
}

impl Drop for ActiveCapturePermit<'_> {
    fn drop(&mut self) {
        self.budget.used.fetch_sub(self.charge, Ordering::Relaxed);
    }
}

#[derive(Serialize)]
pub(crate) struct CapturedBody {
    pub(crate) bytes: Vec<u8>,
    pub(crate) observed_bytes: u64,
    /// Actual entity EOF; a complete entity can still exceed the retained cap.
    pub(crate) complete: bool,
    pub(crate) truncated: bool,
}

#[derive(Serialize)]
pub(crate) struct CompletedCapture {
    pub(crate) schema_version: &'static str,
    pub(crate) request_id: String,
    pub(crate) attempt_ordinal: u32,
    pub(crate) upstream_protocol: String,
    pub(crate) profile_digest: String,
    pub(crate) streaming: bool,
    pub(crate) request: CapturedBody,
    pub(crate) response: CapturedBody,
    pub(crate) response_status: Option<u16>,
}

struct BodyCapture {
    limit: usize,
    bytes: Mutex<Vec<u8>>,
    observed: AtomicU64,
    ended: AtomicBool,
    dropped: AtomicBool,
}

impl BodyCapture {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            bytes: Mutex::default(),
            observed: AtomicU64::default(),
            ended: AtomicBool::default(),
            dropped: AtomicBool::default(),
        }
    }

    fn append(&self, bytes: &[u8]) {
        self.observed
            .fetch_add(bytes.len() as u64, Ordering::Relaxed);
        // Once a gap occurs, keep a truthful contiguous prefix only.
        if self.dropped.load(Ordering::Relaxed) {
            return;
        }
        // The request writer and upstream reader never wait for capture work.
        let Ok(mut stored) = self.bytes.try_lock() else {
            self.dropped.store(true, Ordering::Relaxed);
            return;
        };
        let retained = bytes.len().min(self.limit.saturating_sub(stored.len()));
        if retained != 0 {
            // Grow geometrically within the cap; small requests do not retain
            // two full-size capture buffers or pay quadratic reallocation cost.
            let required = stored.len() + retained;
            if required > stored.capacity() {
                let capacity = required
                    .max(stored.capacity().saturating_mul(2))
                    .min(self.limit);
                let additional = capacity - stored.len();
                if stored.try_reserve_exact(additional).is_err() {
                    self.dropped.store(true, Ordering::Relaxed);
                    return;
                }
            }
            stored.extend_from_slice(&bytes[..retained]);
        }
        if retained < bytes.len() {
            self.dropped.store(true, Ordering::Relaxed);
        }
    }

    fn finish(&mut self) -> CapturedBody {
        let bytes = std::mem::take(self.bytes.get_mut().unwrap_or_else(|p| p.into_inner()));
        CapturedBody {
            observed_bytes: self.observed.load(Ordering::Relaxed),
            complete: self.ended.load(Ordering::Relaxed),
            truncated: self.dropped.load(Ordering::Relaxed),
            bytes,
        }
    }
}

struct Capture {
    sender: UpstreamCaptureSender,
    metadata: Option<CompletedCapture>,
    request: BodyCapture,
    response: BodyCapture,
    response_status: AtomicUsize,
    promoted_ordinal: AtomicU32,
    _permit: ActiveCapturePermit<'static>,
}

/// Keeps a prepared capture alive until its attempt is promoted or discarded.
pub(crate) struct PendingCapture(Arc<Capture>);

impl PendingCapture {
    pub(crate) fn promoted(self, ordinal: u32) {
        self.0.promoted_ordinal.store(ordinal, Ordering::Release);
    }
}

impl std::fmt::Debug for Capture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManagedUpstreamCapture")
            .finish_non_exhaustive()
    }
}

impl AttemptResponseObserver for Capture {
    fn response_head(&self, status: u16) {
        self.response_status
            .store(usize::from(status), Ordering::Relaxed);
    }

    fn response_body(&self, bytes: &[u8]) {
        self.response.append(bytes);
    }

    fn response_end(&self) {
        self.response.ended.store(true, Ordering::Relaxed);
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let ordinal = self.promoted_ordinal.load(Ordering::Acquire);
        if let Some(mut capture) = self.metadata.take()
            && ordinal != 0
        {
            capture.attempt_ordinal = ordinal;
            capture.request = self.request.finish();
            capture.response = self.response.finish();
            capture.response_status = match self.response_status.load(Ordering::Relaxed) {
                0 => None,
                status => Some(status as u16),
            };
            // Ownership transfer only; encoding and authenticated delivery run off-path.
            self.sender.submit(capture);
        }
    }
}

pub(crate) fn wrap(
    body: Box<dyn AttemptRequestBodyReader>,
    sender: UpstreamCaptureSender,
    request_id: String,
    upstream_protocol: String,
    profile_digest: String,
    streaming: bool,
) -> (Box<dyn AttemptRequestBodyReader>, Option<PendingCapture>) {
    wrap_with_budget(
        &ACTIVE_CAPTURES,
        body,
        sender,
        request_id,
        upstream_protocol,
        profile_digest,
        streaming,
    )
}

fn wrap_with_budget(
    budget: &'static ActiveCaptureBudget,
    body: Box<dyn AttemptRequestBodyReader>,
    sender: UpstreamCaptureSender,
    request_id: String,
    upstream_protocol: String,
    profile_digest: String,
    streaming: bool,
) -> (Box<dyn AttemptRequestBodyReader>, Option<PendingCapture>) {
    let limits = sender.limits;
    let permit = match budget.reserve(limits.request_bytes() + limits.response_bytes()) {
        Ok(permit) => permit,
        Err(reason) => {
            sender.record_admission_drop(reason);
            return (body, None);
        }
    };
    let empty = || CapturedBody {
        bytes: Vec::new(),
        observed_bytes: 0,
        complete: false,
        truncated: false,
    };
    let capture = Arc::new(Capture {
        sender,
        metadata: Some(CompletedCapture {
            schema_version: LEGACY_UPLOAD_SCHEMA,
            request_id,
            attempt_ordinal: 0,
            upstream_protocol,
            profile_digest,
            streaming,
            request: empty(),
            response: empty(),
            response_status: None,
        }),
        request: BodyCapture::new(limits.request_bytes()),
        response: BodyCapture::new(limits.response_bytes()),
        response_status: AtomicUsize::new(0),
        promoted_ordinal: AtomicU32::new(0),
        _permit: permit,
    });
    (
        Box::new(CapturedReader {
            inner: body,
            capture: capture.clone(),
        }),
        Some(PendingCapture(capture)),
    )
}

struct CapturedReader {
    inner: Box<dyn AttemptRequestBodyReader>,
    capture: Arc<Capture>,
}

impl std::fmt::Debug for CapturedReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CapturedRequestReader")
            .finish_non_exhaustive()
    }
}

impl AttemptRequestBodyReader for CapturedReader {
    fn response_observer(&self) -> Option<Arc<dyn AttemptResponseObserver>> {
        Some(self.capture.clone())
    }
    fn visible_bytes(&self) -> usize {
        self.inner.visible_bytes()
    }
    fn max_chunk_bytes(&self) -> usize {
        self.inner.max_chunk_bytes()
    }
    fn high_water_bytes(&self) -> usize {
        self.inner.high_water_bytes()
    }
    fn next_chunk(&mut self) -> Result<Option<ChargedBytes>, AttemptError> {
        let chunk = self.inner.next_chunk()?;
        if let Some(bytes) = &chunk {
            self.capture.request.append(bytes.bytes());
        } else {
            self.capture.request.ended.store(true, Ordering::Relaxed);
        }
        Ok(chunk)
    }
    fn release(&mut self) {
        self.inner.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_binary_bytes_and_empty_eof_are_distinct_from_missing_entity() {
        let mut body = BodyCapture::new(LEGACY_BODY_BYTES);
        assert!(!body.finish().complete);
        body.append(&[0xff, 0, b'\n']);
        body.ended.store(true, Ordering::Relaxed);
        let captured = body.finish();
        assert_eq!(captured.bytes, [0xff, 0, b'\n']);
        assert_eq!(captured.observed_bytes, 3);
        assert!(captured.complete);
        assert!(!captured.truncated);
        let mut empty = BodyCapture::new(LEGACY_BODY_BYTES);
        empty.ended.store(true, Ordering::Relaxed);
        assert!(empty.finish().complete);
    }

    #[test]
    fn oversized_stream_retains_bounded_prefix_and_actual_eof() {
        let mut body = BodyCapture::new(LEGACY_BODY_BYTES);
        for _ in 0..5 {
            body.append(&vec![b'x'; 65536]);
        }
        body.ended.store(true, Ordering::Relaxed);
        let captured = body.finish();
        assert_eq!(captured.bytes.len(), LEGACY_BODY_BYTES);
        assert_eq!(captured.observed_bytes, 5 * 65536);
        assert!(captured.complete);
        assert!(captured.truncated);
    }

    #[test]
    fn each_direction_preserves_its_own_prefix_and_counts_bytes_past_it() {
        let mut request = BodyCapture::new(512 * 1024);
        let mut response = BodyCapture::new(1024 * 1024);
        let request_body = vec![0xfe; 500 * 1024];
        request.append(&request_body);
        request.ended.store(true, Ordering::Relaxed);
        for value in 0..9 {
            response.append(&vec![value; 128 * 1024]);
        }
        let request = request.finish();
        let response = response.finish();
        assert_eq!(request.bytes, request_body);
        assert_eq!(request.observed_bytes, 500 * 1024);
        assert!(request.complete && !request.truncated);
        assert_eq!(response.bytes.len(), 1024 * 1024);
        for (index, chunk) in response.bytes.chunks_exact(128 * 1024).enumerate() {
            assert!(chunk.iter().all(|byte| *byte == index as u8));
        }
        assert_eq!(response.observed_bytes, 1152 * 1024);
        assert!(!response.complete && response.truncated);
    }

    #[test]
    fn contention_drops_capture_bytes_without_waiting() {
        let mut body = BodyCapture::new(LEGACY_BODY_BYTES);
        let lock = body.bytes.lock().unwrap();
        body.append(b"unavailable");
        drop(lock);
        let captured = body.finish();
        assert_eq!(captured.observed_bytes, 11);
        assert!(captured.bytes.is_empty());
        assert!(captured.truncated);
        assert!(!captured.complete);
    }
}

#[cfg(test)]
#[path = "wire_capture/admission_tests.rs"]
mod admission_tests;
