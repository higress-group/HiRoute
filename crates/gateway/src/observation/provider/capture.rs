use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use hiroute_gateway_core::runtime::attempt::PrecommitEvent;
use hiroute_gateway_core::runtime::body::{BudgetTree, MemoryRole, Reservation, StreamBudget};
use tokio_util::sync::CancellationToken;

use crate::server::core_runtime::profiles::CandidateProtocolProfile;

use super::super::RequestObservation;
use super::super::request::AttemptObservation;

#[path = "capture/tracker.rs"]
mod tracker;

use tracker::CanonicalResponseTracker;

const CAPTURE_POLL_INTERVAL: Duration = Duration::from_millis(10);
const CAPTURE_METADATA_BYTES: usize = 512;
const CAPTURE_BEGIN_BYTES: usize = 4 * 1024;
// Reserve before copying. The native multiplier conservatively covers the
// raw copy and temporary decode/render allocations. Persistent decoder state
// and pending correlation units reserve the same budget independently, so a
// processed wire frame is released instead of charged for the whole response.
const CAPTURE_NATIVE_EXPANSION: usize = 8;
const CAPTURE_ACCEPTED_EXPANSION: usize = 2;
const MAX_CAPTURE_FRAME_BYTES: usize = 64 * 1024;

#[derive(Clone, Default)]
pub(in crate::server::core_runtime::observation) struct CanonicalCaptureProducer {
    shared: Arc<OnceLock<Option<Arc<CaptureShared>>>>,
    capacity_bytes: usize,
}

struct CaptureShared {
    sender: SyncSender<Box<CaptureJob>>,
    wake_queued: Arc<AtomicBool>,
    budget: StreamBudget,
    next_id: AtomicU64,
}

type CaptureReservation = Reservation;

struct CaptureStatus {
    finished: AtomicBool,
    completion: tokio::sync::Notify,
    failed: AtomicBool,
    terminal_enqueued: AtomicBool,
    reason: Mutex<Option<&'static str>>,
    // A normal cancellation terminates only after the admitted data prefix.
    admitted: AtomicU64,
    processed: AtomicU64,
    cancel: Mutex<Option<(u64, &'static str)>>,
}

#[derive(Clone)]
pub(in crate::server::core_runtime::observation) struct CanonicalCaptureHandle {
    id: u64,
    shared: Arc<CaptureShared>,
    status: Arc<CaptureStatus>,
}

pub(super) struct PreparedNativeCapture {
    handle: CanonicalCaptureHandle,
    event: CapturedNativeEvent,
    reservation: CaptureReservation,
}

enum CaptureJob {
    Preview {
        id: u64,
        next: bytes::Bytes,
        reply: tokio::sync::oneshot::Sender<Option<PreparedCanonicalOutput>>,
    },
    Begin {
        id: u64,
        request: RequestObservation,
        profile: Arc<CandidateProtocolProfile>,
        tool_id_projection: crate::server::core_runtime::adapters::ToolIdProjection,
        chat_tool_projection: Option<crate::server::core_runtime::adapters::ChatToolProjection>,
        function_encoding_projection:
            crate::server::core_runtime::adapters::FunctionEncodingProjection,
        streaming: bool,
        alias: String,
        status: Arc<CaptureStatus>,
        reservation: CaptureReservation,
        failure_context: Box<hiroute_diagnostics::event::ResponseFailure>,
    },
    Native {
        id: u64,
        event: CapturedNativeEvent,
        reservation: CaptureReservation,
    },
    Accepted {
        id: u64,
        request: RequestObservation,
        attempt: Arc<AttemptObservation>,
        frame_id: String,
        bytes: Vec<u8>,
        end_stream: bool,
        reservation: CaptureReservation,
    },
    Wake,
}

pub(crate) struct PreparedCanonicalOutput {
    pub(crate) events: Vec<crate::server::core_runtime::model_ir::ModelStreamEventV1>,
    _reservation: CaptureReservation,
}

impl PreparedCanonicalOutput {
    pub(crate) fn into_parts(
        self,
    ) -> (
        Vec<crate::server::core_runtime::model_ir::ModelStreamEventV1>,
        CaptureReservation,
    ) {
        (self.events, self._reservation)
    }
}

enum CapturedNativeEvent {
    Head(u16),
    Body(Vec<u8>),
    EndStream,
}

struct CaptureWorkerState {
    request: RequestObservation,
    tracker: CanonicalResponseTracker,
    status: Arc<CaptureStatus>,
    _reservation: CaptureReservation,
    accepted_started: bool,
}

impl Drop for CaptureWorkerState {
    fn drop(&mut self) {
        self.status.finish();
    }
}

impl CaptureStatus {
    fn finish(&self) {
        self.finished.store(true, Ordering::Release);
        self.completion.notify_one();
    }
}

impl CanonicalCaptureProducer {
    pub(in crate::server::core_runtime::observation) fn is_idle(&self) -> bool {
        self.shared
            .get()
            .and_then(Option::as_ref)
            .is_none_or(|shared| {
                shared
                    .budget
                    .snapshot()
                    .is_ok_and(|snapshot| snapshot.live == 0)
            })
    }

    pub(in crate::server::core_runtime::observation) fn new(
        enabled: bool,
        capacity_bytes: usize,
    ) -> Self {
        if !enabled || capacity_bytes == 0 {
            return Self::default();
        }
        Self {
            shared: Arc::new(OnceLock::new()),
            capacity_bytes,
        }
    }

    fn start_worker(&self) -> Option<Arc<CaptureShared>> {
        let capacity_bytes = self.capacity_bytes;
        if capacity_bytes == 0 {
            return None;
        }
        let slots = (capacity_bytes / CAPTURE_METADATA_BYTES).max(1) + 1;
        let (sender, receiver) = sync_channel(slots);
        let budget = BudgetTree::new(capacity_bytes, capacity_bytes)
            .ok()?
            .stream(capacity_bytes)
            .ok()?;
        let worker_budget = budget.clone();
        let wake_queued = Arc::new(AtomicBool::new(false));
        let worker_wake = Arc::clone(&wake_queued);
        let shared = Arc::new(CaptureShared {
            sender,
            wake_queued,
            budget,
            next_id: AtomicU64::new(1),
        });
        if thread::Builder::new()
            .name("hiroute-canonical-capture".into())
            .spawn(move || capture_worker(receiver, worker_budget, worker_wake))
            .is_err()
        {
            return None;
        }
        Some(shared)
    }

    pub(super) fn begin(
        &self,
        request: RequestObservation,
        profile: Arc<CandidateProtocolProfile>,
        tool_id_projection: crate::server::core_runtime::adapters::ToolIdProjection,
        chat_tool_projection: Option<&crate::server::core_runtime::adapters::ChatToolProjection>,
        function_encoding_projection: crate::server::core_runtime::adapters::FunctionEncodingProjection,
        streaming: bool,
    ) -> Option<CanonicalCaptureHandle> {
        let shared = Arc::clone(self.shared.get_or_init(|| self.start_worker()).as_ref()?);
        let projection_bytes = match chat_tool_projection {
            Some(projection) => projection.retained_bytes()?,
            None => 0,
        };
        let begin_bytes = CAPTURE_BEGIN_BYTES.checked_add(projection_bytes)?;
        let reservation = reserve(&shared.budget, begin_bytes)?;
        let chat_tool_projection = chat_tool_projection.cloned();
        let handle = CanonicalCaptureHandle {
            id: shared.next_id.fetch_add(1, Ordering::Relaxed),
            shared,
            status: Arc::new(CaptureStatus {
                finished: AtomicBool::new(false),
                completion: tokio::sync::Notify::new(),
                failed: AtomicBool::new(false),
                terminal_enqueued: AtomicBool::new(false),
                reason: Mutex::new(None),
                admitted: AtomicU64::new(0),
                processed: AtomicU64::new(0),
                cancel: Mutex::new(None),
            }),
        };
        let alias = request.metadata().served_model_id.clone();
        let job = CaptureJob::Begin {
            id: handle.id,
            failure_context: Box::new(request.capture_response_failure_context()),
            request,
            profile,
            tool_id_projection,
            chat_tool_projection,
            function_encoding_projection,
            streaming,
            alias,
            status: Arc::clone(&handle.status),
            reservation,
        };
        if handle.try_send(job).is_err() {
            return None;
        }
        Some(handle)
    }
}

impl CanonicalCaptureHandle {
    pub(super) fn prepare_native(&self, event: &PrecommitEvent) -> Option<PreparedNativeCapture> {
        if self.status.failed.load(Ordering::Acquire) {
            return None;
        }
        let (event, bytes) = match event {
            PrecommitEvent::ResponseHead(head) => {
                (CapturedNativeEvent::Head(head.status().as_u16()), 0)
            }
            PrecommitEvent::Body(bytes) => {
                let source = bytes.bytes();
                if source.len() > MAX_CAPTURE_FRAME_BYTES {
                    self.fail("canonical_capture_native_frame_limit");
                    return None;
                }
                let charge = capture_charge(source.len(), CAPTURE_NATIVE_EXPANSION)?;
                let reservation = reserve(&self.shared.budget, charge).or_else(|| {
                    self.fail("canonical_capture_budget_exceeded");
                    None
                })?;
                return Some(PreparedNativeCapture {
                    handle: self.clone(),
                    event: CapturedNativeEvent::Body(source.to_vec()),
                    reservation,
                });
            }
            PrecommitEvent::EndStream => (CapturedNativeEvent::EndStream, 0),
            PrecommitEvent::SseEvent { .. } => {
                self.fail("canonical_capture_raw_sse_bypass");
                return None;
            }
        };
        let reservation = reserve(
            &self.shared.budget,
            capture_charge(bytes, CAPTURE_NATIVE_EXPANSION)?,
        )
        .or_else(|| {
            self.fail("canonical_capture_budget_exceeded");
            None
        })?;
        Some(PreparedNativeCapture {
            handle: self.clone(),
            event,
            reservation,
        })
    }

    pub(in crate::server::core_runtime::observation) fn accepted_frame(
        &self,
        request: RequestObservation,
        attempt: Arc<AttemptObservation>,
        frame_id: String,
        bytes: &[u8],
        end_stream: bool,
    ) -> Result<(), &'static str> {
        if let Some(reason) = self.failure_reason() {
            return Err(reason);
        }
        if bytes.len() > MAX_CAPTURE_FRAME_BYTES {
            self.fail("canonical_capture_accepted_frame_limit");
            return Err("canonical_capture_accepted_frame_limit");
        }
        let charge = capture_charge(bytes.len(), CAPTURE_ACCEPTED_EXPANSION)
            .ok_or("canonical_capture_budget_overflow")?;
        let reservation = reserve(&self.shared.budget, charge).ok_or_else(|| {
            self.fail("canonical_capture_budget_exceeded");
            "canonical_capture_budget_exceeded"
        })?;
        let job = CaptureJob::Accepted {
            id: self.id,
            request,
            attempt,
            frame_id,
            bytes: bytes.to_vec(),
            end_stream,
            reservation,
        };
        self.try_send(job)?;
        if end_stream {
            self.status.terminal_enqueued.store(true, Ordering::Release);
        }
        Ok(())
    }

    pub(in crate::server::core_runtime::observation) fn cancel_unless_terminal(
        &self,
        reason: &'static str,
    ) {
        if !self.status.terminal_enqueued.load(Ordering::Acquire) {
            let mut cancel = self
                .status
                .cancel
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            cancel.get_or_insert((self.status.admitted.load(Ordering::Acquire), reason));
            drop(cancel);
            self.wake();
        }
    }

    pub(in crate::server::core_runtime::observation) fn failure_reason(
        &self,
    ) -> Option<&'static str> {
        if !self.status.failed.load(Ordering::Acquire) {
            return None;
        }
        *self
            .status
            .reason
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn fail(&self, reason: &'static str) {
        if !self.status.failed.swap(true, Ordering::AcqRel) {
            *self
                .status
                .reason
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(reason);
        }
        self.wake();
    }

    fn wake(&self) {
        if !self.shared.wake_queued.swap(true, Ordering::AcqRel)
            && self
                .shared
                .sender
                .try_send(Box::new(CaptureJob::Wake))
                .is_err()
        {
            self.shared.wake_queued.store(false, Ordering::Release);
        }
    }

    fn try_send(&self, job: CaptureJob) -> Result<(), &'static str> {
        self.status.admitted.fetch_add(1, Ordering::AcqRel);
        match self.shared.sender.try_send(Box::new(job)) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => {
                self.fail("canonical_capture_queue_full");
                Err("canonical_capture_queue_full")
            }
            Err(TrySendError::Disconnected(_)) => {
                self.fail("canonical_capture_worker_unavailable");
                Err("canonical_capture_worker_unavailable")
            }
        }
    }
}

impl PreparedNativeCapture {
    pub(super) fn commit(self) {
        let job = CaptureJob::Native {
            id: self.handle.id,
            event: self.event,
            reservation: self.reservation,
        };
        let _ = self.handle.try_send(job);
    }

    pub(super) fn cancel(self, reason: &'static str) {
        self.handle.fail(reason);
    }
}

fn capture_charge(bytes: usize, expansion: usize) -> Option<usize> {
    bytes
        .checked_mul(expansion)
        .and_then(|bytes| bytes.checked_add(CAPTURE_METADATA_BYTES))
}

fn reserve(budget: &StreamBudget, bytes: usize) -> Option<CaptureReservation> {
    budget.reserve(MemoryRole::OutputQueue, bytes).ok()
}

fn capture_worker(
    receiver: Receiver<Box<CaptureJob>>,
    budget: StreamBudget,
    wake_queued: Arc<AtomicBool>,
) {
    let mut states = BTreeMap::<u64, CaptureWorkerState>::new();
    loop {
        match receiver.recv_timeout(CAPTURE_POLL_INTERVAL) {
            Ok(job) => {
                let job = *job;
                if matches!(job, CaptureJob::Wake) {
                    wake_queued.store(false, Ordering::Release);
                }
                let id = job_id(&job);
                if catch_unwind(AssertUnwindSafe(|| process_job(job, &mut states, &budget)))
                    .is_err()
                    && let Some(id) = id
                    && let Some(state) = states.get(&id)
                {
                    mark_failed(&state.status, "canonical_capture_worker_panicked");
                }
                if let Some(id) = id
                    && let Some(state) = states.get(&id)
                {
                    state.status.processed.fetch_add(1, Ordering::AcqRel);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        cleanup_cancelled(&mut states);
        cleanup_failed(&mut states);
    }
}

fn job_id(job: &CaptureJob) -> Option<u64> {
    match job {
        CaptureJob::Begin { id, .. }
        | CaptureJob::Native { id, .. }
        | CaptureJob::Accepted { id, .. } => Some(*id),
        CaptureJob::Preview { .. } => None,
        CaptureJob::Wake => None,
    }
}

fn process_job(
    job: CaptureJob,
    states: &mut BTreeMap<u64, CaptureWorkerState>,
    budget: &StreamBudget,
) {
    match job {
        CaptureJob::Preview { id, next, reply } => {
            if reply.is_closed() {
                return;
            }
            let output = states
                .get(&id)
                .filter(|state| !state.status.failed.load(Ordering::Acquire))
                .and_then(|state| state.tracker.preview_output(&next));
            let _ = reply.send(output);
        }
        CaptureJob::Begin {
            id,
            request,
            profile,
            tool_id_projection,
            chat_tool_projection,
            function_encoding_projection,
            streaming,
            alias,
            status,
            reservation,
            failure_context,
        } => {
            if status.failed.load(Ordering::Acquire) {
                status.finish();
                return;
            }
            states.insert(
                id,
                CaptureWorkerState {
                    request,
                    tracker: CanonicalResponseTracker::new_with_budget(
                        profile,
                        tool_id_projection,
                        chat_tool_projection,
                        streaming,
                        alias,
                        budget.clone(),
                    )
                    .with_function_encoding(function_encoding_projection)
                    .with_failure_context(*failure_context),
                    status,
                    _reservation: reservation,
                    accepted_started: false,
                },
            );
        }
        CaptureJob::Native {
            id,
            event,
            reservation: _reservation,
        } => {
            let Some(state) = states.get_mut(&id) else {
                return;
            };
            if let Err(reason) = state.tracker.observe(event) {
                if let Some(failure) = state.tracker.take_decode_failure() {
                    state.request.capture_response_failure(failure);
                }
                mark_failed(&state.status, reason);
            }
        }
        CaptureJob::Accepted {
            id,
            request,
            attempt,
            frame_id,
            bytes,
            end_stream,
            reservation: _reservation,
        } => {
            let Some(state) = states.get_mut(&id) else {
                abort_capture(&request, &attempt, "canonical_capture_state_unavailable");
                return;
            };
            #[cfg(all(unix, debug_assertions, feature = "e2e-test-control"))]
            if end_stream
                && let Some(path) =
                    crate::server::test_control::observation_marker("response-capture.pause")
            {
                let deadline = std::time::Instant::now() + Duration::from_secs(2);
                while path.exists() && std::time::Instant::now() < deadline {
                    thread::sleep(CAPTURE_POLL_INTERVAL);
                }
            }
            state.accepted_started = true;
            state.request.begin_response_content(&attempt);
            match state.tracker.correlate_accepted_output(&bytes, end_stream) {
                Ok(delivery) => state
                    .request
                    .emit_canonical_response_delivery(&attempt, &frame_id, delivery),
                Err(reason) => {
                    mark_failed(&state.status, reason);
                    state.request.finish_response_content("abort", Some(reason));
                }
            }
            if end_stream && !state.status.failed.load(Ordering::Acquire) {
                state.request.finish_response_content("finish", None);
                states.remove(&id);
            }
        }
        CaptureJob::Wake => {}
    }
}

fn cleanup_cancelled(states: &mut BTreeMap<u64, CaptureWorkerState>) {
    let finished = states
        .iter()
        .filter_map(|(id, state)| {
            let cancel = *state
                .status
                .cancel
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            cancel
                .filter(|(fence, _)| state.status.processed.load(Ordering::Acquire) >= *fence)
                .map(|(_, reason)| (*id, reason))
        })
        .collect::<Vec<_>>();
    for (id, reason) in finished {
        if let Some(state) = states.remove(&id) {
            mark_failed(&state.status, reason);
            if state.accepted_started {
                state.request.finish_response_content("abort", Some(reason));
            }
        }
    }
}

fn cleanup_failed(states: &mut BTreeMap<u64, CaptureWorkerState>) {
    let failed = states
        .iter()
        .filter_map(|(id, state)| state.status.failed.load(Ordering::Acquire).then_some(*id))
        .collect::<Vec<_>>();
    for id in failed {
        if let Some(state) = states.remove(&id)
            && state.accepted_started
        {
            state
                .request
                .finish_response_content("abort", state_failure_reason(&state.status));
        }
    }
}

fn mark_failed(status: &CaptureStatus, reason: &'static str) {
    if !status.failed.swap(true, Ordering::AcqRel) {
        *status
            .reason
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(reason);
    }
}

fn state_failure_reason(status: &CaptureStatus) -> Option<&'static str> {
    *status
        .reason
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn abort_capture(request: &RequestObservation, attempt: &AttemptObservation, reason: &'static str) {
    request.begin_response_content(attempt);
    request.finish_response_content("abort", Some(reason));
}

impl RequestObservation {
    pub(crate) fn agent_turn_hop_unconfirmed(&self) {
        if let Some((store, ticket)) = self.inner.agent_turn_output.get() {
            store.mark_output_partial(ticket);
        }
    }
    pub(crate) async fn prepare_agent_turn_output(
        &self,
        next: bytes::Bytes,
        scope: &crate::ports::ExecutionScope,
    ) -> Option<PreparedCanonicalOutput> {
        let capture = self.response_capture()?;
        if capture.failure_reason().is_some() {
            return None;
        }
        let (reply, received) = tokio::sync::oneshot::channel();
        capture
            .shared
            .sender
            .try_send(Box::new(CaptureJob::Preview {
                id: capture.id,
                next,
                reply,
            }))
            .ok()?;
        scope.run(received).await.ok()?.ok()?
    }

    pub(in crate::server::core_runtime::observation) fn begin_response_capture(
        &self,
        stable_binding_id: &str,
        chat_tool_projection: Option<&crate::server::core_runtime::adapters::ChatToolProjection>,
        function_encoding_projection: crate::server::core_runtime::adapters::FunctionEncodingProjection,
    ) -> Option<CanonicalCaptureHandle> {
        let (profile, tool_id_projection, streaming) = {
            let state = self.lock_state();
            let candidate = state.candidates.get(stable_binding_id)?;
            (
                candidate.protocol_profile.clone()?,
                state.tool_id_projection.clone()?,
                candidate.streaming,
            )
        };
        self.inner.channels.response_capture.begin(
            self.clone(),
            profile,
            tool_id_projection,
            chat_tool_projection,
            function_encoding_projection,
            streaming,
        )
    }

    pub(in crate::server::core_runtime::observation) fn bind_response_capture(
        &self,
        capture: CanonicalCaptureHandle,
    ) {
        self.lock_state().response_capture = Some(capture);
    }

    pub(in crate::server::core_runtime::observation) fn response_capture(
        &self,
    ) -> Option<CanonicalCaptureHandle> {
        self.lock_state().response_capture.clone()
    }

    pub(in crate::server::core_runtime::observation) fn clear_response_capture(&self) {
        if self.inner.agent_turn_output.get().is_none() && self.inner.hold_response.get().is_none()
        {
            self.lock_state().response_capture = None;
        }
    }

    pub(crate) async fn finish_hold_response(
        &self,
    ) -> Option<crate::agent_turn_history::boundary::BoundaryEvidence> {
        let (proof, _) = self.inner.hold_response.get()?;
        let capture = self.lock_state().response_capture.clone()?;
        capture.cancel_unless_terminal("context_hold_response_incomplete");
        let drained = tokio::time::timeout(Duration::from_millis(250), async {
            loop {
                let notified = capture.status.completion.notified();
                if capture.status.finished.load(Ordering::Acquire) {
                    break;
                }
                notified.await;
            }
        })
        .await;
        if drained.is_err() || capture.failure_reason().is_some() {
            return None;
        }
        proof.lock().ok()?.evidence()
    }

    pub(crate) async fn finish_agent_turn_output(
        &self,
        tool_continuation: Option<&CancellationToken>,
    ) {
        let Some((store, ticket)) = self.inner.agent_turn_output.get() else {
            return;
        };
        let capture = self.lock_state().response_capture.take();
        let Some(capture) = capture else {
            if self.has_accepted_attempt() {
                store.mark_output_partial(ticket);
            }
            return;
        };
        if !self.has_accepted_attempt() {
            // Rejected upstream attempts have no delivered model output to
            // capture. Retire their decoder without inventing an output gap;
            // the failed request and unknown execution attribution remain facts.
            capture.cancel_unless_terminal("agent_turn_no_accepted_response");
            return;
        }
        capture.cancel_unless_terminal("agent_turn_response_incomplete");
        // Only drain the existing bounded worker. A stuck decoder must never hold
        // the session lease indefinitely; late events are rejected by its ticket.
        let drain = async {
            loop {
                let notified = capture.status.completion.notified();
                if capture.status.finished.load(Ordering::Acquire) {
                    break;
                }
                notified.await;
            }
        };
        let handoff = async {
            if let Some(tool_continuation) = tool_continuation {
                tool_continuation.cancelled().await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        let completed = tokio::time::timeout(Duration::from_millis(250), async {
            tokio::select! {
                biased;
                () = drain => true,
                () = handoff => false,
            }
        })
        .await;
        if matches!(completed, Ok(false)) {
            // The archive worker still owns this request's stream. Its late
            // output must not change the successor's routing history.
            store.mark_output_partial(ticket);
            return;
        }
        if completed.is_err() || capture.failure_reason().is_some() {
            store.mark_output_partial(ticket);
            capture.fail("agent_turn_capture_incomplete");
        }
    }
}
