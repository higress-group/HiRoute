//! Background delivery over an injected, authenticated workload connection.
#[path = "reporter/batch.rs"]
mod batch;
#[path = "reporter/drain.rs"]
mod drain;
pub(crate) use drain::ReporterDrain;

use super::storage::PendingSegment;
use super::{Tier1Wal, WalError, invalid};
use async_trait::async_trait;
use hiroute_control_protocol::v1::{
    InstanceIdentity, ReportUsageBatchRequest, ReportUsageBatchResponse,
};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{OwnedMutexGuard, watch};
use tokio::time::{sleep, timeout};

const INITIAL_RETRY: Duration = Duration::from_millis(250);
const MAX_RETRY: Duration = Duration::from_secs(5);
const RPC_TIMEOUT: Duration = Duration::from_secs(30);

/// Accounting scope confirmed by the control-plane session. It grants no authority
/// to change the bundle identity stored alongside a request.
#[derive(Clone, PartialEq, Eq)]
pub struct ReportGeneration {
    pub workspace_id: String,
    pub control_epoch: String,
}

#[derive(Debug, thiserror::Error)]
#[error("no durable usage report receipt")]
pub struct ReportUnavailable;

/// The workload client supplies authentication and connection reuse/reconnect.
/// Dropping an in-flight future (deadline, shutdown or recovery) can leave a
/// committed transaction without a reply. The next call preserves the WAL IDs.
#[async_trait]
pub trait UsageReportPort: Send + Sync {
    async fn report_usage_batch(
        &self,
        request: ReportUsageBatchRequest,
    ) -> Result<ReportUsageBatchResponse, ReportUnavailable>;
}

/// Run once per open WAL as an independent Tokio task. Supply None before the
/// first authenticated full sync, publish a new scope at recovery, and drop the
/// last watch sender to stop. Ordinary append wakes the worker after local fsync.
/// A storage integrity error stops the worker and preserves the affected files.
pub async fn run_reporter(
    wal: Arc<Tier1Wal>,
    instance: InstanceIdentity,
    generations: watch::Receiver<Option<ReportGeneration>>,
    port: Arc<dyn UsageReportPort>,
) -> Result<(), WalError> {
    run_reporter_with_drain(wal, instance, generations, port, Arc::default()).await
}

/// The listener's ordered drain wakes retry sleeps without replacing an
/// outstanding RPC or granting any additional acknowledgement authority.
pub(crate) async fn run_reporter_with_drain(
    wal: Arc<Tier1Wal>,
    instance: InstanceIdentity,
    mut generations: watch::Receiver<Option<ReportGeneration>>,
    port: Arc<dyn UsageReportPort>,
    drain: Arc<ReporterDrain>,
) -> Result<(), WalError> {
    let lock = wal
        .reporter_lock
        .clone()
        .try_lock_owned()
        .map_err(|_| WalError::Io(std::io::Error::other("WAL reporter already running")))?;
    if [
        &instance.namespace,
        &instance.service_account,
        &instance.pod_name,
        &instance.pod_uid,
        &instance.process_epoch,
    ]
    .iter()
    .any(|field| field.is_empty())
    {
        return Err(invalid());
    }
    let wal = Arc::new(ReporterWal { wal, _lock: lock });
    while generations.has_changed().is_ok() {
        let scope = generations.borrow_and_update().clone();
        if let Some(scope) = scope {
            if scope.workspace_id.is_empty() || scope.control_epoch.is_empty() {
                return Err(invalid());
            }
            report_generation(
                &wal,
                &instance,
                &scope,
                &mut generations,
                port.as_ref(),
                &drain,
            )
            .await?;
        } else {
            if let Some(reply) = drain.take() {
                let empty = wal.on_disk(Tier1Wal::pending_segments).await?.is_empty();
                let _ = reply.send(empty);
            }
            tokio::select! {
                changed = generations.changed() => if changed.is_err() { break; },
                _ = drain.wake.notified() => {}
            }
        }
    }
    Ok(())
}

async fn report_generation(
    wal: &Arc<ReporterWal>,
    instance: &InstanceIdentity,
    scope: &ReportGeneration,
    generations: &mut watch::Receiver<Option<ReportGeneration>>,
    port: &dyn UsageReportPort,
    drain: &ReporterDrain,
) -> Result<(), WalError> {
    let mut quarantined = HashSet::new();
    let mut delay = INITIAL_RETRY;
    while matches!(generations.has_changed(), Ok(false)) {
        let final_pass = drain.take();
        let paths = wal.on_disk(Tier1Wal::pending_segments).await?;
        let mut retry = false;
        let mut retained = false;
        for path in paths {
            if !matches!(generations.has_changed(), Ok(false)) {
                return Ok(());
            }
            if quarantined.contains(&path) {
                retained = true;
                continue;
            }
            let source = path.clone();
            let scope_for_read = scope.clone();
            let identity = instance.clone();
            let (segment, batch) = wal
                .on_disk(move |reader| {
                    let segment = reader.read_segment(&source)?;
                    if segment.acknowledged.len() == segment.records.len() {
                        reader.acknowledge_segment(&segment, &Default::default())?;
                    }
                    let batch = batch::prepare(&source, &segment, &identity, &scope_for_read)?;
                    Ok((segment, batch))
                })
                .await?;
            let Some((request, submission)) = batch else {
                if segment.acknowledged.len() < segment.records.len() {
                    quarantined.insert(path);
                    retained = true;
                }
                continue;
            };
            let receipt = tokio::select! {
                biased;
                _ = generations.changed() => return Ok(()),
                result = timeout(RPC_TIMEOUT, port.report_usage_batch(request)) => result,
            };
            let timed_out = receipt.is_err();
            let Ok(Ok(receipt)) = receipt else {
                wal.wal.metrics.failed_report(timed_out);
                // A persistently refused segment must not prevent independent streams
                // from reporting. Bound retries even under continuous WAL appends.
                if final_pass.is_none() && !drain.pending() {
                    tokio::select! {
                        _ = generations.changed() => return Ok(()),
                        _ = drain.wake.notified() => {}
                        _ = sleep(delay) => {}
                    }
                }
                delay = (delay * 2).min(MAX_RETRY);
                retry = true;
                retained = true;
                continue;
            };
            let scope = scope.clone();
            let observed = generations.clone();
            let already_acked = segment.acknowledged.len();
            let total = segment.records.len();
            let count = wal
                .on_disk(move |writer| {
                    if !matches!(observed.has_changed(), Ok(false)) {
                        return Ok(0);
                    }
                    submission.acknowledge(writer, &segment, &scope, receipt)
                })
                .await?;
            retry |= already_acked + count < total;
            retained |= already_acked + count < total;
            delay = INITIAL_RETRY;
        }
        if let Some(reply) = final_pass {
            let _ = reply.send(!retained);
        }
        if drain.pending() {
            continue;
        }
        if retry {
            tokio::select! {
                _ = generations.changed() => return Ok(()),
                _ = drain.wake.notified() => {}
                _ = sleep(delay) => {}
            }
        } else {
            tokio::select! {
                _ = generations.changed() => return Ok(()),
                _ = drain.wake.notified() => {}
                _ = wal.wal.reporter_wake.notified() => {}
            }
        }
    }
    Ok(())
}

// A blocking filesystem operation finishes even if its Tokio caller is aborted.
// Keep the single-reporter lease until its last outstanding operation returns.
struct ReporterWal {
    wal: Arc<Tier1Wal>,
    _lock: OwnedMutexGuard<()>,
}

impl ReporterWal {
    async fn on_disk<T: Send + 'static>(
        self: &Arc<Self>,
        operation: impl FnOnce(&Tier1Wal) -> Result<T, WalError> + Send + 'static,
    ) -> Result<T, WalError> {
        let owner = Arc::clone(self);
        tokio::task::spawn_blocking(move || operation(&owner.wal))
            .await
            .map_err(std::io::Error::other)?
    }
}

#[cfg(test)]
#[path = "reporter/tests.rs"]
mod tests;
