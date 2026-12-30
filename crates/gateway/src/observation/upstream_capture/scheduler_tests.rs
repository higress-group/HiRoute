use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;

use async_trait::async_trait;
use hiroute_control_protocol::upstream_capture::{
    LEGACY_BODY_BYTES, UpstreamCaptureLimits, decode_compact_upload,
};
use tokio::sync::mpsc;

use super::super::{QUEUE_BYTES, QUEUE_RECORDS, UpstreamCaptureQueue, tests::capture};
use super::*;

const WATCHDOG: Duration = Duration::from_secs(2);
const DEFERRED: Timing = Timing {
    initial_backoff: MAX_BACKOFF,
    ..TIMING
};
const IMMEDIATE: Timing = Timing {
    initial_backoff: Duration::ZERO,
    ..TIMING
};

#[derive(Clone, Copy)]
enum Action {
    NeverReplies,
    Transient,
    Rejected,
    Receipt { duplicate: bool },
}

#[derive(PartialEq)]
struct Call {
    instance: InstanceIdentity,
    source: BundleVersion,
    capture_id: String,
    payload: Vec<u8>,
}

struct ScriptedPort {
    script: Mutex<VecDeque<Action>>,
    calls: mpsc::UnboundedSender<Call>,
    active: AtomicBool,
}

struct InFlight<'a>(&'a AtomicBool);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

#[async_trait]
impl UpstreamCapturePort for ScriptedPort {
    async fn upload(
        &self,
        instance: &InstanceIdentity,
        source: &BundleVersion,
        capture_id: &str,
        payload: &[u8],
    ) -> Result<bool, UploadError> {
        assert!(!self.active.swap(true, Ordering::Relaxed));
        let _flight = InFlight(&self.active);
        let action = self.script.lock().unwrap().pop_front().expect("extra RPC");
        self.calls
            .send(Call {
                instance: instance.clone(),
                source: source.clone(),
                capture_id: capture_id.to_owned(),
                payload: payload.to_vec(),
            })
            .unwrap_or_else(|_| panic!("test call receiver closed"));
        match action {
            Action::NeverReplies => pending().await,
            Action::Transient => Err(UploadError::Transient),
            Action::Rejected => Err(UploadError::Rejected),
            Action::Receipt { duplicate } => Ok(duplicate),
        }
    }
}

fn scripted(
    actions: impl IntoIterator<Item = Action>,
) -> (ScriptedPort, mpsc::UnboundedReceiver<Call>) {
    let (calls, receiver) = mpsc::unbounded_channel();
    let port = ScriptedPort {
        script: Mutex::new(actions.into_iter().collect()),
        calls,
        active: AtomicBool::default(),
    };
    (port, receiver)
}

fn instance() -> InstanceIdentity {
    InstanceIdentity {
        namespace: "test".into(),
        service_account: "gateway".into(),
        pod_name: "gateway-test".into(),
        pod_uid: "pod-test".into(),
        process_epoch: "process-test".into(),
    }
}

fn source(revision: u64) -> BundleVersion {
    BundleVersion {
        bundle_revision: revision,
        workspace_id: "test-workspace".into(),
        control_epoch: "test-epoch".into(),
        bundle_sha256: vec![231; 32],
    }
}

fn enqueue(queue: &UpstreamCaptureQueue, revision: u64, body_bytes: usize) -> bool {
    let sender = queue.for_source(source(revision), UpstreamCaptureLimits::default());
    sender.submit(capture(body_bytes))
}

fn take_calls(calls: &mut mpsc::UnboundedReceiver<Call>) -> Vec<Call> {
    std::iter::from_fn(|| calls.try_recv().ok()).collect()
}

async fn wait_for_calls(calls: &mut mpsc::UnboundedReceiver<Call>, count: usize) -> Vec<Call> {
    let mut observed = Vec::new();
    for _ in 0..count {
        observed.push(calls.recv().await.expect("port dropped"));
    }
    observed
}

fn assert_released(queue: &UpstreamCaptureQueue) {
    let snapshot = queue.snapshot();
    assert_eq!(snapshot.queued, 0);
    assert_eq!(snapshot.queued_bytes, 0);
    assert_eq!(queue.records.available_permits(), QUEUE_RECORDS);
}

#[tokio::test]
async fn first_rpc_timeout_lets_second_capture_upload_during_backoff() {
    let (queue, worker) = UpstreamCaptureQueue::new();
    assert!(enqueue(&queue, 1, 0));
    assert!(enqueue(&queue, 2, 0));
    let (port, mut calls) = scripted([Action::NeverReplies, Action::Receipt { duplicate: false }]);
    let instance = instance();
    let mut run = Box::pin(worker.run_with_timing(
        &port,
        &instance,
        Timing {
            attempt_timeout: Duration::ZERO,
            ..DEFERRED
        },
    ));
    let calls = tokio::select! {
        () = &mut run => panic!("worker closed with live senders"),
        calls = timeout(WATCHDOG, wait_for_calls(&mut calls, 2)) => calls.unwrap(),
    };
    assert!(calls[0].source == source(1));
    assert!(calls[1].source == source(2));
    assert!(!port.active.load(Ordering::Relaxed));
    let snapshot = queue.snapshot();
    assert_eq!(snapshot.uploaded, 1);
    assert_eq!(snapshot.retries, 1);
    assert_eq!(snapshot.queued, 1);
    assert_eq!(snapshot.transient_dropped, 0);

    drop(run);
    assert_released(&queue);
    assert_eq!(queue.snapshot().retired, 1);
}

#[tokio::test]
async fn ready_work_alternates_and_continuous_failures_stop_at_attempt_limit() {
    let (queue, worker) = UpstreamCaptureQueue::new();
    assert!(enqueue(&queue, 1, 0));
    assert!(enqueue(&queue, 2, 0));
    let counters = queue.counters.clone();
    let budget = queue.budget.clone();
    let records = queue.records.clone();
    drop(queue);

    let mut actions = vec![Action::Transient; 13];
    actions[2] = Action::Rejected;
    let (port, mut calls) = scripted(actions);
    timeout(
        WATCHDOG,
        worker.run_with_timing(&port, &instance(), IMMEDIATE),
    )
    .await
    .unwrap();
    let calls = take_calls(&mut calls);
    let revisions: Vec<_> = calls
        .iter()
        .map(|call| call.source.bundle_revision)
        .collect();
    assert_eq!(revisions, [1, 1, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1]);
    assert_eq!(counters.retries.load(Ordering::Relaxed), 11);
    assert_eq!(counters.transient_dropped.load(Ordering::Relaxed), 1);
    assert_eq!(counters.rejected.load(Ordering::Relaxed), 1);
    assert_eq!(counters.uploaded.load(Ordering::Relaxed), 0);
    assert_eq!(counters.retired.load(Ordering::Relaxed), 0);
    assert_eq!(counters.queued.load(Ordering::Relaxed), 0);
    assert_eq!(budget.available_permits(), QUEUE_BYTES);
    assert_eq!(records.available_permits(), QUEUE_RECORDS);
}

#[tokio::test]
async fn retries_preserve_identity_version_and_payload_for_success_and_duplicate_receipts() {
    let (queue, worker) = UpstreamCaptureQueue::new();
    let legacy_bytes = 8192;
    let compact_bytes = LEGACY_BODY_BYTES + 1;
    assert!(enqueue(&queue, 11, legacy_bytes));
    assert!(enqueue(&queue, 12, compact_bytes));
    let (port, mut calls) = scripted([
        Action::Transient,
        Action::Receipt { duplicate: true },
        Action::Transient,
        Action::Receipt { duplicate: false },
    ]);
    let instance = instance();
    tokio::select! {
        () = worker.run_with_timing(&port, &instance, IMMEDIATE) => panic!("worker closed with live senders"),
        result = timeout(WATCHDOG, wait_for_calls(&mut calls, 4)) => {
            let calls = result.unwrap();
            assert!(calls[0].source == source(11));
            assert!(calls[2].source == source(12));
            assert!(calls[0].instance == instance);
            assert!(calls[2].instance == instance);
            assert!(calls[0] == calls[1]);
            assert!(calls[2] == calls[3]);
            assert_ne!(calls[0].capture_id, calls[2].capture_id);
            let small = decode_compact_upload(&calls[0].payload).unwrap().unwrap();
            assert!(small.request.unwrap().bytes == vec![255; legacy_bytes]);
            assert!(small.response.unwrap().bytes == vec![255; legacy_bytes]);
            let compact = decode_compact_upload(&calls[2].payload).unwrap().unwrap();
            assert!(compact.request.unwrap().bytes == vec![255; compact_bytes]);
            assert!(compact.response.unwrap().bytes == vec![255; compact_bytes]);
        }
    }
    let snapshot = queue.snapshot();
    assert_eq!(snapshot.uploaded, 2);
    assert_eq!(snapshot.duplicates, 1);
    assert_eq!(snapshot.retries, 2);
    assert_eq!(snapshot.retired, 0);
    assert_released(&queue);
}

#[tokio::test]
async fn deferred_active_and_channel_records_share_record_limit_and_retire_on_cancel() {
    let (queue, worker) = UpstreamCaptureQueue::new();
    assert!(enqueue(&queue, 1, 0));
    assert!(enqueue(&queue, 2, 0));
    let (port, mut calls) = scripted([Action::Transient, Action::NeverReplies]);
    let instance = instance();
    let mut run = Box::pin(worker.run_with_timing(&port, &instance, DEFERRED));
    tokio::select! {
        () = &mut run => panic!("worker closed with live senders"),
        result = timeout(WATCHDOG, wait_for_calls(&mut calls, 2)) => {
            assert!(result.unwrap()[1].source == source(2));
        }
    }
    let snapshot = queue.snapshot();
    assert_eq!(snapshot.queued, 2);
    assert_eq!(snapshot.retries, 1);
    assert!(port.active.load(Ordering::Relaxed));
    for revision in 3..=QUEUE_RECORDS as u64 {
        assert!(enqueue(&queue, revision, 0));
    }
    assert!(!enqueue(&queue, QUEUE_RECORDS as u64 + 1, 0));
    let snapshot = queue.snapshot();
    assert_eq!(snapshot.queued, QUEUE_RECORDS as u64);
    assert!(snapshot.queued_bytes < QUEUE_BYTES);
    assert_eq!(snapshot.queue_dropped, 1);

    drop(run);
    assert!(!port.active.load(Ordering::Relaxed));
    assert_released(&queue);
    assert_eq!(queue.snapshot().retired, QUEUE_RECORDS as u64);
    assert!(!enqueue(&queue, 99, 0));
    assert_released(&queue);
    let snapshot = queue.snapshot();
    assert_eq!(snapshot.queue_dropped, 2);
    assert_eq!(snapshot.retired, QUEUE_RECORDS as u64);
}

#[tokio::test]
async fn deferred_compact_uploads_hold_byte_credit_after_channel_drains() {
    let (queue, worker) = UpstreamCaptureQueue::new();
    let body_bytes = 1024 * 1024;
    for revision in 1..=3 {
        assert!(enqueue(&queue, revision, body_bytes));
    }
    assert!(enqueue(&queue, 4, 0));
    let (port, mut calls) = scripted([
        Action::Transient,
        Action::Transient,
        Action::Transient,
        Action::Receipt { duplicate: false },
    ]);
    let instance = instance();
    let mut run = Box::pin(worker.run_with_timing(&port, &instance, DEFERRED));
    tokio::select! {
        () = &mut run => panic!("worker closed with live senders"),
        result = timeout(WATCHDOG, wait_for_calls(&mut calls, 4)) => {
            assert!(result.unwrap()[3].source == source(4));
        }
    }
    let snapshot = queue.snapshot();
    assert_eq!(snapshot.queued, 3);
    assert_eq!(snapshot.retries, 3);
    assert_eq!(snapshot.uploaded, 1);
    assert!(snapshot.queued_bytes >= 6 * body_bytes);
    assert!(!enqueue(&queue, 5, body_bytes));
    assert_eq!(queue.snapshot().queue_dropped, 1);

    drop(run);
    assert_released(&queue);
    assert_eq!(queue.snapshot().retired, 3);
}

#[test]
fn production_timing_preserves_deadline_and_exponential_backoff() {
    assert_eq!(TIMING.attempt_timeout, Duration::from_secs(10));
    let backoffs: Vec<_> = (1..MAX_ATTEMPTS)
        .map(|attempt| TIMING.backoff(attempt).as_millis())
        .collect();
    assert_eq!(
        backoffs,
        [100, 200, 400, 800, 1600, 3200, 5000, 5000, 5000, 5000, 5000]
    );
}
