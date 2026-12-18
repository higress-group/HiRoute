//! Loss evidence uses an independent authenticated receipt and never reclaims WAL rows.
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound::{Excluded, Unbounded};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use hiroute_control_protocol::loss::v1::{ReportLossEvidenceRequest, ReportLossEvidenceResponse};
use hiroute_control_protocol::v1::InstanceIdentity;
use tokio::sync::watch;
use tokio::time::Instant;

use super::reporter::{ReportGeneration, ReportUnavailable};
use super::{ProducerRegistration, Tier1Wal, WalError, WalRecord, invalid};

const RETRY_INTERVAL: Duration = Duration::from_secs(5);
const RPC_TIMEOUT: Duration = Duration::from_secs(30);
const DECLARATIONS_PER_BATCH: usize = 32;

#[async_trait]
pub trait LossReportPort: Send + Sync {
    async fn report_loss_evidence(
        &self,
        request: ReportLossEvidenceRequest,
    ) -> Result<ReportLossEvidenceResponse, ReportUnavailable>;
}

/// The destination scope challenges management's original producer/PVC binding.
/// Management alone authorizes the original evidence generation. A refusal
/// preserves the evidence and is retried so trusted assignments can be repaired.
pub async fn run_loss_reporter(
    wal: Arc<Tier1Wal>,
    instance: InstanceIdentity,
    mut generations: watch::Receiver<Option<ReportGeneration>>,
    port: Arc<dyn LossReportPort>,
) -> Result<(), WalError> {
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
    let lease = wal
        .loss_reporter_lock
        .clone()
        .try_lock_owned()
        .map_err(|_| WalError::Io(std::io::Error::other("WAL loss reporter already running")))?;
    let lease = Arc::new(lease);
    while generations.has_changed().is_ok() {
        let scope = generations.borrow_and_update().clone();
        if let Some(scope) = scope {
            if scope.workspace_id.is_empty() || scope.control_epoch.is_empty() {
                return Err(invalid());
            }
            wal.requeue_confirmed_losses()?;
            report_generation(
                &wal,
                &instance,
                &scope,
                &mut generations,
                port.as_ref(),
                &lease,
            )
            .await?;
        } else if generations.changed().await.is_err() {
            break;
        }
    }
    Ok(())
}

type DiscoveredRegistration = (String, ProducerRegistration, Vec<u8>);

struct Cohort {
    registration: ProducerRegistration,
    original: Vec<u8>,
    pending: bool,
    retry_at: Instant,
}

async fn report_generation(
    wal: &Arc<Tier1Wal>,
    instance: &InstanceIdentity,
    scope: &ReportGeneration,
    generations: &mut watch::Receiver<Option<ReportGeneration>>,
    port: &dyn LossReportPort,
    lease: &Arc<tokio::sync::OwnedMutexGuard<()>>,
) -> Result<(), WalError> {
    let mut cohorts = BTreeMap::<String, Cohort>::new();
    let mut after_segment: Option<u64> = None;
    let mut retry_segments = BTreeMap::<PathBuf, Instant>::new();
    let mut retry_losses = BTreeMap::<String, Instant>::new();
    while matches!(generations.has_changed(), Ok(false)) {
        // Enable before discovery to retain a publication racing with this pass.
        let wake = wal.loss_wake.notified();
        tokio::pin!(wake);
        wake.as_mut().enable();
        let owner = wal.clone();
        let known = cohorts.keys().cloned().collect::<BTreeSet<_>>();
        let held = lease.clone();
        let discovery = tokio::task::spawn_blocking(move || {
            let _held = held;
            owner.discover_losses(&known, after_segment)
        })
        .await
        .map_err(std::io::Error::other)?;
        let Ok((registrations, segments)) = discovery else {
            // A transient read or publication race must not terminate delivery.
            tokio::select! {
                _ = generations.changed() => return Ok(()),
                _ = tokio::time::sleep(RETRY_INTERVAL) => {},
            }
            continue;
        };
        for (name, registration, original) in registrations {
            cohorts.insert(
                name,
                Cohort {
                    registration,
                    original,
                    pending: true,
                    retry_at: Instant::now(),
                },
            );
        }
        for cohort in cohorts
            .values_mut()
            .filter(|cohort| cohort.pending && cohort.retry_at <= Instant::now())
        {
            let request = loss_request(instance, scope, &cohort.original, Vec::new())?;
            let Some(accepted) = submit(wal, generations, port, request).await? else {
                return Ok(());
            };
            cohort.pending = !accepted;
            cohort.retry_at = Instant::now() + RETRY_INTERVAL;
        }
        let mut paths = segments;
        let ready = retry_segments
            .iter()
            .filter(|(_, retry_at)| **retry_at <= Instant::now())
            .map(|(path, _)| path.clone())
            .collect::<Vec<_>>();
        for path in ready {
            retry_segments.remove(&path);
            paths.push(path);
        }
        paths.sort();
        paths.dedup();
        for path in paths {
            let ordinal = super::segment_name(&path).ok_or_else(invalid)?.0;
            after_segment = Some(after_segment.map_or(ordinal, |previous| previous.max(ordinal)));
            let owner = wal.clone();
            let source = path.clone();
            let held = lease.clone();
            let records = tokio::task::spawn_blocking(move || {
                let _held = held;
                let segment = match owner.read_segment(&source) {
                    Ok(segment) => segment,
                    Err(_) if !source.try_exists()? => return Ok(Vec::new()),
                    Err(error) => return Err(error),
                };
                Ok::<_, WalError>(
                    segment
                        .records
                        .into_iter()
                        .filter(|record| record.gap)
                        .collect::<Vec<_>>(),
                )
            })
            .await
            .map_err(std::io::Error::other)?;
            let records = match records {
                Ok(records) => records,
                Err(WalError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                    continue;
                }
                Err(_) => {
                    retry_segments.insert(path, Instant::now() + RETRY_INTERVAL);
                    continue;
                }
            };
            let Some(accepted) =
                submit_records(wal, instance, scope, &cohorts, generations, port, &records).await?
            else {
                return Ok(());
            };
            if !accepted {
                retry_segments.insert(path, Instant::now() + RETRY_INTERVAL);
            }
        }
        // Volatile failures are visited in bounded chunks. New entries sorting
        // before this cursor remain queued for the next publication/retry pass.
        let mut after_loss: Option<String> = None;
        loop {
            let records = wal.failed_loss_chunk(after_loss.as_deref())?;
            let Some((last, _)) = records.last() else {
                break;
            };
            after_loss = Some(last.clone());
            let records = records
                .into_iter()
                .filter(|(digest, _)| {
                    retry_losses
                        .get(digest)
                        .is_none_or(|retry_at| *retry_at <= Instant::now())
                })
                .collect::<Vec<_>>();
            if records.is_empty() {
                continue;
            }
            let digests = records
                .iter()
                .map(|(digest, _)| digest.clone())
                .collect::<Vec<_>>();
            let records = records
                .into_iter()
                .map(|(_, record)| record)
                .collect::<Vec<_>>();
            let Some(accepted) =
                submit_records(wal, instance, scope, &cohorts, generations, port, &records).await?
            else {
                return Ok(());
            };
            for digest in digests {
                if accepted {
                    retry_losses.remove(&digest);
                } else {
                    retry_losses.insert(digest, Instant::now() + RETRY_INTERVAL);
                }
            }
        }
        {
            let pending = wal.failed_losses.lock().map_err(|_| invalid())?;
            retry_losses.retain(|digest, _| pending.contains_key(digest));
        }
        let next_retry = cohorts
            .values()
            .filter(|cohort| cohort.pending)
            .map(|cohort| cohort.retry_at)
            .chain(retry_segments.values().copied())
            .chain(retry_losses.values().copied())
            .min();
        let retry_at = next_retry.unwrap_or_else(|| Instant::now() + RETRY_INTERVAL);
        tokio::select! {
            _ = generations.changed() => return Ok(()),
            _ = &mut wake => {},
            _ = tokio::time::sleep_until(retry_at), if next_retry.is_some() => {},
        }
    }
    Ok(())
}

async fn submit_records(
    wal: &Tier1Wal,
    instance: &InstanceIdentity,
    scope: &ReportGeneration,
    cohorts: &BTreeMap<String, Cohort>,
    generations: &mut watch::Receiver<Option<ReportGeneration>>,
    port: &dyn LossReportPort,
    records: &[WalRecord],
) -> Result<Option<bool>, WalError> {
    let mut accepted = true;
    let mut matched = BTreeSet::new();
    for cohort in cohorts.values() {
        let declarations = records
            .iter()
            .enumerate()
            .filter(|(_, record)| cohort.registration.identities.contains(&record.identity))
            .map(|(index, record)| {
                matched.insert(index);
                serde_json::to_vec(record).map_err(|_| invalid())
            })
            .collect::<Result<Vec<_>, _>>()?;
        for declarations in declarations.chunks(DECLARATIONS_PER_BATCH) {
            let request = loss_request(instance, scope, &cohort.original, declarations.to_vec())?;
            let Some(committed) = submit(wal, generations, port, request).await? else {
                return Ok(None);
            };
            accepted &= committed;
        }
    }
    Ok(Some(accepted && matched.len() == records.len()))
}

async fn submit(
    wal: &Tier1Wal,
    generations: &mut watch::Receiver<Option<ReportGeneration>>,
    port: &dyn LossReportPort,
    request: ReportLossEvidenceRequest,
) -> Result<Option<bool>, WalError> {
    if !matches!(generations.has_changed(), Ok(false)) {
        return Ok(None);
    }
    let response = tokio::select! {
        biased;
        _ = generations.changed() => return Ok(None),
        response = tokio::time::timeout(RPC_TIMEOUT, port.report_loss_evidence(request.clone())) => response,
    };
    let accepted = match response {
        Ok(Ok(response)) if matches!(generations.has_changed(), Ok(false)) => wal
            .confirm_loss_receipt(
                &request.batch_id,
                &request.control_epoch,
                &request.declarations,
                &response,
            )?,
        _ => false,
    };
    Ok(Some(accepted))
}

impl Tier1Wal {
    /// Failed heartbeat writes still carry an exact producer declaration while
    /// this process survives. Each original remains until management commits it.
    pub(super) fn remember_failed_losses(&self, records: &[WalRecord]) -> Result<(), WalError> {
        let confirmed = self.confirmed_losses.lock().map_err(|_| invalid())?;
        let mut pending = self.failed_losses.lock().map_err(|_| invalid())?;
        let mut changed = false;
        for record in records.iter().filter(|record| record.gap) {
            let bytes = serde_json::to_vec(record).map_err(|_| invalid())?;
            let digest = super::model::digest(&bytes);
            if confirmed.contains_key(&digest) {
                continue;
            }
            if let std::collections::btree_map::Entry::Vacant(entry) = pending.entry(digest) {
                entry.insert(record.clone());
                changed = true;
            }
        }
        if changed {
            self.loss_wake.notify_one();
        }
        Ok(())
    }

    /// Snapshot exact volatile declarations without changing delivery state.
    pub fn pending_loss_declarations(&self) -> Result<Vec<WalRecord>, WalError> {
        Ok(self
            .failed_losses
            .lock()
            .map_err(|_| invalid())?
            .values()
            .cloned()
            .collect())
    }

    fn failed_loss_chunk(&self, after: Option<&str>) -> Result<Vec<(String, WalRecord)>, WalError> {
        let pending = self.failed_losses.lock().map_err(|_| invalid())?;
        let lower = after.map_or(Unbounded, |after| Excluded(after.to_owned()));
        Ok(pending
            .range((lower, Unbounded))
            .take(DECLARATIONS_PER_BATCH)
            .map(|(digest, record)| (digest.clone(), record.clone()))
            .collect())
    }

    fn confirm_loss_receipt(
        &self,
        batch_id: &str,
        epoch: &str,
        declarations: &[Vec<u8>],
        response: &ReportLossEvidenceResponse,
    ) -> Result<bool, WalError> {
        if response.batch_id != batch_id || response.control_epoch != epoch {
            return Ok(false);
        }
        self.confirm_buffered_losses(declarations)?;
        Ok(true)
    }

    fn confirm_buffered_losses(&self, declarations: &[Vec<u8>]) -> Result<(), WalError> {
        let originals = declarations
            .iter()
            .map(|bytes| {
                let record: WalRecord = serde_json::from_slice(bytes).map_err(|_| invalid())?;
                Ok((super::model::digest(bytes), record))
            })
            .collect::<Result<Vec<_>, WalError>>()?;
        let mut confirmed = self.confirmed_losses.lock().map_err(|_| invalid())?;
        let mut pending = self.failed_losses.lock().map_err(|_| invalid())?;
        for (digest, record) in originals {
            pending.remove(&digest);
            // Receipts acknowledge each declaration, including multiple ranges
            // from one producer. A later epoch needs every original again.
            confirmed.insert(digest, record);
        }
        Ok(())
    }

    fn requeue_confirmed_losses(&self) -> Result<(), WalError> {
        let mut confirmed = self.confirmed_losses.lock().map_err(|_| invalid())?;
        let mut pending = self.failed_losses.lock().map_err(|_| invalid())?;
        pending.append(&mut confirmed);
        Ok(())
    }

    fn discover_losses(
        &self,
        known: &BTreeSet<String>,
        after: Option<u64>,
    ) -> Result<(Vec<DiscoveredRegistration>, Vec<PathBuf>), WalError> {
        self.check_root()?;
        let mut registrations = Vec::new();
        let mut segments = Vec::new();
        for path in super::entries(&self.root)? {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(invalid)?;
            if name.starts_with("producer-") && !known.contains(name) {
                let (registration, original) = self.read_producer_registration(&path)?;
                registrations.push((name.to_owned(), registration, original));
            } else if super::segment_name(&path)
                .is_some_and(|(ordinal, _)| after.is_none_or(|after| ordinal > after))
            {
                segments.push(path);
            }
        }
        self.check_root()?;
        Ok((registrations, segments))
    }
}

fn loss_request(
    instance: &InstanceIdentity,
    scope: &ReportGeneration,
    registration: &[u8],
    declarations: Vec<Vec<u8>>,
) -> Result<ReportLossEvidenceRequest, WalError> {
    let identity = serde_json::to_vec(&(
        &scope.workspace_id,
        &scope.control_epoch,
        &registration,
        &declarations,
    ))
    .map_err(|_| invalid())?;
    Ok(ReportLossEvidenceRequest {
        instance: Some(instance.clone()),
        workspace_id: scope.workspace_id.clone(),
        control_epoch: scope.control_epoch.clone(),
        batch_id: super::model::digest(&identity),
        registration: registration.to_vec(),
        declarations,
    })
}

#[cfg(test)]
#[path = "loss/tests.rs"]
mod tests;
