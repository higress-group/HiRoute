use std::fmt::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const PRODUCER_CHANNELS: [&str; 3] = ["execution_fact", "run_relation", "native_continuation"];

/// In-memory counters and gauges. Scraping performs no filesystem operations.
pub struct DirectUsageMetrics {
    batches: AtomicUsize,
    staged_records: AtomicUsize,
    pub(super) bytes: Arc<AtomicUsize>,
    origin: Instant,
    oldest: AtomicU64,
    retries: AtomicU64,
    rejected: AtomicU64,
    dropped_records: AtomicU64,
    dropped_batches: AtomicU64,
    producer_dropped_records: [Arc<AtomicU64>; PRODUCER_CHANNELS.len()],
    last_ack: AtomicU64,
}

impl DirectUsageMetrics {
    /// Share the producer's source counter at assembly. Gap delivery and its
    /// ACK never change this counter, even if the range is replayed or compacted.
    pub(in super::super) fn producer_drop_counter(&self, channel: &str) -> Option<Arc<AtomicU64>> {
        let index = PRODUCER_CHANNELS.iter().position(|name| *name == channel)?;
        Some(self.producer_dropped_records[index].clone())
    }

    pub fn render_prometheus(&self) -> String {
        let stamp = self.oldest.load(Ordering::Relaxed);
        let oldest = if stamp == 0 || self.queue_bytes() == 0 {
            0.0
        } else {
            self.origin.elapsed().as_secs_f64() - (stamp - 1) as f64 / 1_000_000_000.0
        }
        .max(0.0);
        let mut rendered = format!(
            "# TYPE hiroute_usage_queue_batches gauge\nhiroute_usage_queue_batches {}\n\
# TYPE hiroute_usage_queue_bytes gauge\nhiroute_usage_queue_bytes {}\n\
# TYPE hiroute_usage_oldest_batch_age_seconds gauge\nhiroute_usage_oldest_batch_age_seconds {}\n\
# TYPE hiroute_usage_retries_total counter\nhiroute_usage_retries_total {}\n\
# TYPE hiroute_usage_rejected_total counter\nhiroute_usage_rejected_total {}\n\
# TYPE hiroute_usage_dropped_total counter\nhiroute_usage_dropped_total{{unit=\"records\"}} {}\nhiroute_usage_dropped_total{{unit=\"batches\"}} {}\n\
# TYPE hiroute_usage_last_ack_timestamp_seconds gauge\nhiroute_usage_last_ack_timestamp_seconds {}\n",
            self.queue_batches(),
            self.queue_bytes(),
            oldest,
            self.retries_total(),
            self.rejected_total(),
            self.dropped_total(),
            self.dropped_batches_total(),
            self.last_ack.load(Ordering::Relaxed),
        );
        rendered.push_str("# TYPE hiroute_usage_producer_dropped_total counter\n");
        for (channel, count) in PRODUCER_CHANNELS.iter().zip(&self.producer_dropped_records) {
            writeln!(
                rendered,
                "hiroute_usage_producer_dropped_total{{channel=\"{channel}\"}} {}",
                count.load(Ordering::Relaxed),
            )
            .expect("writing to String cannot fail");
        }
        rendered
    }
    pub fn queue_batches(&self) -> usize {
        self.batches.load(Ordering::Relaxed)
            + usize::from(self.staged_records.load(Ordering::Relaxed) > 0)
    }
    pub fn queue_bytes(&self) -> usize {
        self.bytes.load(Ordering::Relaxed)
    }
    pub fn retries_total(&self) -> u64 {
        self.retries.load(Ordering::Relaxed)
    }
    pub fn rejected_total(&self) -> u64 {
        self.rejected.load(Ordering::Relaxed)
    }
    pub fn dropped_total(&self) -> u64 {
        self.dropped_records.load(Ordering::Relaxed)
    }
    pub fn dropped_batches_total(&self) -> u64 {
        self.dropped_batches.load(Ordering::Relaxed)
    }
    pub(super) fn stage(&self, created_at: Instant) {
        self.staged_records.fetch_add(1, Ordering::Relaxed);
        let stamp = self.stamp(created_at);
        let _ = self
            .oldest
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |old| {
                Some(if old == 0 { stamp } else { old.min(stamp) })
            });
    }
    pub(super) fn unstage(&self) {
        self.staged_records.fetch_sub(1, Ordering::Relaxed);
    }
    pub(super) fn queue(&self, batches: usize, oldest: Option<Instant>) {
        self.batches.store(batches, Ordering::Relaxed);
        let stamp = oldest.map_or(0, |time| self.stamp(time));
        if self.staged_records.load(Ordering::Relaxed) == 0 {
            self.oldest.store(stamp, Ordering::Relaxed);
        } else if stamp > 0 {
            let _ = self
                .oldest
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |old| {
                    Some(if old == 0 { stamp } else { old.min(stamp) })
                });
        }
    }
    fn stamp(&self, time: Instant) -> u64 {
        time.saturating_duration_since(self.origin)
            .as_nanos()
            .min((u64::MAX - 1) as u128) as u64
            + 1
    }
    pub(super) fn dropped(&self, records: usize, batches: usize) {
        self.dropped_records
            .fetch_add(records as u64, Ordering::Relaxed);
        self.dropped_batches
            .fetch_add(batches as u64, Ordering::Relaxed);
    }
    pub(super) fn rejected(&self) {
        self.rejected.fetch_add(1, Ordering::Relaxed);
    }
    pub(super) fn retry(&self) {
        self.retries.fetch_add(1, Ordering::Relaxed);
    }
    pub(super) fn ack(&self) {
        self.last_ack.store(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            Ordering::Relaxed,
        );
    }
}

impl Default for DirectUsageMetrics {
    fn default() -> Self {
        Self {
            batches: AtomicUsize::new(0),
            staged_records: AtomicUsize::new(0),
            bytes: Arc::new(AtomicUsize::new(0)),
            origin: Instant::now(),
            oldest: AtomicU64::new(0),
            retries: AtomicU64::new(0),
            rejected: AtomicU64::new(0),
            dropped_records: AtomicU64::new(0),
            dropped_batches: AtomicU64::new(0),
            producer_dropped_records: std::array::from_fn(|_| Arc::default()),
            last_ack: AtomicU64::new(0),
        }
    }
}
