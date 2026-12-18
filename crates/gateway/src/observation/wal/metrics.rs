//! Optional WAL delivery accounting. Scrapes read cached metadata and never open WAL files.
use super::*;
use std::collections::BTreeMap;
use std::sync::Weak;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Clone)]
pub(super) struct SegmentMetrics {
    pending: u64,
    bytes: u64,
    created: SystemTime,
}

impl SegmentMetrics {
    pub(super) fn new(pending: usize, bytes: usize, created: SystemTime) -> Self {
        Self {
            pending: pending as u64,
            bytes: bytes as u64,
            created,
        }
    }
}

#[derive(Default)]
struct Inventory {
    entries: BTreeMap<PathBuf, SegmentMetrics>,
    times: BTreeMap<SystemTime, u64>,
    records: u64,
    bytes: u64,
}

impl Inventory {
    fn update(&mut self, path: PathBuf, next: Option<SegmentMetrics>) {
        if let Some(previous) = self.entries.remove(&path) {
            self.records -= previous.pending;
            self.bytes -= previous.bytes;
            if let Some(count) = self.times.get_mut(&previous.created) {
                *count -= 1;
                if *count == 0 {
                    self.times.remove(&previous.created);
                }
            }
        }
        if let Some(next) = next.filter(|value| value.pending > 0) {
            self.records += next.pending;
            self.bytes += next.bytes;
            *self.times.entry(next.created).or_default() += 1;
            self.entries.insert(path, next);
        }
    }
}

#[derive(Default)]
struct State {
    inventory: Inventory,
    changes: BTreeMap<PathBuf, Option<SegmentMetrics>>,
    scanning: bool,
    invalidated: bool,
    ready: bool,
}

/// Process-local counters and a recoverable inventory of retained, unconfirmed WAL.
/// Keeping this object alive never keeps a Gateway's writer lock alive.
#[derive(Default)]
pub struct WalMetrics {
    enabled: AtomicBool,
    state: parking_lot::Mutex<State>,
    timeout_failures: AtomicU64,
    unavailable_failures: AtomicU64,
    last_ack: AtomicU64,
}

impl WalMetrics {
    /// Prometheus text with closed reason labels. Unknown inventory is omitted,
    /// rather than reported as zero, including during collector contention.
    /// Counters reset when the Gateway restarts.
    pub fn render_prometheus(&self) -> String {
        use std::fmt::Write;
        let snapshot = self.state.try_lock().and_then(|state| {
            state.ready.then(|| {
                let inv = &state.inventory;
                (
                    inv.records,
                    inv.entries.len(),
                    inv.bytes,
                    inv.times.first_key_value().map(|(at, _)| *at),
                )
            })
        });
        let mut text = String::with_capacity(1400);
        macro_rules! gauge {
            ($name:literal, $help:literal, $value:expr) => {
                writeln!(
                    text,
                    concat!(
                        "# HELP hiroute_wal_",
                        $name,
                        " ",
                        $help,
                        "\n# TYPE hiroute_wal_",
                        $name,
                        " gauge\nhiroute_wal_",
                        $name,
                        " {}"
                    ),
                    $value
                )
                .unwrap()
            };
        }
        gauge!(
            "metrics_ready",
            "Whether the pending WAL inventory is available.",
            u8::from(snapshot.is_some())
        );
        if let Some((records, segments, bytes, oldest)) = snapshot {
            let age = oldest.map_or(0.0, |at| at.elapsed().unwrap_or_default().as_secs_f64());
            gauge!(
                "pending_records",
                "Usage records without a durable acknowledgement.",
                records
            );
            gauge!(
                "pending_segments",
                "Segments containing unacknowledged usage records.",
                segments
            );
            gauge!(
                "pending_bytes",
                "Encoded bytes of segments with unacknowledged records.",
                bytes
            );
            gauge!(
                "oldest_pending_seconds",
                "Age of the oldest pending segment in seconds.",
                age
            );
        }
        text.push_str("# HELP hiroute_wal_report_failures_total Failed usage RPC attempts since process start.\n\
                       # TYPE hiroute_wal_report_failures_total counter\n");
        for (reason, counter) in [
            ("timeout", &self.timeout_failures),
            ("unavailable", &self.unavailable_failures),
        ] {
            writeln!(
                text,
                "hiroute_wal_report_failures_total{{reason=\"{reason}\"}} {}",
                counter.load(Ordering::Relaxed)
            )
            .unwrap();
        }
        gauge!(
            "last_ack_timestamp_seconds",
            "Unix time of the latest advancing durable ACK in this process, or zero.",
            self.last_ack.load(Ordering::Relaxed)
        );
        text
    }

    pub(super) fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub(super) fn update(&self, path: &Path, next: Option<SegmentMetrics>) {
        if !self.enabled.load(Ordering::Relaxed) {
            return;
        }
        let mut state = self.state.lock();
        state.inventory.update(path.into(), next.clone());
        if state.scanning {
            state.changes.insert(path.into(), next);
        }
    }

    pub(super) fn invalidate(&self) {
        if !self.is_enabled() {
            return;
        }
        let mut state = self.state.lock();
        state.ready = false;
        if state.scanning {
            state.invalidated = true;
        }
    }

    pub(super) fn failed_report(&self, timeout: bool) {
        if !self.enabled.load(Ordering::Relaxed) {
            return;
        }
        let counter = if timeout {
            &self.timeout_failures
        } else {
            &self.unavailable_failures
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn acknowledge(&self, advanced: bool) {
        if advanced
            && self.is_enabled()
            && let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH)
        {
            self.last_ack.store(now.as_secs(), Ordering::Relaxed);
        }
    }

    fn begin_scan(&self) {
        let mut state = self.state.lock();
        state.scanning = true;
        state.invalidated = false;
        state.changes.clear();
    }

    fn finish_scan(&self, scanned: Result<Inventory, WalError>) {
        let retired = {
            let mut state = self.state.lock();
            state.scanning = false;
            let scanned = if state.invalidated {
                Err(invalid())
            } else {
                scanned
            };
            match scanned {
                Ok(mut inventory) => {
                    for (path, next) in std::mem::take(&mut state.changes) {
                        inventory.update(path, next);
                    }
                    state.ready = true;
                    Some(std::mem::replace(&mut state.inventory, inventory))
                }
                Err(_) => {
                    state.changes.clear();
                    state.ready = false;
                    None
                }
            }
        };
        // Deallocating a large recovered inventory must not hold the writer's short lock.
        drop(retired);
    }

    fn monitor(self: Arc<Self>, owner: Weak<Tier1Wal>) {
        loop {
            if owner.strong_count() == 0 {
                self.state.lock().ready = false;
                return;
            }
            if !self.state.lock().ready {
                self.begin_scan();
                self.finish_scan(scan(&owner));
            }
            std::thread::sleep(Duration::from_secs(5));
        }
    }
}

impl Tier1Wal {
    /// Enable asynchronous inventory recovery once. The listener receives only a
    /// metrics handle, so its lifetime cannot delay the next WAL writer.
    pub fn metrics(self: &Arc<Self>) -> io::Result<Arc<WalMetrics>> {
        let metrics = self.metrics.clone();
        // This is the same lock already used to publish a segment. Enabling
        // between a durable write and its accounting update cannot lose that row.
        let _publication = self
            .next_segment
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !metrics.enabled.swap(true, Ordering::SeqCst) {
            let owner = Arc::downgrade(self);
            let monitor = metrics.clone();
            std::thread::Builder::new()
                .name("hiroute-wal-metrics".into())
                .spawn(move || monitor.monitor(owner))
                .inspect_err(|_| metrics.enabled.store(false, Ordering::SeqCst))?;
        }
        Ok(metrics)
    }
}

fn scan(owner: &Weak<Tier1Wal>) -> Result<Inventory, WalError> {
    let paths = owner.upgrade().ok_or_else(invalid)?.pending_segments()?;
    let mut inventory = Inventory::default();
    for path in paths {
        // A listener keeps only WalMetrics. Release the temporary WAL owner
        // after every segment so backlog size does not extend writer ownership.
        let wal = owner.upgrade().ok_or_else(invalid)?;
        let _read = wal.reclamation.read();
        if !path.try_exists()? {
            continue;
        }
        let segment = wal.read_segment(&path)?;
        inventory.update(
            path,
            Some(segment.metric(&segment.acknowledged).ok_or_else(invalid)?),
        );
    }
    owner.upgrade().ok_or_else(invalid)?.check_root()?;
    Ok(inventory)
}

#[cfg(test)]
#[path = "metrics_tests.rs"]
mod tests;
