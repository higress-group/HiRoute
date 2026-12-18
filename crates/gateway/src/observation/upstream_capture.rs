//! Optional wire capture has its own volatile, byte-bounded delivery queue.
//! Admission never waits for management and does not share Tier 1 WAL credit.
#[path = "upstream_capture/scheduler.rs"]
mod scheduler;

use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use hiroute_control_protocol::{
    tier2::v1::{CompactWireBodyV1, CompactWireCaptureV1},
    upstream_capture::{LEGACY_BODY_BYTES, UpstreamCaptureLimits, encode_compact_upload},
    v1::{BundleVersion, InstanceIdentity},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};

use crate::runtime::wire_capture::{
    ActiveCaptureRejection, CompletedCapture, active_capture_resources,
};

const QUEUE_BYTES: usize = 8 * 1024 * 1024;
const QUEUE_RECORDS: usize = 64;

#[derive(Default)]
struct Counters {
    queued: AtomicU64,
    uploaded: AtomicU64,
    duplicates: AtomicU64,
    queue_dropped: AtomicU64,
    retries: AtomicU64,
    transient_dropped: AtomicU64,
    rejected: AtomicU64,
    encoding_dropped: AtomicU64,
    retired: AtomicU64,
    admission_slot_dropped: AtomicU64,
    admission_byte_dropped: AtomicU64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct UpstreamCaptureSnapshot {
    pub queued: u64,
    pub queued_bytes: usize,
    pub uploaded: u64,
    pub duplicates: u64,
    pub queue_dropped: u64,
    pub retries: u64,
    pub transient_dropped: u64,
    pub rejected: u64,
    pub encoding_dropped: u64,
    pub retired: u64,
    /// Active capture refusals for this instance's queue, across bundle revisions.
    pub admission_slot_dropped: u64,
    /// Active byte budget refusals with a slot still available.
    pub admission_byte_dropped: u64,
    /// Active reservations across all Gateway instances in this process.
    pub active_slots: usize,
    pub active_reserved_bytes: usize,
    /// Process-lifetime high-water marks for active capture reservations.
    pub active_peak_slots: usize,
    pub active_peak_reserved_bytes: usize,
}

#[derive(Clone)]
pub(crate) struct UpstreamCaptureQueue {
    sender: mpsc::Sender<Submission>,
    budget: Arc<Semaphore>,
    records: Arc<Semaphore>,
    counters: Arc<Counters>,
}

#[derive(Clone)]
pub(crate) struct UpstreamCaptureSender {
    queue: UpstreamCaptureQueue,
    source: BundleVersion,
    pub(crate) limits: UpstreamCaptureLimits,
}

struct Submission {
    source: BundleVersion,
    payload: Payload,
    _bytes: OwnedSemaphorePermit,
    _record: OwnedSemaphorePermit,
    counters: Arc<Counters>,
    finished: bool,
}

impl Drop for Submission {
    fn drop(&mut self) {
        self.counters.queued.fetch_sub(1, Ordering::Relaxed);
        if !self.finished {
            self.counters.retired.fetch_add(1, Ordering::Relaxed);
        }
    }
}

pub(crate) struct UpstreamCaptureWorker {
    receiver: mpsc::Receiver<Submission>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum UploadError {
    Transient,
    Rejected,
}

#[async_trait]
pub(crate) trait UpstreamCapturePort: Send + Sync {
    async fn upload(
        &self,
        instance: &InstanceIdentity,
        source: &BundleVersion,
        capture_id: &str,
        payload: &[u8],
    ) -> Result<bool, UploadError>;
}

impl UpstreamCaptureQueue {
    pub(crate) fn new() -> (Self, UpstreamCaptureWorker) {
        let (sender, receiver) = mpsc::channel(QUEUE_RECORDS);
        (
            Self {
                sender,
                budget: Arc::new(Semaphore::new(QUEUE_BYTES)),
                records: Arc::new(Semaphore::new(QUEUE_RECORDS)),
                counters: Arc::default(),
            },
            UpstreamCaptureWorker { receiver },
        )
    }

    pub(crate) fn for_source(
        &self,
        source: BundleVersion,
        limits: UpstreamCaptureLimits,
    ) -> UpstreamCaptureSender {
        UpstreamCaptureSender {
            queue: self.clone(),
            source,
            limits,
        }
    }

    pub(crate) fn snapshot(&self) -> UpstreamCaptureSnapshot {
        let counters = &self.counters;
        let active = active_capture_resources();
        UpstreamCaptureSnapshot {
            queued: counters.queued.load(Ordering::Relaxed),
            queued_bytes: QUEUE_BYTES.saturating_sub(self.budget.available_permits()),
            uploaded: counters.uploaded.load(Ordering::Relaxed),
            duplicates: counters.duplicates.load(Ordering::Relaxed),
            queue_dropped: counters.queue_dropped.load(Ordering::Relaxed),
            retries: counters.retries.load(Ordering::Relaxed),
            transient_dropped: counters.transient_dropped.load(Ordering::Relaxed),
            rejected: counters.rejected.load(Ordering::Relaxed),
            encoding_dropped: counters.encoding_dropped.load(Ordering::Relaxed),
            retired: counters.retired.load(Ordering::Relaxed),
            admission_slot_dropped: counters.admission_slot_dropped.load(Ordering::Relaxed),
            admission_byte_dropped: counters.admission_byte_dropped.load(Ordering::Relaxed),
            active_slots: active.slots,
            active_reserved_bytes: active.reserved_bytes,
            active_peak_slots: active.peak_slots,
            active_peak_reserved_bytes: active.peak_reserved_bytes,
        }
    }
}

impl UpstreamCaptureSender {
    pub(crate) fn record_admission_drop(&self, reason: ActiveCaptureRejection) {
        let counters = &self.queue.counters;
        let counter = match reason {
            ActiveCaptureRejection::Slots => &counters.admission_slot_dropped,
            ActiveCaptureRejection::Bytes => &counters.admission_byte_dropped,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    /// Called by the attempt's Drop path. No serialization, I/O or blocking.
    pub(crate) fn submit(&self, capture: CompletedCapture) -> bool {
        // Both credits stay with the submission through upload and backoff.
        let body_bytes = capture
            .request
            .bytes
            .capacity()
            .saturating_add(capture.response.bytes.capacity());
        let text_bytes = capture
            .request_id
            .capacity()
            .saturating_add(capture.upstream_protocol.capacity())
            .saturating_add(capture.profile_digest.capacity());
        let source_bytes = self
            .source
            .workspace_id
            .capacity()
            .saturating_add(self.source.control_epoch.capacity())
            .saturating_add(self.source.bundle_sha256.capacity());
        let charge = body_bytes
            .saturating_add(text_bytes)
            .saturating_add(source_bytes.saturating_mul(2))
            .saturating_add(4096);
        let credits = u32::try_from(charge).ok().and_then(|charge| {
            let record = self.queue.records.clone().try_acquire_owned().ok()?;
            let bytes = self
                .queue
                .budget
                .clone()
                .try_acquire_many_owned(charge)
                .ok()?;
            Some((bytes, record))
        });
        let Some((bytes, record)) = credits else {
            self.queue
                .counters
                .queue_dropped
                .fetch_add(1, Ordering::Relaxed);
            return false;
        };
        self.queue.counters.queued.fetch_add(1, Ordering::Relaxed);
        let submission = Submission {
            source: self.source.clone(),
            payload: Payload::Captured(capture),
            _bytes: bytes,
            _record: record,
            counters: self.queue.counters.clone(),
            finished: false,
        };
        match self.queue.sender.try_send(submission) {
            Ok(()) => true,
            Err(error) => {
                // Queue admission failure is already classified, not shutdown
                // retirement of a previously accepted record.
                let mut submission = error.into_inner();
                submission.finished = true;
                self.queue
                    .counters
                    .queue_dropped
                    .fetch_add(1, Ordering::Relaxed);
                false
            }
        }
    }
}

enum Payload {
    Captured(CompletedCapture),
    Compact(Vec<u8>),
}

impl Payload {
    fn encode(&mut self) -> Option<Cow<'_, [u8]>> {
        if let Self::Captured(capture) = self
            && (capture.request.bytes.len() > LEGACY_BODY_BYTES
                || capture.response.bytes.len() > LEGACY_BODY_BYTES)
        {
            // The compact envelope replaces the original allocations. Its
            // framing fits within the submission's fixed metadata charge.
            *self = Self::Compact(encode_compact_capture(capture));
        }
        match self {
            // Byte-array JSON can expand beyond the held credit. Reproduce the
            // same bytes from the frozen capture for the current RPC only.
            Self::Captured(capture) => serde_json::to_vec(capture).ok().map(Cow::Owned),
            Self::Compact(payload) => Some(Cow::Borrowed(payload)),
        }
    }
}

fn encode_compact_capture(capture: &mut CompletedCapture) -> Vec<u8> {
    let compact_body = |body: &mut crate::runtime::wire_capture::CapturedBody| CompactWireBodyV1 {
        bytes: std::mem::take(&mut body.bytes),
        observed_bytes: body.observed_bytes,
        complete: body.complete,
        truncated: body.truncated,
    };
    encode_compact_upload(CompactWireCaptureV1 {
        request_id: std::mem::take(&mut capture.request_id),
        attempt_ordinal: capture.attempt_ordinal,
        upstream_protocol: std::mem::take(&mut capture.upstream_protocol),
        profile_digest: std::mem::take(&mut capture.profile_digest),
        streaming: capture.streaming,
        request: Some(compact_body(&mut capture.request)),
        response: Some(compact_body(&mut capture.response)),
        response_status: capture.response_status.map(u32::from),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::wire_capture::CapturedBody;
    use hiroute_control_protocol::upstream_capture::{
        LEGACY_UPLOAD_SCHEMA, MAX_UPLOAD_BYTES, decode_compact_upload,
    };

    pub(super) fn capture(bytes: usize) -> CompletedCapture {
        let body = || CapturedBody {
            bytes: vec![255; bytes],
            observed_bytes: bytes as u64,
            complete: true,
            truncated: false,
        };
        CompletedCapture {
            schema_version: LEGACY_UPLOAD_SCHEMA,
            request_id: "request/capture".into(),
            attempt_ordinal: 1,
            upstream_protocol: "responses".into(),
            profile_digest: "profile".into(),
            streaming: true,
            request: body(),
            response: body(),
            response_status: Some(200),
        }
    }

    #[test]
    fn maximum_capture_fits_upload_envelope_even_for_worst_case_json_bytes() {
        let max_body = 1024 * 1024;
        let wide = capture(max_body);
        assert!(serde_json::to_vec(&wide).unwrap().len() > MAX_UPLOAD_BYTES);
        let mut wide = Payload::Captured(wide);
        let payload = wide.encode().unwrap();
        assert!(payload.len() < MAX_UPLOAD_BYTES);
        let paired = decode_compact_upload(&payload).unwrap().unwrap();
        assert_eq!(paired.request.unwrap().bytes, vec![255; max_body]);
        assert_eq!(paired.response.unwrap().bytes, vec![255; max_body]);
        assert_eq!(paired.response_status, Some(200));
        let mut legacy = Payload::Captured(capture(LEGACY_BODY_BYTES));
        let legacy = legacy.encode().unwrap();
        assert!(decode_compact_upload(&legacy).is_none());
        assert_eq!(legacy[0], b'{');
    }

    #[test]
    fn maximum_capture_can_enter_empty_queue_and_saturation_is_bounded() {
        let (queue, mut worker) = UpstreamCaptureQueue::new();
        let limits = UpstreamCaptureLimits::new(1024, 1024).unwrap();
        let sender = queue.for_source(BundleVersion::default(), limits);
        for _ in 0..3 {
            assert!(sender.submit(capture(limits.request_bytes())));
        }
        assert!(!sender.submit(capture(limits.request_bytes())));
        assert!(queue.snapshot().queued_bytes < QUEUE_BYTES);
        assert_eq!(queue.snapshot().queue_dropped, 1);
        drop(worker.receiver.try_recv().unwrap());
        assert!(sender.submit(capture(limits.request_bytes())));
    }
}
