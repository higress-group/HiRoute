//! Shutdown-only observation fences after request admission has stopped.
use std::time::Duration;

use super::GatewayObservation;

impl GatewayObservation {
    /// Content decoders and source traversal can enqueue after the HTTP request
    /// has finished. Quiesce both before capturing the Tier 2 ACK frontiers.
    pub(crate) async fn drain_tier2(&self, duration: Duration) -> bool {
        let started = std::time::Instant::now();
        tokio::time::timeout(duration, async {
            while !self.channels.response_capture.is_idle() || !self.channels.content_work.is_idle()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let channels = self
                .tier2_scopes
                .as_ref()
                .and_then(|scopes| scopes.drain_channels())
                .unwrap_or_else(|| {
                    (
                        self.channels.lifecycle.clone(),
                        self.channels.content.clone(),
                    )
                });
            tokio::task::spawn_blocking(move || {
                channels
                    .0
                    .drain(duration.saturating_sub(started.elapsed()))
                    .and_then(|_| channels.1.drain(duration.saturating_sub(started.elapsed())))
                    .is_ok()
            })
            .await
            .unwrap_or(false)
        })
        .await
        .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::core_runtime::observation::{
        GatewayObservationSinks, ObservationAck, ObservationNack, ObservationRecord,
        ObservationRecordSink, accounted_acknowledgement,
    };
    use std::sync::{Arc, Mutex, mpsc};

    struct HeldReceipt {
        entered: tokio::sync::mpsc::UnboundedSender<()>,
        release: Mutex<mpsc::Receiver<()>>,
    }

    impl ObservationRecordSink for HeldReceipt {
        fn deliver(&self, record: &ObservationRecord) -> Result<ObservationAck, ObservationNack> {
            self.entered.send(()).unwrap();
            self.release.lock().unwrap().recv().unwrap();
            Ok(accounted_acknowledgement(record))
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tier2_drain_expires_without_a_receipt_and_completes_after_feedback() {
        let (entered, mut calls) = tokio::sync::mpsc::unbounded_channel();
        let (release, receive) = mpsc::channel();
        let mut sinks = GatewayObservationSinks::discard();
        sinks.lifecycle = Arc::new(HeldReceipt {
            entered,
            release: Mutex::new(receive),
        });
        let observation = GatewayObservation::with_sinks(4096, sinks);
        observation
            .channels
            .lifecycle
            .publish(|_, _, _| serde_json::json!({ "terminal": true }));
        tokio::time::timeout(Duration::from_secs(5), calls.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(!observation.drain_tier2(Duration::from_millis(20)).await);
        release.send(()).unwrap();
        assert!(observation.drain_tier2(Duration::from_secs(5)).await);
    }
}
