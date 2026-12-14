use super::*;

use hiroute_control_protocol::{upstream_capture::UpstreamCaptureLimits, v1::BundleVersion};
use hiroute_gateway_core::runtime::body::{BudgetTree, MemoryRole};

use crate::server::core_runtime::observation::upstream_capture::UpstreamCaptureQueue;

const REQUEST: &[u8] = b"upstream request";

#[derive(Debug)]
struct OneChunk(Option<ChargedBytes>);

impl AttemptRequestBodyReader for OneChunk {
    fn visible_bytes(&self) -> usize {
        self.0.as_ref().map_or(0, |chunk| chunk.bytes().len())
    }

    fn max_chunk_bytes(&self) -> usize {
        REQUEST.len()
    }

    fn next_chunk(&mut self) -> Result<Option<ChargedBytes>, AttemptError> {
        Ok(self.0.take())
    }

    fn release(&mut self) {
        self.0 = None;
    }
}

fn attempt(
    budget: &'static ActiveCaptureBudget,
    sender: &UpstreamCaptureSender,
) -> (Box<dyn AttemptRequestBodyReader>, Option<PendingCapture>) {
    let body_budget = BudgetTree::new(1024, 1024).unwrap().stream(1024).unwrap();
    let chunk =
        ChargedBytes::copy_from_opaque(&body_budget, MemoryRole::AttemptWire, REQUEST).unwrap();
    wrap_with_budget(
        budget,
        Box::new(OneChunk(Some(chunk))),
        sender.clone(),
        "request/capture-admission".into(),
        "responses".into(),
        "profile".into(),
        true,
    )
}

fn read_request(reader: &mut dyn AttemptRequestBodyReader) {
    assert_eq!(reader.visible_bytes(), REQUEST.len());
    assert_eq!(
        reader.next_chunk().unwrap().unwrap().bytes().as_ref(),
        REQUEST
    );
    assert!(reader.next_chunk().unwrap().is_none());
    reader.release();
}

fn hold_response(
    budget: &'static ActiveCaptureBudget,
    sender: &UpstreamCaptureSender,
) -> Arc<dyn AttemptResponseObserver> {
    let (mut reader, pending) = attempt(budget, sender);
    let observer = reader.response_observer().unwrap();
    pending.unwrap().promoted(1);
    read_request(reader.as_mut());
    observer.response_head(200);
    observer.response_body(b"data: partial\n\n");
    observer
}

#[test]
fn fifth_wide_capture_passes_through_and_counts_one_byte_refusal() {
    static BUDGET: ActiveCaptureBudget = ActiveCaptureBudget::new();
    let (holding_queue, _holding_worker) = UpstreamCaptureQueue::new();
    let (other_queue, _other_worker) = UpstreamCaptureQueue::new();
    let limits = UpstreamCaptureLimits::new(1024, 1024).unwrap();
    let holding_sender = holding_queue.for_source(BundleVersion::default(), limits);
    let other_sender = other_queue.for_source(BundleVersion::default(), limits);
    let mut held: Vec<_> = (0..4)
        .map(|_| hold_response(&BUDGET, &holding_sender))
        .collect();

    let (mut reader, pending) = attempt(&BUDGET, &other_sender);
    assert!(pending.is_none());
    assert!(reader.response_observer().is_none());
    read_request(reader.as_mut());
    drop(reader);

    let rejected = other_queue.snapshot();
    assert_eq!(rejected.admission_byte_dropped, 1);
    assert_eq!(rejected.admission_slot_dropped, 0);
    assert_eq!(rejected.queue_dropped, 0);
    assert_eq!(rejected.queued, 0);
    assert_eq!(holding_queue.snapshot().admission_byte_dropped, 0);
    let active = BUDGET.resources();
    assert_eq!(active.slots, 4);
    assert_eq!(active.reserved_bytes, 8 * 1024 * 1024);
    assert_eq!(active.peak_slots, 4);
    assert_eq!(active.peak_reserved_bytes, active.reserved_bytes);

    let finished = held.pop().unwrap();
    finished.response_end();
    drop(finished);
    assert_eq!(holding_queue.snapshot().queued, 1);
    let active = BUDGET.resources();
    assert_eq!(active.slots, 3);
    assert_eq!(active.reserved_bytes, 6 * 1024 * 1024);

    let recovered = hold_response(&BUDGET, &other_sender);
    recovered.response_end();
    drop(recovered);
    drop(held);
    let other = other_queue.snapshot();
    assert_eq!(other.queued, 1);
    assert_eq!(other.admission_byte_dropped, 1);
    assert_eq!(other.queue_dropped, 0);
    let active = BUDGET.resources();
    assert_eq!(active.slots, 0);
    assert_eq!(active.reserved_bytes, 0);
    assert_eq!(active.peak_slots, 4);
    assert_eq!(active.peak_reserved_bytes, 8 * 1024 * 1024);
}

#[test]
fn default_capture_limits_fill_sixteen_slots_and_count_only_slot_refusal() {
    static BUDGET: ActiveCaptureBudget = ActiveCaptureBudget::new();
    let (queue, _worker) = UpstreamCaptureQueue::new();
    let limits = UpstreamCaptureLimits::default();
    assert_eq!(limits.request_bytes(), 256 * 1024);
    assert_eq!(limits.response_bytes(), 256 * 1024);
    let sender = queue.for_source(BundleVersion::default(), limits);
    let mut held: Vec<_> = (0..16)
        .map(|_| {
            let (reader, pending) = attempt(&BUDGET, &sender);
            (reader, pending.unwrap())
        })
        .collect();

    let (_, missing) = attempt(&BUDGET, &sender);
    assert!(missing.is_none());
    assert_eq!(queue.snapshot().admission_slot_dropped, 1);
    assert_eq!(queue.snapshot().admission_byte_dropped, 0);
    assert_eq!(queue.snapshot().queue_dropped, 0);
    let active = BUDGET.resources();
    assert_eq!(active.slots, 16);
    assert_eq!(active.reserved_bytes, 8 * 1024 * 1024);

    // An unpromoted/cancelled attempt returns both reservations without submitting.
    drop(held.pop().unwrap());
    assert_eq!(BUDGET.resources().slots, 15);
    assert!(attempt(&BUDGET, &sender).1.is_some());
    drop(held);
    assert_eq!(queue.snapshot().queued, 0);
    assert_eq!(queue.snapshot().admission_slot_dropped, 1);
    let active = BUDGET.resources();
    assert_eq!(active.slots, 0);
    assert_eq!(active.reserved_bytes, 0);
    assert_eq!(active.peak_slots, 16);
    assert_eq!(active.peak_reserved_bytes, 8 * 1024 * 1024);
}
