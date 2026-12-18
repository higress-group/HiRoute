//! Local H2 write completion only. Bytes are observed after successful transport
//! writes; an END_STREAM becomes evidence only after a successful transport flush.
//! This does not prove peer receipt, application consumption, or tool execution.
use std::collections::BTreeMap;
use std::io::IoSlice;
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::oneshot;

const HEADER_LEN: usize = 9;
// Optional proof admission has a fixed metadata ceiling, never a request limit.
const MAX_WAITERS: usize = 1024;

pub(super) struct WriteWitness {
    inner: Mutex<Inner>,
    io_failure: tokio_util::sync::CancellationToken,
}

pub(super) struct CompletionWaiter {
    witness: Weak<WriteWitness>,
    stream_id: u32,
    registration: u64,
    received: oneshot::Receiver<()>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Mode {
    Unknown,
    H2,
    Disabled,
    Failed,
}

struct Registration {
    generation: u64,
    end_seen: bool,
    completed: oneshot::Sender<()>,
}

#[derive(Clone, Copy)]
struct EndStream {
    stream_id: u32,
    generation: u64,
}

struct HeaderBlock {
    stream_id: u32,
    end: Option<EndStream>,
}

struct Inner {
    mode: Mode,
    h2: bool,
    first_frame: bool,
    header: [u8; HEADER_LEN],
    header_len: usize,
    remaining: usize,
    frame_end: Option<EndStream>,
    continuation: Option<HeaderBlock>,
    next_generation: u64,
    registered: BTreeMap<u32, Registration>,
    ready: BTreeMap<u32, u64>,
}

impl WriteWitness {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            io_failure: tokio_util::sync::CancellationToken::new(),
            inner: Mutex::new(Inner {
                mode: Mode::Unknown,
                h2: false,
                first_frame: true,
                header: [0; HEADER_LEN],
                header_len: 0,
                remaining: 0,
                frame_end: None,
                continuation: None,
                next_generation: 1,
                registered: BTreeMap::new(),
                ready: BTreeMap::new(),
            }),
        })
    }

    /// Call before the first plaintext write when ALPN/preface established H2.
    /// Otherwise only an initial server SETTINGS frame enables H2 observation.
    pub(super) fn enable_h2(&self) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.mode == Mode::Unknown && inner.header_len == 0 {
            inner.mode = Mode::H2;
            inner.h2 = true;
        }
        inner.mode == Mode::H2
    }

    /// Register before queuing the response's END_STREAM. An invalid, duplicate,
    /// late, or over-budget registration returns a waiter that resolves false.
    pub(super) fn register(self: &Arc<Self>, stream_id: u32) -> CompletionWaiter {
        let (completed, received) = oneshot::channel();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let generation = inner.next_generation;
        let mut admitted = 0;
        if stream_id != 0
            && stream_id <= 0x7fff_ffff
            && matches!(inner.mode, Mode::Unknown | Mode::H2)
            && inner.registered.len() < MAX_WAITERS
            && !inner.registered.contains_key(&stream_id)
            && let Some(next) = generation.checked_add(1)
        {
            inner.next_generation = next;
            admitted = generation;
            inner.registered.insert(
                stream_id,
                Registration {
                    generation,
                    end_seen: false,
                    completed,
                },
            );
        }
        CompletionWaiter {
            witness: Arc::downgrade(self),
            stream_id,
            registration: admitted,
            received,
        }
    }

    /// Supply exactly the prefix accepted by the underlying AsyncWrite call.
    pub(super) fn observe_written(&self, bytes: &[u8]) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .observe(bytes);
    }

    /// AsyncWrite::poll_write_vectored may accept a prefix spanning several slices.
    /// Unaccepted bytes must never enter the parser.
    pub(super) fn observe_written_vectored(&self, slices: &[IoSlice<'_>], accepted: usize) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut remaining = accepted;
        for slice in slices {
            let count = remaining.min(slice.len());
            inner.observe(&slice[..count]);
            remaining -= count;
            if remaining == 0 {
                break;
            }
        }
        if remaining != 0 {
            inner.fail();
        }
    }

    /// Call only after the same underlying plaintext stream's poll_flush is Ok.
    /// This visits completed registered streams only, not unrelated requests.
    pub(super) fn flushed(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.mode != Mode::H2 {
            return;
        }
        let ready = std::mem::take(&mut inner.ready);
        for (stream_id, generation) in ready {
            if inner
                .registered
                .get(&stream_id)
                .is_some_and(|r| r.generation == generation)
                && let Some(registration) = inner.registered.remove(&stream_id)
            {
                let _ = registration.completed.send(());
            }
        }
    }

    /// Test-only I/O cut placement; this is not a completion proof.
    #[cfg(feature = "e2e-test-control")]
    pub(super) fn pending_terminal_payload(&self, stream_id: u32) -> Option<usize> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        (inner.mode == Mode::H2
            && inner.remaining > 0
            && inner
                .frame_end
                .is_some_and(|end| end.stream_id == stream_id))
        .then_some(inner.remaining)
    }

    /// Test-only placement immediately before a terminal frame's actual flush.
    #[cfg(feature = "e2e-test-control")]
    pub(super) fn has_unflushed_terminal(&self, stream_id: u32) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.mode == Mode::H2 && inner.ready.contains_key(&stream_id)
    }

    /// A write/flush error, cancellation of the connection owner, or wrapper Drop
    /// fails pending proofs. Already flushed proofs remain immutable local facts.
    pub(super) fn failed(&self) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).fail();
    }

    /// A writer/flush error makes the connection unusable, independently of
    /// whether the protocol driver notices it while accepting another stream.
    pub(super) fn io_failed(&self) {
        let h2 = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.fail();
            inner.h2
        };
        // H1 owns its request inline: preserve the existing error cleanup before
        // closing it. H2's request tasks are independent of its connection owner.
        if h2 {
            self.io_failure.cancel();
        }
    }

    pub(super) async fn wait_for_io_failure(&self) {
        self.io_failure.cancelled().await;
    }
}

impl CompletionWaiter {
    pub(super) async fn wait(mut self) -> bool {
        (&mut self.received).await.is_ok()
    }
}

impl Drop for CompletionWaiter {
    fn drop(&mut self) {
        if let Some(witness) = self.witness.upgrade() {
            let mut inner = witness.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner
                .registered
                .get(&self.stream_id)
                .is_some_and(|r| r.generation == self.registration)
            {
                inner.registered.remove(&self.stream_id);
                inner.ready.remove(&self.stream_id);
            }
        }
    }
}

impl Inner {
    fn fail(&mut self) {
        self.mode = Mode::Failed;
        self.registered.clear();
        self.ready.clear();
        self.continuation = None;
        self.frame_end = None;
    }

    fn reject_stream(&mut self, stream_id: u32) {
        self.registered.remove(&stream_id);
        self.ready.remove(&stream_id);
    }

    fn end_for(&self, stream_id: u32) -> Option<EndStream> {
        self.registered.get(&stream_id).map(|r| EndStream {
            stream_id,
            generation: r.generation,
        })
    }

    fn observe(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() && matches!(self.mode, Mode::Unknown | Mode::H2) {
            if self.remaining != 0 {
                let count = self.remaining.min(bytes.len());
                self.remaining -= count;
                bytes = &bytes[count..];
                if self.remaining == 0 {
                    self.finish_frame();
                }
                continue;
            }
            let count = (HEADER_LEN - self.header_len).min(bytes.len());
            self.header[self.header_len..self.header_len + count].copy_from_slice(&bytes[..count]);
            self.header_len += count;
            bytes = &bytes[count..];
            if self.header_len == HEADER_LEN {
                self.header_len = 0;
                self.begin_frame();
                if self.remaining == 0 {
                    self.finish_frame();
                }
            }
        }
    }

    fn begin_frame(&mut self) {
        let h = self.header;
        let length = (usize::from(h[0]) << 16) | (usize::from(h[1]) << 8) | usize::from(h[2]);
        let kind = h[3];
        let flags = h[4];
        let stream_id = u32::from_be_bytes([h[5], h[6], h[7], h[8]]) & 0x7fff_ffff;
        if self.first_frame {
            // An H1 status line can never opt this parser into H2 mode.
            if kind != 4 || flags != 0 || stream_id != 0 || length % 6 != 0 {
                if self.mode == Mode::Unknown {
                    self.mode = Mode::Disabled;
                    self.registered.clear();
                    self.ready.clear();
                } else {
                    self.fail();
                }
                return;
            }
            self.mode = Mode::H2;
            self.h2 = true;
            self.first_frame = false;
        }
        self.remaining = length;
        self.frame_end = None;
        if let Some(block) = self.continuation.as_ref()
            && (kind != 9 || stream_id != block.stream_id)
        {
            self.fail();
            return;
        }
        match kind {
            0 if stream_id != 0 && flags & !1 == 0 => {
                // Pingora's h2 encoder emits unpadded DATA. Unsupported padding
                // disables optional proof rather than guessing about frame payloads.
                if self.registered.get(&stream_id).is_some_and(|r| r.end_seen) {
                    self.reject_stream(stream_id);
                } else if flags & 1 != 0 {
                    self.frame_end = self.end_for(stream_id);
                }
            }
            1 if stream_id != 0 && flags & !(1 | 4) == 0 => {
                if self.registered.get(&stream_id).is_some_and(|r| r.end_seen) {
                    self.reject_stream(stream_id);
                }
                let end = (flags & 1 != 0).then(|| self.end_for(stream_id)).flatten();
                if flags & 4 != 0 {
                    self.frame_end = end;
                } else {
                    self.continuation = Some(HeaderBlock { stream_id, end });
                }
            }
            9 if stream_id != 0 && flags & !4 == 0 && self.continuation.is_some() => {
                if flags & 4 != 0 {
                    self.frame_end = self.continuation.take().and_then(|block| block.end);
                }
            }
            3 if stream_id != 0 && flags == 0 && length == 4 => self.reject_stream(stream_id),
            4 if stream_id == 0 && (flags == 0 && length % 6 == 0 || flags == 1 && length == 0) => {
            }
            6 if stream_id == 0 && flags & !1 == 0 && length == 8 => {}
            8 if flags == 0 && length == 4 => {}
            2 if stream_id != 0 && flags == 0 && length == 5 => {}
            7 if stream_id == 0 && flags == 0 && length >= 8 => {}
            _ => self.fail(),
        }
    }

    fn finish_frame(&mut self) {
        if self.mode != Mode::H2 {
            return;
        }
        if let Some(end) = self.frame_end.take()
            && let Some(registration) = self.registered.get_mut(&end.stream_id)
            && registration.generation == end.generation
        {
            if registration.end_seen {
                self.reject_stream(end.stream_id);
            } else {
                registration.end_seen = true;
                self.ready.insert(end.stream_id, end.generation);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(kind: u8, flags: u8, stream: u32, payload: &[u8]) -> Vec<u8> {
        let n = payload.len();
        let mut wire = vec![(n >> 16) as u8, (n >> 8) as u8, n as u8, kind, flags];
        wire.extend_from_slice(&stream.to_be_bytes());
        wire.extend_from_slice(payload);
        wire
    }
    fn h2() -> Arc<WriteWitness> {
        let witness = WriteWitness::new();
        assert!(witness.enable_h2());
        witness.observe_written(&frame(4, 0, 0, &[]));
        witness
    }
    fn pending(waiter: &mut CompletionWaiter) {
        assert!(matches!(
            waiter.received.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn split_header_and_payload_need_the_final_byte_and_flush() {
        let witness = h2();
        let mut waiter = witness.register(1);
        let wire = frame(0, 1, 1, b"terminal");
        for byte in &wire[..wire.len() - 1] {
            witness.observe_written(&[*byte]);
            witness.flushed();
            pending(&mut waiter);
        }
        witness.observe_written(&wire[wire.len() - 1..]);
        pending(&mut waiter);
        witness.flushed();
        assert!(waiter.wait().await);
    }

    #[tokio::test]
    async fn vectored_observation_uses_only_the_accepted_prefix() {
        let witness = h2();
        let mut waiter = witness.register(1);
        let wire = frame(0, 1, 1, b"tail");
        let slices = [IoSlice::new(&wire[..5]), IoSlice::new(&wire[5..])];
        witness.observe_written_vectored(&slices, wire.len() - 1);
        witness.flushed();
        pending(&mut waiter);
        witness.observe_written(&wire[wire.len() - 1..]);
        witness.flushed();
        assert!(waiter.wait().await);
    }

    #[tokio::test]
    async fn multiplexed_streams_and_failed_flush_do_not_cross_confirm() {
        let witness = h2();
        let mut first = witness.register(1);
        let second = witness.register(3);
        witness.observe_written(&frame(0, 1, 3, b"second"));
        witness.flushed();
        assert!(second.wait().await);
        pending(&mut first);
        witness.observe_written(&frame(0, 1, 1, b"first"));
        witness.failed();
        assert!(!first.wait().await);
    }

    #[tokio::test]
    async fn only_io_failure_signals_connection_retirement_and_keeps_completed_receipts() {
        let witness = h2();
        let complete = witness.register(1);
        witness.observe_written(&frame(0, 1, 1, b"complete"));
        witness.flushed();
        let pending = witness.register(3);
        witness.observe_written(&frame(3, 0, 3, &[0, 0, 0, 8]));
        assert!(!pending.wait().await);
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(10),
                witness.wait_for_io_failure()
            )
            .await
            .is_err(),
            "a stream reset cannot retire a multiplexed connection"
        );
        witness.failed();
        assert!(!witness.io_failure.is_cancelled());
        witness.io_failed();
        witness.wait_for_io_failure().await;
        assert!(complete.wait().await, "flushed receipts remain immutable");
        let h1 = WriteWitness::new();
        h1.io_failed();
        assert!(
            !h1.io_failure.is_cancelled(),
            "H1 keeps its inline request error cleanup"
        );
    }

    #[tokio::test]
    async fn reset_before_flush_and_connection_drop_fail_pending_only() {
        let witness = h2();
        let mut complete = witness.register(1);
        let reset = witness.register(3);
        witness.observe_written(&frame(0, 1, 1, b"one"));
        witness.flushed();
        witness.observe_written(&frame(0, 1, 3, b"three"));
        witness.observe_written(&frame(3, 0, 3, &[0, 0, 0, 8]));
        witness.flushed();
        assert!(!reset.wait().await);
        assert_eq!(complete.received.try_recv(), Ok(()));
        let pending = witness.register(5);
        drop(witness);
        assert!(!pending.wait().await);
    }

    #[tokio::test]
    async fn end_stream_headers_wait_for_end_headers_continuation() {
        let witness = h2();
        let mut waiter = witness.register(1);
        witness.observe_written(&frame(1, 1, 1, b"header fragment"));
        witness.flushed();
        pending(&mut waiter);
        witness.observe_written(&frame(9, 0, 1, b"middle"));
        witness.flushed();
        pending(&mut waiter);
        let last = frame(9, 4, 1, b"last");
        witness.observe_written(&last[..last.len() - 1]);
        witness.flushed();
        pending(&mut waiter);
        witness.observe_written(&last[last.len() - 1..]);
        witness.flushed();
        assert!(waiter.wait().await);
    }

    #[tokio::test]
    async fn interleaved_or_wrong_stream_continuation_cannot_prove_completion() {
        for (kind, stream) in [(0, 1), (9, 3)] {
            let witness = h2();
            let waiter = witness.register(1);
            witness.observe_written(&frame(1, 1, 1, b"header fragment"));
            witness.observe_written(&frame(kind, 4, stream, b"wrong"));
            witness.flushed();
            assert!(!waiter.wait().await);
        }
    }

    #[tokio::test]
    async fn h1_plaintext_cannot_create_h2_proof_and_late_registration_does_not_replay() {
        let witness = WriteWitness::new();
        let waiter = witness.register(1);
        witness.observe_written(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        witness.observe_written(&frame(0, 1, 1, b"fake"));
        witness.flushed();
        assert!(!waiter.wait().await);
        let witness = h2();
        witness.observe_written(&frame(0, 1, 3, b"unregistered"));
        let mut late = witness.register(3);
        witness.flushed();
        pending(&mut late);
        witness.failed();
        assert!(!late.wait().await);
    }

    #[tokio::test]
    async fn waiter_drop_releases_metadata_and_duplicate_admission_preserves_owner() {
        let witness = h2();
        let first = witness.register(1);
        let rejected_duplicate = witness.register(1);
        assert!(!witness.register(1).wait().await);
        assert_eq!(witness.inner.lock().unwrap().registered.len(), 1);
        drop(first);
        assert!(witness.inner.lock().unwrap().registered.is_empty());
        let failed = witness.register(0);
        let replacement = witness.register(1);
        drop(failed);
        drop(rejected_duplicate);
        witness.observe_written(&frame(0, 1, 1, b"replacement"));
        witness.flushed();
        assert!(replacement.wait().await);
    }

    #[tokio::test]
    async fn optional_capacity_and_malformed_frames_fail_closed() {
        let witness = h2();
        let mut waiters = (1..=MAX_WAITERS as u32)
            .map(|id| witness.register(id))
            .collect::<Vec<_>>();
        assert!(!witness.register(MAX_WAITERS as u32 + 1).wait().await);
        assert_eq!(witness.inner.lock().unwrap().registered.len(), MAX_WAITERS);
        witness.observe_written(&frame(3, 0, 1, b"bad length"));
        witness.flushed();
        assert!(!waiters.pop().unwrap().wait().await);
        assert!(witness.inner.lock().unwrap().registered.is_empty());
    }
}
