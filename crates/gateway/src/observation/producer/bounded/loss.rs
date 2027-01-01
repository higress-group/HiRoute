//! Loss retains original source authority through retries and bounded compaction.
use super::super::super::schema::{
    LossWatermarkV1, OBSERVATION_GAP_HEARTBEAT_SCHEMA, ObservationGapHeartbeatV1,
    ProducerDescriptorV1,
};
use super::*;
use std::sync::{OnceLock, atomic::AtomicBool};

#[derive(Default)]
pub(super) struct LossScope {
    pub(super) accounting: OnceLock<(String, String)>,
    contaminated: AtomicBool,
}

impl ByteBoundedObservationProducer {
    /// Bind a fresh stream before it becomes available to any request.
    pub(in super::super) fn bind_tier2_scope(
        &self,
        workspace_id: &str,
        control_epoch: &str,
    ) -> bool {
        if !self.shared.tier2 || workspace_id.is_empty() || control_epoch.is_empty() {
            return false;
        }
        // The owner installs this binding before sharing the stream with requests.
        if self.shared.next_sequence.load(Ordering::Acquire) != 1 {
            return false;
        }
        let accounting = (workspace_id.to_owned(), control_epoch.to_owned());
        let scope = &self.shared.loss_scope;
        if let Some(bound) = scope.accounting.get() {
            return bound == &accounting;
        }
        scope.accounting.set(accounting).is_ok()
    }

    pub(super) fn reserve_sequence(
        &self,
        source: Option<&super::super::super::RequestBundleVersion>,
    ) -> u64 {
        let scope = &self.shared.loss_scope;
        // A mismatched caller permanently withdraws the exclusive-scope proof
        // before its sequence allocation can become part of a loss interval.
        if let Some(accounting) = scope.accounting.get() {
            if source.is_none_or(|version| !same_scope(version, accounting)) {
                scope.contaminated.store(true, Ordering::Release);
            }
            // Bound sequence allocations carry earlier contamination through
            // the RMW chain before a later sequence can enter compaction.
            return self.shared.next_sequence.fetch_add(1, Ordering::AcqRel);
        }
        self.shared.next_sequence.fetch_add(1, Ordering::Relaxed)
    }
}

pub(super) fn same_scope(
    source: &super::super::super::RequestBundleVersion,
    accounting: &(String, String),
) -> bool {
    source.workspace_id == accounting.0 && source.control_epoch == accounting.1
}

#[derive(Clone)]
pub(super) struct PendingLoss {
    pub(super) watermark: ObservationLossWatermark,
    pub(super) bundle_version: Option<Arc<super::super::super::RequestBundleVersion>>,
}

#[cfg(test)]
pub(super) fn record_loss(shared: &ProducerShared, loss: ObservationLossWatermark) {
    record_loss_in_bundle(shared, loss, None);
}

pub(super) fn record_loss_in_bundle(
    shared: &ProducerShared,
    loss: ObservationLossWatermark,
    bundle_version: Option<Arc<super::super::super::RequestBundleVersion>>,
) {
    if let Some(lifecycle) = shared.bound_lifecycle() {
        lifecycle.record_loss(
            &mut lock(&lifecycle.losses),
            PendingLoss {
                watermark: loss,
                bundle_version,
            },
            shared.loss_scope.accounting.get().expect("installed scope"),
        );
        return;
    }
    let mut pending = lock(&shared.pending_loss);
    pending.push_back(PendingLoss {
        watermark: loss,
        bundle_version: bundle_version.filter(|_| shared.tier2),
    });
    pending
        .make_contiguous()
        .sort_by_key(|loss| loss.watermark.first_sequence);
    let mut merged: VecDeque<PendingLoss> = VecDeque::with_capacity(pending.len());
    for loss in pending.drain(..) {
        if let Some(last) = merged.back_mut()
            && last.watermark.reason == loss.watermark.reason
            && last.bundle_version == loss.bundle_version
            && last
                .watermark
                .last_sequence
                .checked_add(1)
                .is_some_and(|next| next >= loss.watermark.first_sequence)
        {
            last.watermark.last_sequence = last
                .watermark
                .last_sequence
                .max(loss.watermark.last_sequence);
        } else {
            merged.push_back(loss);
        }
    }
    *pending = merged;
    if pending.len() > MAX_PENDING_LOSS_RANGES {
        let first = pending
            .front()
            .expect("pending loss exists")
            .watermark
            .first_sequence;
        let last = pending
            .iter()
            .map(|loss| loss.watermark.last_sequence)
            .max()
            .expect("pending loss exists");
        let mut bundle_version = pending.front().and_then(|loss| loss.bundle_version.clone());
        let mut covered_through = first.saturating_sub(1);
        for loss in pending.iter() {
            if loss.watermark.first_sequence > covered_through.saturating_add(1)
                || loss.bundle_version != bundle_version
            {
                bundle_version = None;
            }
            covered_through = covered_through.max(loss.watermark.last_sequence);
        }
        let scope = &shared.loss_scope;
        if let Some(accounting) = scope.accounting.get()
            && !scope.contaminated.load(Ordering::Acquire)
            && pending.iter().all(|loss| {
                loss.bundle_version
                    .as_ref()
                    .is_some_and(|source| same_scope(source, accounting))
            })
        {
            // The bound stream proves scope for intervening queued entries
            // that the worker will discard under this compaction.
            // The heartbeat retains the final lost sequence's exact bundle.
            bundle_version = pending
                .iter()
                .rev()
                .find(|loss| loss.watermark.last_sequence == last)
                .and_then(|loss| loss.bundle_version.clone());
        }
        pending.clear();
        // Unbound or mixed-scope compaction keeps conservative attribution.
        pending.push_back(PendingLoss {
            watermark: ObservationLossWatermark {
                first_sequence: first,
                last_sequence: last,
                reason: ObservationLossReason::Compacted,
            },
            bundle_version,
        });
    }
}

pub(super) fn has_pending_loss(shared: &ProducerShared) -> bool {
    if let Some(lifecycle) = shared.bound_lifecycle() {
        return !lock(&lifecycle.losses).is_empty();
    }
    !lock(&shared.pending_loss).is_empty()
}

pub(super) fn pending_loss_at(
    shared: &ProducerShared,
    expected_sequence: u64,
) -> Option<PendingLoss> {
    if let Some(lifecycle) = shared.bound_lifecycle() {
        let mut pending = lock(&lifecycle.losses);
        let (_, first) = pending.first_key_value()?;
        if first.watermark.first_sequence > expected_sequence {
            return None;
        }
        debug_assert_eq!(first.watermark.first_sequence, expected_sequence);
        return pending.pop_first().map(|(_, loss)| loss);
    }
    let mut pending = lock(&shared.pending_loss);
    while pending
        .front()
        .is_some_and(|loss| loss.watermark.last_sequence < expected_sequence)
    {
        pending.pop_front();
    }
    let mut loss = pending.front()?.clone();
    if loss.watermark.first_sequence > expected_sequence {
        return None;
    }
    pending.pop_front();
    loss.watermark.first_sequence = expected_sequence;
    Some(loss)
}

impl ByteBoundedObservationProducer {
    pub(super) fn wake_for_loss(&self) {
        // Coalesce pulses for Tier 2. A full queue already wakes the worker.
        let coalesce = self.shared.content.is_some() || self.shared.bound_lifecycle().is_some();
        if coalesce && self.shared.loss_wake_queued.swap(true, Ordering::AcqRel) {
            return;
        }
        if self
            .sender
            .try_send(Box::new(ProducerMessage::GapHeartbeat))
            .is_err()
            && coalesce
        {
            self.shared.loss_wake_queued.store(false, Ordering::Release);
        }
    }
}

#[cfg(test)]
pub(super) fn gap_heartbeat_record(
    identity: &ObservationProducerIdentity,
    loss: ObservationLossWatermark,
) -> ObservationRecord {
    gap_heartbeat_record_in_bundle(identity, loss, None)
}

pub(super) fn gap_heartbeat_record_in_bundle(
    identity: &ObservationProducerIdentity,
    loss: ObservationLossWatermark,
    bundle_version: Option<Arc<super::super::super::RequestBundleVersion>>,
) -> ObservationRecord {
    let stamp = ObservationSequenceStamp {
        identity: identity.clone(),
        sequence: loss.last_sequence,
        bundle_version,
        loss_watermark: Some(loss),
    };
    let payload: Arc<[u8]> = serde_json::to_vec(&ObservationGapHeartbeatV1 {
        schema_version: OBSERVATION_GAP_HEARTBEAT_SCHEMA.into(),
        channel: identity.channel.to_string(),
        producer: ProducerDescriptorV1 {
            component: identity.component.to_string(),
            revision: identity.revision.to_string(),
            producer_id: identity.producer_id.to_string(),
            producer_epoch: identity.producer_epoch.to_string(),
            stream_id: identity.stream_id.to_string(),
        },
        sequence: loss.last_sequence,
        event_id: format!(
            "gap:{}:{}:{}:{}",
            identity.stream_id,
            loss.first_sequence,
            loss.last_sequence,
            loss_reason_label(loss.reason)
        ),
        loss_watermark: LossWatermarkV1 {
            first_sequence: loss.first_sequence,
            last_sequence: loss.last_sequence,
            reason: loss_reason_label(loss.reason).into(),
        },
        completeness_delta: "partial".into(),
    })
    .unwrap_or_else(|_| {
        br#"{"schema_version":"hiroute.observation.gap-heartbeat/v1","completeness_delta":"partial"}"#.to_vec()
    })
    .into();
    ObservationRecord {
        stamp,
        accounted_bytes: payload.len().saturating_add(RECORD_ACCOUNTING_BYTES),
        payload,
        gap_heartbeat: true,
        timing: None,
    }
}

fn loss_reason_label(reason: ObservationLossReason) -> &'static str {
    match reason {
        ObservationLossReason::PublishContended => "publish_contended",
        ObservationLossReason::QueueBytesExceeded => "queue_bytes_exceeded",
        ObservationLossReason::QueueEventsExceeded => "queue_events_exceeded",
        ObservationLossReason::EventTooLarge => "event_too_large",
        ObservationLossReason::SinkFailed => "sink_failed",
        ObservationLossReason::SinkPanicked => "sink_panicked",
        ObservationLossReason::SinkNack => "sink_nack",
        ObservationLossReason::WorkerDisconnected => "worker_disconnected",
        ObservationLossReason::Compacted => "compacted",
    }
}

pub(super) fn restore_worker_loss(
    shared: &ProducerShared,
    sequence: u64,
    reason: ObservationLossReason,
    bundle_version: Option<Arc<super::super::super::RequestBundleVersion>>,
) {
    record_loss_in_bundle(
        shared,
        ObservationLossWatermark {
            first_sequence: sequence,
            last_sequence: sequence,
            reason,
        },
        bundle_version,
    );
    shared.dropped.fetch_add(1, Ordering::Relaxed);
}
