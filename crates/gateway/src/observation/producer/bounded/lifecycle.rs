//! Admission and exact losses for the enterprise lifecycle stream.
use super::super::super::{RequestBundleVersion, latency::RequestLatency};
use super::*;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LifecycleQueueSnapshot {
    pub queued_bytes: usize,
    pub high_water_bytes: usize,
    pub capacity_bytes: usize,
    pub enqueued: usize,
    /// Actual dropped data records across local admission and sink failures.
    pub data_dropped: usize,
    /// Actual data records refused by the publisher, before delivery.
    pub publish_dropped: usize,
    /// Subset of publish_dropped refused at the bulk frame byte ceiling.
    pub frame_pressure_dropped: usize,
    pub sink_nacks: usize,
    /// Gap ranges settled by the local worker (including fenced retirement).
    pub settled_gap_ranges: usize,
    pub settled_gap_sequences: u64,
    pub peak_pending_gap_ranges: usize,
}

#[derive(Default)]
pub(super) struct LifecycleQueue {
    pub(super) losses: Mutex<BTreeMap<u64, PendingLoss>>,
    pub(super) publish_dropped: AtomicUsize,
    frame_pressure_dropped: AtomicUsize,
    settled_gap_sequences: AtomicU64,
    peak_pending_gap_ranges: AtomicUsize,
}

impl ProducerShared {
    pub(super) fn bound_lifecycle(&self) -> Option<&LifecycleQueue> {
        self.lifecycle
            .as_ref()
            .filter(|_| self.loss_scope.accounting.get().is_some())
    }
}

impl LifecycleQueue {
    pub(super) fn record_loss(
        &self,
        pending: &mut BTreeMap<u64, PendingLoss>,
        mut loss: PendingLoss,
        scope: &(String, String),
    ) {
        let first = loss.watermark.first_sequence;
        let next = loss.watermark.last_sequence.saturating_add(1);
        if let Some(right) = pending.remove(&next) {
            merge(&mut loss, right, scope);
        }
        let preceding = pending.range_mut(..first).next_back();
        if let Some((_, left)) = preceding
            && left.watermark.last_sequence.saturating_add(1) == first
        {
            merge(left, loss, scope);
        } else {
            pending.insert(first, loss);
        }
        self.peak_pending_gap_ranges
            .fetch_max(pending.len(), Ordering::Relaxed);
    }

    pub(super) fn gap_settled(&self, loss: ObservationLossWatermark) {
        self.settled_gap_sequences.fetch_add(
            loss.last_sequence - loss.first_sequence + 1,
            Ordering::Relaxed,
        );
    }
}

fn merge(left: &mut PendingLoss, right: PendingLoss, scope: &(String, String)) {
    left.watermark.last_sequence = right.watermark.last_sequence;
    if left.watermark.reason != right.watermark.reason {
        left.watermark.reason = ObservationLossReason::Compacted;
    }
    if left.bundle_version != right.bundle_version {
        // Every covered position is a known loss. The installed scope proves
        // authority across request revisions, using the right endpoint's source.
        left.bundle_version = match (left.bundle_version.as_deref(), right.bundle_version) {
            (Some(left), Some(right)) if same_scope(left, scope) && same_scope(&right, scope) => {
                Some(right)
            }
            _ => None,
        };
    }
}

impl ByteBoundedObservationProducer {
    pub(in super::super) fn lifecycle_queue_snapshot(&self) -> Option<LifecycleQueueSnapshot> {
        let lifecycle = self.shared.bound_lifecycle()?;
        let stats = self.stats();
        Some(LifecycleQueueSnapshot {
            queued_bytes: stats.queued_bytes,
            high_water_bytes: stats.queue_high_water_bytes,
            capacity_bytes: self.shared.capacity_bytes,
            enqueued: stats.enqueued,
            data_dropped: stats.dropped,
            publish_dropped: lifecycle.publish_dropped.load(Ordering::Relaxed),
            frame_pressure_dropped: lifecycle.frame_pressure_dropped.load(Ordering::Relaxed),
            sink_nacks: stats.sink_nacks,
            settled_gap_ranges: stats.gap_heartbeats_delivered,
            settled_gap_sequences: lifecycle.settled_gap_sequences.load(Ordering::Relaxed),
            peak_pending_gap_ranges: lifecycle.peak_pending_gap_ranges.load(Ordering::Relaxed),
        })
    }

    pub(in super::super) fn publish_bulk_frame<F>(
        &self,
        timing: Option<RequestLatency>,
        source: Option<Arc<RequestBundleVersion>>,
        build: F,
    ) where
        F: FnOnce(ObservationSequenceStamp) -> Vec<u8>,
    {
        if self.shared.bound_lifecycle().is_some() {
            self.publish_lifecycle(timing, source, true, build);
        } else {
            self.publish_in_bundle(timing, None, 0, source, build);
        }
    }

    pub(super) fn publish_lifecycle<F>(
        &self,
        timing: Option<RequestLatency>,
        source: Option<Arc<RequestBundleVersion>>,
        bulk_frame: bool,
        build: F,
    ) -> ObservationPublishOutcome
    where
        F: FnOnce(ObservationSequenceStamp) -> Vec<u8>,
    {
        let lifecycle = self.shared.bound_lifecycle().expect("installed lifecycle");
        let scope = self
            .shared
            .loss_scope
            .accounting
            .get()
            .expect("installed scope");
        let capacity = self.shared.capacity_bytes;
        // Preserve one eighth of the existing budget for request/attempt
        // boundaries, the first accepted frame and zero-byte terminal frames.
        let ceiling = if bulk_frame {
            capacity - capacity / 8
        } else {
            capacity
        };
        let base = RECORD_ACCOUNTING_BYTES + usize::from(timing.is_some()) * 64;
        let base =
            base.saturating_add(source.as_ref().map_or(0, |source| source.accounted_bytes()));
        let timing = timing.map(|timing| timing.record());
        if !reserve_bytes_up_to(&self.shared, base, ceiling) {
            let reason = if base > capacity {
                ObservationLossReason::EventTooLarge
            } else {
                ObservationLossReason::QueueBytesExceeded
            };
            // Serialize uncredited sequence allocation with insertion. Between
            // any two pending ranges there is a sequence with live queue credit.
            let mut pending = lock(&lifecycle.losses);
            let sequence = self.reserve_sequence(source.as_deref());
            lifecycle.record_loss(
                &mut pending,
                PendingLoss {
                    watermark: ObservationLossWatermark {
                        first_sequence: sequence,
                        last_sequence: sequence,
                        reason,
                    },
                    bundle_version: source,
                },
                scope,
            );
            drop(pending);
            lifecycle.publish_dropped.fetch_add(1, Ordering::Relaxed);
            self.shared.dropped.fetch_add(1, Ordering::Relaxed);
            if bulk_frame && reason == ObservationLossReason::QueueBytesExceeded {
                lifecycle
                    .frame_pressure_dropped
                    .fetch_add(1, Ordering::Relaxed);
            }
            self.wake_for_loss();
            return ObservationPublishOutcome::Dropped { sequence };
        }
        let mut credit = RecordCredit {
            shared: Arc::clone(&self.shared),
            bytes: base,
            content_slot: None,
        };
        let sequence = self.reserve_sequence(source.as_deref());
        let stamp = ObservationSequenceStamp {
            identity: self.identity.clone(),
            sequence,
            bundle_version: source,
            loss_watermark: None,
        };
        let payload = build(stamp.clone());
        let accounted_bytes = base.saturating_add(payload.len());
        let refused = if accounted_bytes > capacity {
            Some(ObservationLossReason::EventTooLarge)
        } else if !reserve_bytes_up_to(&self.shared, payload.len(), ceiling) {
            if bulk_frame {
                lifecycle
                    .frame_pressure_dropped
                    .fetch_add(1, Ordering::Relaxed);
            }
            Some(ObservationLossReason::QueueBytesExceeded)
        } else {
            None
        };
        if let Some(reason) = refused {
            // Register loss before releasing the placeholder credit.
            self.restore_and_drop(sequence, reason, stamp.bundle_version);
            return ObservationPublishOutcome::Dropped { sequence };
        }
        credit.bytes = accounted_bytes;
        self.enqueue(
            ObservationRecord {
                stamp,
                payload: payload.into(),
                accounted_bytes,
                gap_heartbeat: false,
                timing,
            },
            credit,
        )
    }
}
