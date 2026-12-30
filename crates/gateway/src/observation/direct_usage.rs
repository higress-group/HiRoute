//! Bounded, volatile Tier 1 delivery with immutable retry batches.
#[path = "direct_usage/metrics.rs"]
mod metrics;
#[path = "direct_usage/record.rs"]
mod record;
#[path = "direct_usage/reporter.rs"]
mod reporter;
pub use metrics::DirectUsageMetrics;
pub(crate) use reporter::ReporterDrain;
pub(crate) use reporter::run_direct_reporter_with_drain;
pub use reporter::{DirectUsageReportPort, ReportErrorKind, ReportGeneration, ReportUnavailable};

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, TryLockError};
use std::time::Instant;

use hiroute_control_protocol::v1::{InstanceIdentity, ReportUsageBatchRequest, UsageRecord};
use tokio::sync::{Notify, mpsc};

use super::{
    GatewayObservationSinks, ObservationAck, ObservationNack, ObservationRecord,
    ObservationRecordSink, accounted_acknowledgement,
};

pub const DEFAULT_MAX_BYTES: usize = 33_554_432;
pub const DEFAULT_MAX_BATCHES: usize = 4096;
const BATCH_RECORD_LIMIT: usize = 32;
const BATCH_BYTES_LIMIT: usize = 256 * 1024;

struct DirectBatch {
    id: u64,
    workspace: String,
    control_epoch: String,
    records: Vec<UsageRecord>,
    wire_bytes: usize,
    memory_bytes: usize,
    batch_id: OnceLock<String>,
    created_at: Instant,
}

impl DirectBatch {
    fn batch_id(&self) -> &str {
        self.batch_id
            .get_or_init(|| record::batch_id(&self.workspace, &self.control_epoch, &self.records))
    }

    fn request(&self, instance: &InstanceIdentity) -> ReportUsageBatchRequest {
        ReportUsageBatchRequest {
            instance: Some(instance.clone()),
            control_epoch: self.control_epoch.clone(),
            batch_id: self.batch_id().to_owned(),
            records: self.records.clone(),
        }
    }
}

struct QueuedBatch {
    batch: Arc<DirectBatch>,
    sealed: bool,
    in_flight: bool,
}

struct PendingUsage {
    usage: UsageRecord,
    wire_bytes: usize,
    memory_bytes: usize,
    created_at: Instant,
}

struct QueueState {
    incoming: mpsc::Receiver<PendingUsage>,
    batches: VecDeque<QueuedBatch>,
    bytes: usize,
    next_id: u64,
    closed: bool,
}

/// Foreground producers enqueue through a bounded channel without taking the
/// reporter's queue lock. Opportunistic batching keeps the uncontended path cheap.
/// An admitted batch remains immutable after its first reporting attempt.
pub struct DirectUsageBuffer {
    state: Mutex<QueueState>,
    incoming: mpsc::Sender<PendingUsage>,
    admission: RwLock<bool>,
    retained_bytes: Arc<AtomicUsize>,
    retained_records: AtomicUsize,
    metrics: Arc<DirectUsageMetrics>,
    wake: Notify,
    reporter_running: AtomicBool,
    max_bytes: usize,
    max_batches: usize,
}

impl Default for DirectUsageBuffer {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_BYTES, DEFAULT_MAX_BATCHES)
    }
}

impl DirectUsageBuffer {
    pub fn new(max_bytes: usize, max_batches: usize) -> Self {
        let slots = max_batches
            .saturating_mul(BATCH_RECORD_LIMIT)
            .min(max_bytes / std::mem::size_of::<PendingUsage>())
            .max(1);
        let (incoming, receiver) = mpsc::channel(slots);
        let metrics = Arc::new(DirectUsageMetrics::default());
        Self {
            state: Mutex::new(QueueState {
                incoming: receiver,
                batches: VecDeque::new(),
                bytes: 0,
                next_id: 0,
                closed: false,
            }),
            incoming,
            admission: RwLock::new(true),
            retained_bytes: metrics.bytes.clone(),
            retained_records: AtomicUsize::new(0),
            metrics,
            wake: Notify::new(),
            reporter_running: AtomicBool::new(false),
            max_bytes,
            max_batches,
        }
    }

    pub fn metrics(&self) -> Arc<DirectUsageMetrics> {
        self.metrics.clone()
    }

    pub(super) fn sinks(self: &Arc<Self>) -> GatewayObservationSinks {
        let mut sinks = GatewayObservationSinks::discard();
        sinks.execution_fact = self.clone();
        sinks.run_relation = self.clone();
        sinks.native_continuation = self.clone();
        sinks
    }

    /// Number of retained records, including an outstanding report.
    #[cfg(test)]
    fn pending_records(&self) -> usize {
        self.retained_records.load(Ordering::Acquire)
    }

    /// Atomically closes admission and accounts every remaining record after
    /// the shutdown delivery deadline. Late producer deliveries remain closed.
    pub(crate) fn discard_pending(&self) -> usize {
        // Only shutdown takes this write guard. It joins any producer that
        // acquired channel capacity but has not yet published its record.
        let mut admission = self
            .admission
            .write()
            .unwrap_or_else(|error| error.into_inner());
        *admission = false;
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.closed = true;
        // Closing the receiver rejects producers that raced the shutdown fence.
        // Every successfully accepted record is then either queued or drained here.
        state.incoming.close();
        let mut incoming_records = 0;
        while let Ok(pending) = state.incoming.try_recv() {
            self.release(pending.memory_bytes, 1);
            self.metrics.unstage();
            incoming_records += 1;
        }
        let records = state
            .batches
            .iter()
            .map(|queued| queued.batch.records.len())
            .sum();
        self.metrics.dropped(
            records + incoming_records,
            state.batches.len() + usize::from(incoming_records > 0),
        );
        self.release(state.bytes, records);
        state.batches.clear();
        state.bytes = 0;
        self.sync_metrics(&state);
        records + incoming_records
    }

    fn enqueue(&self, observation: &ObservationRecord) {
        if observation.is_gap_heartbeat() {
            // The producer counted the data loss before reporting this gap.
            // Its local ACK only settles the gap, without staging a usage record.
            return;
        }
        let Some(usage) = record::capture(observation) else {
            self.metrics.rejected();
            return;
        };
        self.enqueue_usage(usage);
    }

    fn enqueue_usage(&self, usage: UsageRecord) {
        if self.stage_usage(usage) {
            self.flush_staged();
        }
    }

    fn stage_usage(&self, usage: UsageRecord) -> bool {
        let Some(version) = usage.bundle_version.as_ref() else {
            return false;
        };
        let wire_bytes = record::wire_len(&usage);
        let heap_bytes = record::heap_bytes(&usage);
        let batch_memory = batch_header_bytes(&version.workspace_id, &version.control_epoch)
            .saturating_add(std::mem::size_of::<UsageRecord>())
            .saturating_add(heap_bytes);
        // An individually oversized record cannot displace the healthy backlog.
        if batch_memory > self.max_bytes || self.max_batches == 0 {
            self.metrics.dropped(1, 1);
            self.wake.notify_one();
            return false;
        }
        // Read guards coexist during normal admission. A writer exists only
        // at shutdown, when refusing a late record is intentional.
        let admission = match self.admission.try_read() {
            Ok(admission) => admission,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => {
                self.metrics.dropped(1, 1);
                return false;
            }
        };
        if !*admission {
            self.metrics.dropped(1, 1);
            return false;
        }
        let pending = PendingUsage {
            usage,
            wire_bytes,
            memory_bytes: batch_memory,
            created_at: Instant::now(),
        };
        if !self.reserve(batch_memory) {
            // Capacity, rather than a lock collision, can reject a record. Reclaim
            // the oldest available batches first when the queue is accessible.
            if let Ok(mut state) = self.state.try_lock() {
                self.drain_incoming(&mut state);
                while self
                    .retained_bytes
                    .load(Ordering::Acquire)
                    .saturating_add(batch_memory)
                    > self.max_bytes
                {
                    if !self.evict_oldest(&mut state) {
                        break;
                    }
                }
                self.sync_metrics(&state);
            }
            if !self.reserve(batch_memory) {
                self.metrics.dropped(1, 1);
                self.wake.notify_one();
                return false;
            }
        }
        self.retained_records.fetch_add(1, Ordering::AcqRel);
        self.metrics.stage(pending.created_at);
        if self.incoming.try_send(pending).is_err() {
            self.release(batch_memory, 1);
            self.metrics.unstage();
            self.metrics.dropped(1, 1);
            return false;
        }
        true
    }

    fn flush_staged(&self) {
        // Always use the channel's FIFO, including on the uncontended path.
        // A producer cannot overtake records staged while the reporter held its lock.
        if let Ok(mut state) = self.state.try_lock() {
            self.drain_incoming(&mut state);
            self.sync_metrics(&state);
        }
        self.wake.notify_one();
    }

    fn reserve(&self, bytes: usize) -> bool {
        self.retained_bytes
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                current
                    .checked_add(bytes)
                    .filter(|next| *next <= self.max_bytes)
            })
            .is_ok()
    }

    fn release(&self, bytes: usize, records: usize) {
        self.retained_bytes.fetch_sub(bytes, Ordering::AcqRel);
        self.retained_records.fetch_sub(records, Ordering::AcqRel);
    }

    fn evict_oldest(&self, state: &mut QueueState) -> bool {
        let Some(index) = state.batches.iter().position(|queued| !queued.in_flight) else {
            return false;
        };
        let evicted = state.batches.remove(index).expect("located queued batch");
        state.bytes -= evicted.batch.memory_bytes;
        self.release(evicted.batch.memory_bytes, evicted.batch.records.len());
        self.metrics.dropped(evicted.batch.records.len(), 1);
        true
    }

    fn drain_incoming(&self, state: &mut QueueState) {
        // Bound opportunistic foreground work independently of backlog size.
        for index in 0..BATCH_RECORD_LIMIT {
            let Ok(pending) = state.incoming.try_recv() else {
                break;
            };
            self.metrics.unstage();
            let PendingUsage {
                usage,
                wire_bytes,
                memory_bytes,
                created_at,
            } = pending;
            if state.closed {
                self.release(memory_bytes, 1);
                self.metrics.dropped(1, 1);
                continue;
            }
            let version = usage
                .bundle_version
                .as_ref()
                .expect("admitted scoped record");
            let append = state.batches.back().is_some_and(|queued| {
                !queued.sealed
                    && queued.batch.workspace == version.workspace_id
                    && queued.batch.control_epoch == version.control_epoch
                    && queued.batch.records.len() < BATCH_RECORD_LIMIT
                    && queued.batch.wire_bytes.saturating_add(wire_bytes) <= BATCH_BYTES_LIMIT
            });
            if append {
                let queued = state.batches.back_mut().expect("checked tail");
                let batch = Arc::get_mut(&mut queued.batch).expect("unsealed batch has one owner");
                batch.records.push(usage);
                batch.wire_bytes += wire_bytes;
                batch.memory_bytes += memory_bytes;
            } else {
                let id = state.next_id;
                state.next_id = state.next_id.wrapping_add(1);
                state.batches.push_back(QueuedBatch {
                    batch: Arc::new(DirectBatch {
                        id,
                        workspace: version.workspace_id.clone(),
                        control_epoch: version.control_epoch.clone(),
                        records: vec![usage],
                        wire_bytes,
                        memory_bytes,
                        batch_id: OnceLock::new(),
                        created_at,
                    }),
                    sealed: false,
                    in_flight: false,
                });
            }
            state.bytes += memory_bytes;
            while state.batches.len() > self.max_batches {
                if !self.evict_oldest(state) {
                    break;
                }
            }
            if index + 1 == BATCH_RECORD_LIMIT {
                // Notify coalesces producer signals. A bounded drain that only
                // saw an older epoch must schedule the remaining ingress too.
                self.wake.notify_one();
            }
        }
    }

    fn sync_metrics(&self, state: &QueueState) {
        self.metrics.queue(
            state.batches.len(),
            state.batches.front().map(|queued| queued.batch.created_at),
        );
    }

    fn next_batch(&self, workspace: &str, epoch: &str) -> Option<Arc<DirectBatch>> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        self.drain_incoming(&mut state);
        self.sync_metrics(&state);
        let queued = state.batches.iter_mut().find(|queued| {
            queued.batch.workspace == workspace && queued.batch.control_epoch == epoch
        })?;
        queued.sealed = true;
        queued.in_flight = true;
        // The payload copy and content hash happen after releasing this lock.
        Some(queued.batch.clone())
    }

    fn settle(&self, id: u64, remove: bool) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let Some(index) = state
            .batches
            .iter()
            .position(|queued| queued.batch.id == id)
        else {
            return;
        };
        if remove {
            let queued = state.batches.remove(index).expect("located batch");
            state.bytes = state.bytes.saturating_sub(queued.batch.memory_bytes);
            self.release(queued.batch.memory_bytes, queued.batch.records.len());
        } else {
            state.batches[index].in_flight = false;
        }
        self.sync_metrics(&state);
    }

    fn is_empty(&self) -> bool {
        self.retained_records.load(Ordering::Acquire) == 0
    }
}

fn batch_header_bytes(workspace: &String, epoch: &String) -> usize {
    std::mem::size_of::<DirectBatch>()
        + std::mem::size_of::<QueuedBatch>()
        + 2 * std::mem::size_of::<usize>()
        + workspace.capacity()
        + epoch.capacity()
        + 64
}

impl ObservationRecordSink for DirectUsageBuffer {
    fn deliver(&self, record: &ObservationRecord) -> Result<ObservationAck, ObservationNack> {
        self.enqueue(record);
        Ok(accounted_acknowledgement(record))
    }

    fn deliver_batch(
        &self,
        records: &[ObservationRecord],
    ) -> Vec<Result<ObservationAck, ObservationNack>> {
        let mut staged_any = false;
        let mut outcomes = Vec::with_capacity(records.len());
        for record in records {
            if let Some(usage) = record::capture(record) {
                staged_any |= self.stage_usage(usage);
            } else {
                self.metrics.rejected();
            }
            outcomes.push(Ok(accounted_acknowledgement(record)));
        }
        if staged_any {
            self.flush_staged();
        }
        outcomes
    }
}

#[cfg(test)]
#[path = "direct_usage/tests.rs"]
mod tests;
