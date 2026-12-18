use std::future::pending;
use std::sync::atomic::Ordering;
use std::time::Duration;

use hiroute_control_protocol::upstream_capture::MAX_UPLOAD_BYTES;
use hiroute_control_protocol::v1::{BundleVersion, InstanceIdentity};
use sha2::{Digest, Sha256};
use tokio::time::{Instant, sleep_until, timeout};

use super::{Submission, UploadError, UpstreamCapturePort, UpstreamCaptureWorker};

// A fast capture can arrive before the Tier 1 execution fact that authorizes it.
const MAX_ATTEMPTS: u32 = 12;
const MAX_BACKOFF: Duration = Duration::from_secs(5);
const TIMING: Timing = Timing {
    attempt_timeout: Duration::from_secs(10),
    initial_backoff: Duration::from_millis(100),
};

#[derive(Clone, Copy)]
struct Timing {
    attempt_timeout: Duration,
    initial_backoff: Duration,
}

impl Timing {
    fn backoff(self, attempts: u32) -> Duration {
        (self.initial_backoff * (1 << (attempts - 1))).min(MAX_BACKOFF)
    }
}

struct Delivery {
    submission: Submission,
    capture_id: Option<String>,
    attempts: u32,
}

struct Retry {
    at: Instant,
    delivery: Delivery,
}

enum Ready {
    Input,
    Retry(usize),
}

// Keep all uploads and timers inside the parent worker future so dropping it
// from the sync service retires the channel, the deferred records and the RPC.
impl UpstreamCaptureWorker {
    pub(crate) async fn run(self, port: &dyn UpstreamCapturePort, instance: &InstanceIdentity) {
        self.run_with_timing(port, instance, TIMING).await;
    }

    async fn run_with_timing(
        mut self,
        port: &dyn UpstreamCapturePort,
        instance: &InstanceIdentity,
        timing: Timing,
    ) {
        let mut delayed = Vec::<Retry>::new();
        let mut channel_open = true;
        let mut prefer_retry = false;
        while channel_open || !delayed.is_empty() {
            tokio::task::consume_budget().await;
            // The record budget bounds this scan. The earliest deadline wins,
            // with insertion order for ties.
            let next_retry = delayed
                .iter()
                .enumerate()
                .min_by_key(|(_, retry)| retry.at)
                .map(|(index, retry)| (index, retry.at));
            let retry = async move {
                let Some((index, at)) = next_retry else {
                    return pending().await;
                };
                if at > Instant::now() {
                    sleep_until(at).await;
                }
                Ready::Retry(index)
            };
            let mut incoming = None;
            let fresh = async {
                if channel_open {
                    incoming = self.receiver.recv().await;
                    Ready::Input
                } else {
                    pending().await
                }
            };
            // Alternate preference when both lanes are ready. An empty lane
            // leaves the other free to progress without waiting for a turn.
            let ready = if prefer_retry {
                tokio::select! {
                    biased;
                    ready = retry => ready,
                    ready = fresh => ready,
                }
            } else {
                tokio::select! {
                    biased;
                    ready = fresh => ready,
                    ready = retry => ready,
                }
            };
            let mut delivery = match ready {
                Ready::Input => {
                    let Some(submission) = incoming else {
                        channel_open = false;
                        continue;
                    };
                    prefer_retry = true;
                    Delivery {
                        submission,
                        capture_id: None,
                        attempts: 0,
                    }
                }
                Ready::Retry(index) => {
                    prefer_retry = false;
                    delayed.remove(index).delivery
                }
            };
            if let Some(at) = delivery.attempt(port, instance, timing).await {
                delayed.push(Retry { at, delivery });
            }
        }
    }
}

impl Delivery {
    async fn attempt(
        &mut self,
        port: &dyn UpstreamCapturePort,
        instance: &InstanceIdentity,
        timing: Timing,
    ) -> Option<Instant> {
        let Submission {
            source,
            payload,
            counters,
            finished,
            ..
        } = &mut self.submission;
        let Some(payload) = payload
            .encode()
            .filter(|payload| payload.len() <= MAX_UPLOAD_BYTES)
        else {
            counters.encoding_dropped.fetch_add(1, Ordering::Relaxed);
            *finished = true;
            return None;
        };
        let capture_id = self
            .capture_id
            .get_or_insert_with(|| capture_id(instance, source, &payload));
        self.attempts += 1;
        // Includes projected-token reads, TLS reconnection and the RPC.
        let outcome = timeout(
            timing.attempt_timeout,
            port.upload(instance, source, capture_id, &payload),
        )
        .await
        .unwrap_or(Err(UploadError::Transient));
        match outcome {
            Ok(duplicate) => {
                counters.uploaded.fetch_add(1, Ordering::Relaxed);
                if duplicate {
                    counters.duplicates.fetch_add(1, Ordering::Relaxed);
                }
            }
            Err(UploadError::Rejected) => {
                counters.rejected.fetch_add(1, Ordering::Relaxed);
            }
            Err(UploadError::Transient) if self.attempts == MAX_ATTEMPTS => {
                counters.transient_dropped.fetch_add(1, Ordering::Relaxed);
            }
            Err(UploadError::Transient) => {
                counters.retries.fetch_add(1, Ordering::Relaxed);
                return Some(Instant::now() + timing.backoff(self.attempts));
            }
        }
        *finished = true;
        None
    }
}

fn capture_id(instance: &InstanceIdentity, source: &BundleVersion, payload: &[u8]) -> String {
    let mut digest = Sha256::new();
    for part in [
        instance.pod_uid.as_bytes(),
        instance.process_epoch.as_bytes(),
        source.workspace_id.as_bytes(),
        source.control_epoch.as_bytes(),
        &source.bundle_revision.to_be_bytes(),
        &source.bundle_sha256,
        payload,
    ] {
        digest.update((part.len() as u64).to_be_bytes());
        digest.update(part);
    }
    digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
#[path = "scheduler_tests.rs"]
mod tests;
