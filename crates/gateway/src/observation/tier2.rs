//! Best-effort enterprise delivery. Each existing producer's worker retains its
//! queue credit and temporary backing through the management response.
#[path = "tier2/spill.rs"]
pub mod spill;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use hiroute_control_protocol::v1::{BundleVersion, InstanceIdentity};
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio::time::{sleep, timeout};

pub use super::producer::LifecycleQueueSnapshot;
use super::producer::{
    DELIVERY_BATCH_RECORDS, LIFECYCLE_BATCH_RECORDS, feedback_matches_record,
    receiver_unavailable_nack,
};
use super::wal::reporter::ReportGeneration;
use super::{
    ObservationAck, ObservationFeedbackIdentityV1, ObservationNack, ObservationRecord,
    ObservationRecordSink, accounted_acknowledgement,
};
use spill::ContentSpillRecovery;

#[derive(Clone)]
pub struct Tier2ProducerRun {
    /// Accepted source that opened these two generation-exclusive streams.
    pub anchor: BundleVersion,
    pub streams: Vec<ObservationFeedbackIdentityV1>,
    pub recovery: ContentSpillRecovery,
}

pub type Tier2Feedback = Result<ObservationAck, ObservationNack>;

/// No confirmed per-record outcome. Includes a lost reply after a possible commit.
#[derive(Debug, thiserror::Error)]
#[error("Tier 2 delivery unconfirmed")]
pub struct Tier2Unavailable;

#[derive(Debug, thiserror::Error)]
pub enum Tier2BatchError {
    #[error("Tier 2 batch record budget exceeded")]
    RecordBudgetExceeded,
    #[error("Tier 2 batch byte budget exceeded")]
    ByteBudgetExceeded,
    #[error(transparent)]
    Unavailable(#[from] Tier2Unavailable),
}

/// Authenticated management transport seam. Announcements identify possible
/// prior-process tails for coverage; the receiver owns workload review and
/// producer assignments. A successful send returns feedback for this envelope.
#[async_trait]
pub trait Tier2ReportPort: Send + Sync {
    async fn announce(
        &self,
        instance: &InstanceIdentity,
        generation: &ReportGeneration,
        run: &Tier2ProducerRun,
    ) -> Result<(), Tier2Unavailable>;

    async fn send(
        &self,
        instance: &InstanceIdentity,
        source: &BundleVersion,
        payload: &[u8],
    ) -> Result<Tier2Feedback, Tier2Unavailable>;

    /// Return ordered feedback through the first NACK or the end of the batch.
    /// Single-record ports use the budget response to request a smaller batch.
    async fn send_batch(
        &self,
        instance: &InstanceIdentity,
        source: &BundleVersion,
        payloads: &[&[u8]],
    ) -> Result<Vec<Tier2Feedback>, Tier2BatchError> {
        match payloads {
            [payload] => Ok(vec![self.send(instance, source, payload).await?]),
            [] => Err(Tier2Unavailable.into()),
            _ => Err(Tier2BatchError::RecordBudgetExceeded),
        }
    }
}

struct Submission {
    records: Vec<ObservationRecord>,
    reply: oneshot::Sender<Vec<Tier2Feedback>>,
}

pub(crate) struct Tier2Sink {
    lifecycle: mpsc::Sender<Submission>,
    content: mpsc::Sender<Submission>,
    capture_content: bool,
    pub(crate) retired: Arc<AtomicU64>,
}

struct Lane {
    receiver: mpsc::Receiver<Submission>,
    // Keep the envelope across cancellation at a scope change. The next
    // generation either owns this stream or explicitly retires its records.
    pending: Option<Submission>,
}

pub(crate) struct Tier2Lanes {
    lifecycle: Lane,
    content: Lane,
    retired: Arc<AtomicU64>,
    drain_wake: Arc<Notify>,
    cap_recovery_interval: Duration,
}

pub(crate) fn lanes(capture_content: bool) -> (Arc<Tier2Sink>, Tier2Lanes) {
    // One outstanding exchange per existing synchronous sink worker. Record
    // clones share their encoded bytes and the worker still owns the byte credit.
    let (lifecycle, lifecycle_rx) = mpsc::channel(1);
    let (content, content_rx) = mpsc::channel(1);
    let retired = Arc::new(AtomicU64::new(0));
    (
        Arc::new(Tier2Sink {
            lifecycle,
            content,
            capture_content,
            retired: retired.clone(),
        }),
        Tier2Lanes {
            lifecycle: Lane {
                receiver: lifecycle_rx,
                pending: None,
            },
            content: Lane {
                receiver: content_rx,
                pending: None,
            },
            retired,
            drain_wake: Arc::default(),
            cap_recovery_interval: BATCH_CAP_RECOVERY_INTERVAL,
        },
    )
}

impl ObservationRecordSink for Tier2Sink {
    fn deliver(&self, record: &ObservationRecord) -> Tier2Feedback {
        self.deliver_batch(std::slice::from_ref(record))
            .pop()
            .expect("a single record always receives feedback")
    }

    fn deliver_batch(&self, records: &[ObservationRecord]) -> Vec<Tier2Feedback> {
        let Some(first) = records.first() else {
            return Vec::new();
        };
        let channel = &first.stamp().identity.channel;
        let maximum = if channel.as_ref() == "lifecycle" {
            LIFECYCLE_BATCH_RECORDS
        } else {
            DELIVERY_BATCH_RECORDS
        };
        let records = &records[..records
            .iter()
            .take(maximum)
            .take_while(|record| record.stamp().identity.channel == *channel)
            .count()];
        let lane = match channel.as_ref() {
            "lifecycle" => &self.lifecycle,
            "conversation_content" if self.capture_content => &self.content,
            "conversation_content" => {
                return records
                    .iter()
                    .map(|r| Ok(accounted_acknowledgement(r)))
                    .collect();
            }
            _ => return vec![Err(receiver_unavailable_nack(first, false))],
        };
        let (reply, response) = oneshot::channel();
        if lane
            .blocking_send(Submission {
                records: records.to_vec(),
                reply,
            })
            .is_ok()
            && let Ok(feedback) = response.blocking_recv()
        {
            return feedback;
        }
        // A cancelled exchange may already have committed. Retire the local
        // slots without publishing loss in a different epoch.
        self.retired
            .fetch_add(records.len() as u64, Ordering::Relaxed);
        records
            .iter()
            .map(|r| Ok(accounted_acknowledgement(r)))
            .collect()
    }
}

const INITIAL_BACKOFF: Duration = Duration::from_millis(100);
const MAX_BACKOFF: Duration = Duration::from_secs(5);
const BATCH_CAP_RECOVERY_INTERVAL: Duration = Duration::from_secs(30);

impl Tier2Lanes {
    pub(crate) fn drain_wake(&self) -> Arc<Notify> {
        self.drain_wake.clone()
    }

    pub(crate) async fn run(
        mut self,
        port: Arc<dyn Tier2ReportPort>,
        instance: InstanceIdentity,
        lookup: impl Fn(&ReportGeneration) -> Option<Tier2ProducerRun> + Send + Sync,
        mut generations: watch::Receiver<Option<ReportGeneration>>,
        rpc_timeout: Duration,
    ) {
        loop {
            let generation = generations.borrow_and_update().clone();
            if let Some(generation) = generation
                && let Some(run) = lookup(&generation)
            {
                let current = generations.clone();
                let active = async {
                    let mut backoff = INITIAL_BACKOFF;
                    while !matches!(
                        timeout(rpc_timeout, port.announce(&instance, &generation, &run)).await,
                        Ok(Ok(()))
                    ) {
                        tokio::select! {
                            _ = sleep(backoff) => {}
                            _ = self.drain_wake.notified() => {}
                        }
                        backoff = (backoff * 2).min(MAX_BACKOFF);
                    }
                    let delivery = Delivery {
                        port: port.as_ref(),
                        instance: &instance,
                        generation: &generation,
                        run: &run,
                        current,
                        rpc_timeout,
                        cap_recovery_interval: self.cap_recovery_interval,
                        retired: &self.retired,
                        drain_wake: &self.drain_wake,
                    };
                    tokio::join!(
                        delivery.serve(&mut self.lifecycle, LIFECYCLE_BATCH_RECORDS),
                        delivery.serve(&mut self.content, DELIVERY_BATCH_RECORDS)
                    );
                };
                tokio::select! {
                    biased;
                    changed = generations.changed() => {
                        if changed.is_err() { return; }
                    }
                    _ = active => {
                        if generations.borrow().as_ref() == Some(&generation) { return; }
                    }
                }
            } else if generations.changed().await.is_err() {
                return;
            }
        }
    }
}

struct Delivery<'a> {
    port: &'a dyn Tier2ReportPort,
    instance: &'a InstanceIdentity,
    generation: &'a ReportGeneration,
    run: &'a Tier2ProducerRun,
    current: watch::Receiver<Option<ReportGeneration>>,
    rpc_timeout: Duration,
    cap_recovery_interval: Duration,
    retired: &'a AtomicU64,
    drain_wake: &'a Notify,
}

struct BatchCap {
    maximum: usize,
    limit: usize,
    reduced_at: Option<tokio::time::Instant>,
    probing: bool,
    recovery_interval: Duration,
}

impl BatchCap {
    fn new(maximum: usize, recovery_interval: Duration) -> Self {
        Self {
            maximum,
            limit: maximum,
            reduced_at: None,
            probing: false,
            recovery_interval,
        }
    }

    fn take(&mut self, available: usize, now: tokio::time::Instant) -> usize {
        if available > self.limit
            && self.limit < self.maximum
            && (self.probing
                || self
                    .reduced_at
                    .is_some_and(|at| now.saturating_duration_since(at) >= self.recovery_interval))
        {
            self.limit = (self.limit * 2).min(self.maximum);
            self.probing = self.limit < self.maximum;
            self.reduced_at = self.probing.then_some(now);
        }
        available.min(self.limit)
    }

    fn record_budget_exceeded(&mut self, next_count: usize, now: tokio::time::Instant) {
        self.limit = next_count.max(1);
        self.probing = false;
        self.reduced_at = Some(now);
    }

    fn on_accepted(&mut self, accepted_count: usize) {
        if accepted_count < self.limit && self.probing {
            self.probing = false;
        }
    }
}

impl Delivery<'_> {
    async fn serve(&self, lane: &mut Lane, maximum: usize) {
        let mut batch_cap = BatchCap::new(maximum, self.cap_recovery_interval);
        loop {
            if lane.pending.is_none() {
                lane.pending = lane.receiver.recv().await;
            }
            let Some(submission) = &lane.pending else {
                return;
            };
            if self.current.borrow().as_ref() != Some(self.generation) {
                return;
            }
            let records = &submission.records;
            let feedback = match self.source(&records[0]) {
                Some(source) => {
                    let first_identity = &records[0].stamp().identity;
                    let available = records
                        .iter()
                        .take_while(|r| {
                            r.stamp().identity == *first_identity
                                && r.stamp().bundle_version == records[0].stamp().bundle_version
                        })
                        .count();
                    let count = batch_cap.take(available, tokio::time::Instant::now());
                    self.exchange(&source, &records[..count], &mut batch_cap)
                        .await
                }
                None => records
                    .iter()
                    .take_while(|r| self.source(r).is_none())
                    .map(|r| self.retire(r))
                    .collect(),
            };
            let submission = lane.pending.take().expect("held through exchange");
            let _ = submission.reply.send(feedback);
        }
    }

    fn source(&self, record: &ObservationRecord) -> Option<BundleVersion> {
        if !self.run.streams.contains(&record.feedback_identity()) {
            return None;
        }
        let source = record.stamp().bundle_version.as_deref()?;
        let version = BundleVersion {
            workspace_id: source.workspace_id.clone(),
            control_epoch: source.control_epoch.clone(),
            bundle_revision: source.bundle_revision,
            bundle_sha256: source.bundle_sha256.clone(),
        };
        (version.workspace_id == self.generation.workspace_id
            && version.control_epoch == self.generation.control_epoch
            && version.bundle_revision != 0
            && version.bundle_sha256.len() == 32)
            .then_some(version)
    }

    fn retire(&self, record: &ObservationRecord) -> Tier2Feedback {
        self.retired.fetch_add(1, Ordering::Relaxed);
        Ok(accounted_acknowledgement(record))
    }

    async fn exchange(
        &self,
        version: &BundleVersion,
        records: &[ObservationRecord],
        batch_cap: &mut BatchCap,
    ) -> Vec<Tier2Feedback> {
        let payloads: Vec<_> = records.iter().map(ObservationRecord::payload).collect();
        let mut count = records.len();
        let mut backoff = INITIAL_BACKOFF;
        let mut first_rejection = None;
        loop {
            let call = self
                .port
                .send_batch(self.instance, version, &payloads[..count]);
            match timeout(self.rpc_timeout, call).await {
                Ok(Err(Tier2BatchError::ByteBudgetExceeded)) if count > 1 => {
                    // Only split this oversized batch; later smaller records
                    // keep the lane's full record cap.
                    count /= 2;
                    continue;
                }
                Ok(Err(Tier2BatchError::RecordBudgetExceeded)) if count > 1 => {
                    // This attempt was rejected before admission. The producer
                    // retains the suffix until it receives its own feedback.
                    count /= 2;
                    batch_cap.record_budget_exceeded(count, tokio::time::Instant::now());
                    continue;
                }
                Ok(Ok(mut feedback)) if valid_feedback(&records[..count], &feedback) => {
                    let index = feedback.len() - 1;
                    if let Err(nack) = &feedback[index] {
                        if nack.expected_sequence > records[index].stamp().sequence {
                            feedback[index] = self.retire(&records[index]);
                        } else if nack.retryable {
                            if index > 0 {
                                feedback.pop();
                                batch_cap.on_accepted(count);
                                return feedback;
                            }
                            let first =
                                first_rejection.get_or_insert_with(tokio::time::Instant::now);
                            if first.elapsed() < self.rpc_timeout {
                                if let super::ObservationNackDetailV1::ReceiverUnavailable {
                                    retry_after_millis: Some(delay),
                                } = &nack.detail
                                {
                                    backoff =
                                        backoff.max(Duration::from_millis(*delay).min(MAX_BACKOFF));
                                }
                                self.wait_to_retry(&mut backoff).await;
                                continue;
                            }
                        }
                    }
                    batch_cap.on_accepted(count);
                    return feedback;
                }
                _ => {}
            }
            // A missing, malformed or late receipt may follow a commit.
            // Replay identical source and payloads until the outcome is known.
            self.wait_to_retry(&mut backoff).await;
        }
    }

    async fn wait_to_retry(&self, backoff: &mut Duration) {
        tokio::select! {
            _ = sleep(*backoff) => {}
            _ = self.drain_wake.notified() => {}
        }
        *backoff = (*backoff * 2).min(MAX_BACKOFF);
    }
}

fn valid_feedback(records: &[ObservationRecord], feedback: &[Tier2Feedback]) -> bool {
    // Storage commits an ordered prefix and stops at the first NACK.
    // A short ACK-only receipt, empty receipt or misplaced NACK is ambiguous.
    match feedback.split_last() {
        Some((last, prefix)) => {
            feedback.len() <= records.len()
                && (feedback.len() == records.len() || last.is_err())
                && prefix.iter().all(Result::is_ok)
                && records
                    .iter()
                    .zip(feedback)
                    .all(|(record, result)| feedback_matches_record(record, result))
        }
        None => false,
    }
}

#[cfg(test)]
#[path = "tier2/sender_tests.rs"]
mod sender_tests;
