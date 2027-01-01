#[path = "drain.rs"]
mod drain;
pub(crate) use drain::ReporterDrain;

/// Accounting scope confirmed by this process's in-memory configuration.
#[derive(Clone, PartialEq, Eq)]
pub struct ReportGeneration {
    pub workspace_id: String,
    pub control_epoch: String,
}

#[derive(Debug, thiserror::Error)]
#[error("usage reporter unavailable")]
pub struct ReportUnavailable;
use super::DirectUsageBuffer;
use async_trait::async_trait;
use hiroute_control_protocol::v1::{
    InstanceIdentity, ReportUsageBatchRequest, ReportUsageBatchResponse,
};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio::time::{sleep, timeout};

const INITIAL_RETRY: Duration = Duration::from_millis(250);
const MAX_RETRY: Duration = Duration::from_secs(5);
const RPC_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReportErrorKind {
    Retryable,
    Rejected,
}

/// Direct delivery distinguishes corrupt immutable payloads from outages.
#[async_trait]
pub trait DirectUsageReportPort: Send + Sync {
    async fn report_direct_usage_batch(
        &self,
        request: ReportUsageBatchRequest,
    ) -> Result<ReportUsageBatchResponse, ReportErrorKind>;
}

pub(crate) async fn run_direct_reporter_with_drain(
    buffer: Arc<DirectUsageBuffer>,
    instance: InstanceIdentity,
    mut generations: watch::Receiver<Option<ReportGeneration>>,
    port: Arc<dyn DirectUsageReportPort>,
    drain: Arc<ReporterDrain>,
) -> Result<(), ReportUnavailable> {
    if buffer.reporter_running.swap(true, Ordering::AcqRel) {
        return Err(ReportUnavailable);
    }
    let _lease = ReporterLease(buffer.clone());
    let mut delay = INITIAL_RETRY;
    let mut draining = None;
    let mut last_warning = None;
    let mut last_dropped = 0;
    loop {
        if generations.has_changed().is_err() {
            return Ok(());
        }
        let scope = generations.borrow_and_update().clone();
        if draining.is_none() {
            draining = drain.take();
        }
        warn_drops(&buffer, &mut last_warning, &mut last_dropped);
        if buffer.is_empty()
            && let Some(reply) = draining.take()
        {
            let _ = reply.send(true);
        }
        let batch =
            scope.and_then(|scope| buffer.next_batch(&scope.workspace_id, &scope.control_epoch));
        if let Some(batch) = batch {
            let batch_id = batch.batch_id();
            let response = tokio::select! {
                biased;
                _ = generations.changed() => {
                    let id = batch.id;
                    drop(batch);
                    buffer.settle(id, false);
                    continue;
                }
                response = timeout(RPC_TIMEOUT, port.report_direct_usage_batch(batch.request(&instance))) => response,
            };
            match response {
                Ok(Ok(response))
                    if response.control_epoch == batch.control_epoch
                        && response.batch_id == batch_id =>
                {
                    buffer.settle(batch.id, true);
                    buffer.metrics.ack();
                    delay = INITIAL_RETRY;
                    continue;
                }
                Ok(Err(ReportErrorKind::Rejected)) => {
                    eprintln!(
                        "CRITICAL gateway direct usage rejected immutable batch: batch_id={batch_id} records={}",
                        batch.records.len()
                    );
                    buffer.metrics.rejected();
                    buffer.settle(batch.id, true);
                    delay = INITIAL_RETRY;
                    continue;
                }
                _ => {
                    buffer.metrics.retry();
                    let id = batch.id;
                    drop(batch);
                    buffer.settle(id, false);
                }
            }
            tokio::select! {
                _ = generations.changed() => {},
                _ = drain.wake.notified() => {},
                _ = sleep(delay) => {},
            }
            delay = (delay * 2).min(MAX_RETRY);
        } else {
            tokio::select! {
                _ = generations.changed() => {},
                _ = drain.wake.notified() => {},
                _ = buffer.wake.notified() => {},
            }
        }
    }
}

fn warn_drops(buffer: &DirectUsageBuffer, last: &mut Option<Instant>, reported: &mut u64) {
    let count = buffer.metrics.dropped_total();
    if count != *reported && last.is_none_or(|time| time.elapsed() >= Duration::from_secs(60)) {
        eprintln!(
            "WARNING gateway direct usage buffer dropped data: dropped_records={count} dropped_batches={}",
            buffer.metrics.dropped_batches_total()
        );
        *reported = count;
        *last = Some(Instant::now());
    }
}

struct ReporterLease(Arc<DirectUsageBuffer>);
impl Drop for ReporterLease {
    fn drop(&mut self) {
        let mut state = self
            .0
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for queued in &mut state.batches {
            queued.in_flight = false;
        }
        self.0.reporter_running.store(false, Ordering::Release);
    }
}
