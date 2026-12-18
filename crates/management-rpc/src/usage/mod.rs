//! Management-side handlers for authenticated Tier 1 usage and loss evidence.
mod authority;
#[cfg(all(unix, debug_assertions))]
mod metadata;
pub mod registration;

pub use authority::{InvalidAssignment, UsageAuthority, WalClaim, WalProducer};
use std::{
    future::Future,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use hiroute_control_protocol::loss::v1::{ReportLossEvidenceRequest, ReportLossEvidenceResponse};
use hiroute_control_protocol::v1::{
    ReportUsageBatchRequest, ReportUsageBatchResponse, SyncConfigRequest, SyncConfigResponse,
};
use hiroute_management_storage::{
    PgPool,
    tier1::{ReportError, loss::StorageLossError},
};
use tokio::sync::RwLock;
use tonic::Status;

use crate::{ManagementHandlers, WorkloadIdentity};

// Keep fingerprints comparable to the WAL filename or producer epoch without
// printing caller-supplied text. Only hash a request after the rate limit.
#[derive(Clone, Copy)]
enum DeniedReport<'a> {
    Usage(&'a ReportUsageBatchRequest),
    Loss(&'a ReportLossEvidenceRequest),
}

impl DeniedReport<'_> {
    fn diagnostic(self) -> String {
        let (rpc, field, bytes) = match self {
            Self::Usage(batch) => (
                "ReportUsageBatch",
                "first_producer_epoch_sha256",
                batch
                    .records
                    .first()
                    .map(|record| record.producer_epoch.as_bytes()),
            ),
            Self::Loss(loss) => (
                "ReportLossEvidence",
                "registration_sha256",
                Some(loss.registration.as_slice()),
            ),
        };
        let Some(bytes) = bytes.filter(|value| !value.is_empty()) else {
            return format!("rpc={rpc}");
        };
        let digest = hiroute_domain::CanonicalDigest::of_bytes(bytes);
        format!("rpc={rpc} {field}={}", &digest.as_str()[7..19])
    }
}

/// One management accounting generation. All handler clones share its admission fence.
#[derive(Clone)]
pub struct UsageReceiver {
    pool: PgPool,
    authority: Arc<RwLock<Option<UsageAuthority>>>,
    terminal_fence: Arc<AtomicBool>,
    scope: Arc<(String, String)>,
    last_denial: Arc<Mutex<Option<Instant>>>,
    management_epoch_fence: bool,
}

impl UsageReceiver {
    pub fn new(pool: PgPool, authority: UsageAuthority) -> Self {
        let scope = Arc::new((authority.workspace.clone(), authority.control_epoch.clone()));
        Self {
            pool,
            authority: Arc::new(RwLock::new(Some(authority))),
            terminal_fence: Arc::default(),
            scope,
            last_denial: Arc::default(),
            management_epoch_fence: false,
        }
    }

    /// Use the composed management database's durable recovery admission fence.
    pub fn with_management_epoch_fence(mut self) -> Self {
        self.management_epoch_fence = true;
        self
    }

    /// Pair accounting with the management process's SyncConfig handler for `serve`.
    pub fn with_sync_config<S, F>(self, sync: S) -> impl ManagementHandlers
    where
        S: Fn(WorkloadIdentity, SyncConfigRequest) -> F + Send + Sync + 'static,
        F: Future<Output = Result<SyncConfigResponse, Status>> + Send,
    {
        UsageHandlers { usage: self, sync }
    }

    /// Withdraw this generation on every local handler before PVC reassignment or
    /// database recovery. The recovery owner must also fence every other writer.
    pub async fn fence(&self) {
        let mut authority = self.authority.write().await;
        self.terminal_fence.store(true, Ordering::Relaxed);
        *authority = None;
    }

    /// Replace a verified management snapshot after draining its admitted writes.
    /// An invalid projection temporarily has no authority. A terminal fence cannot reopen.
    pub async fn refresh_authority(&self, next: Option<UsageAuthority>) {
        let mut authority = self.authority.write().await;
        if !self.terminal_fence.load(Ordering::Relaxed) {
            *authority = next.filter(|next| {
                next.workspace == self.scope.0 && next.control_epoch == self.scope.1
            });
        }
    }

    fn log_denial(&self, stage: &str, status: &Status, report: DeniedReport<'_>) {
        if self.management_epoch_fence
            && matches!(
                status.code(),
                tonic::Code::PermissionDenied | tonic::Code::FailedPrecondition
            )
            && let Ok(mut last) = self.last_denial.lock()
            && last.is_none_or(|time| time.elapsed() >= Duration::from_secs(60))
        {
            *last = Some(Instant::now());
            eprintln!(
                "management WAL report refused stage={stage} code={:?} {}",
                status.code(),
                report.diagnostic()
            );
        }
    }

    /// Optional bodies retain this same ownership fence until their commit.
    pub(crate) async fn wire_capture_authority(
        &self,
    ) -> tokio::sync::RwLockReadGuard<'_, Option<UsageAuthority>> {
        self.authority.read().await
    }

    /// Called by ManagementHandlers::report_usage_batch with the T09 reviewed caller.
    pub async fn report_usage_batch(
        &self,
        caller: WorkloadIdentity,
        request: ReportUsageBatchRequest,
    ) -> Result<ReportUsageBatchResponse, Status> {
        // Hold admission through the commit. A queued local fence waits for admitted
        // handlers and prevents later readers from entering with stale authority.
        let guard = self.authority.read().await;
        let authority = guard
            .as_ref()
            .ok_or_else(authority::quarantined)
            .inspect_err(|status| {
                self.log_denial("projection", status, DeniedReport::Usage(&request))
            })?;
        authority
            .authorize(&caller, &request)
            .inspect_err(|status| {
                self.log_denial("assignment", status, DeniedReport::Usage(&request))
            })?;
        #[cfg(all(unix, debug_assertions))]
        let observation = metadata::Observation::admitted(&caller, &request);
        let result = if authority.session_bound() {
            self.pool
                .commit_session_bound_tier1_batch(
                    &authority.workspace,
                    &authority.control_epoch,
                    &request,
                )
                .await
        } else if self.management_epoch_fence {
            self.pool
                .commit_managed_tier1_batch(
                    &authority.workspace,
                    &authority.control_epoch,
                    &request,
                )
                .await
        } else {
            self.pool
                .commit_tier1_batch(&authority.workspace, &authority.control_epoch, &request)
                .await
        }
        .map_err(report_status)
        .inspect_err(|status| self.log_denial("commit", status, DeniedReport::Usage(&request)));
        #[cfg(all(unix, debug_assertions))]
        if let Some(observation) = observation {
            observation.finish(&result);
        }
        result
    }

    /// Preserve the original producer evidence under management-confirmed PVC and
    /// epoch ownership. The shared fence is held until the evidence commit completes.
    pub async fn report_loss_evidence(
        &self,
        caller: WorkloadIdentity,
        request: ReportLossEvidenceRequest,
    ) -> Result<ReportLossEvidenceResponse, Status> {
        let guard = self.authority.read().await;
        let authority = guard
            .as_ref()
            .ok_or_else(authority::quarantined)
            .inspect_err(|status| {
                self.log_denial("projection", status, DeniedReport::Loss(&request))
            })?;
        let scope = authority
            .authorize_loss(&caller, &request)
            .inspect_err(|status| {
                self.log_denial("assignment", status, DeniedReport::Loss(&request))
            })?;
        if authority.session_bound() || self.management_epoch_fence {
            let instance = request
                .instance
                .as_ref()
                .ok_or_else(authority::quarantined)?;
            if authority.session_bound() {
                self.pool
                    .commit_session_bound_tier1_loss(
                        &scope,
                        &request.registration,
                        &request.declarations,
                        instance,
                    )
                    .await
            } else {
                self.pool
                    .commit_managed_tier1_loss(
                        &scope,
                        &request.registration,
                        &request.declarations,
                        instance,
                    )
                    .await
            }
        } else {
            self.pool
                .commit_tier1_loss(&scope, &request.registration, &request.declarations)
                .await
        }
        .map_err(loss_status)
        .inspect_err(|status| self.log_denial("commit", status, DeniedReport::Loss(&request)))?;
        Ok(ReportLossEvidenceResponse {
            control_epoch: authority.control_epoch.clone(),
            batch_id: request.batch_id,
        })
    }
}

struct UsageHandlers<S> {
    usage: UsageReceiver,
    sync: S,
}

#[tonic::async_trait]
impl<S, F> ManagementHandlers for UsageHandlers<S>
where
    S: Fn(WorkloadIdentity, SyncConfigRequest) -> F + Send + Sync + 'static,
    F: Future<Output = Result<SyncConfigResponse, Status>> + Send,
{
    async fn sync_config(
        &self,
        caller: WorkloadIdentity,
        request: SyncConfigRequest,
    ) -> Result<SyncConfigResponse, Status> {
        (self.sync)(caller, request).await
    }

    async fn report_usage_batch(
        &self,
        caller: WorkloadIdentity,
        request: ReportUsageBatchRequest,
    ) -> Result<ReportUsageBatchResponse, Status> {
        self.usage.report_usage_batch(caller, request).await
    }
}

#[tonic::async_trait]
impl crate::loss::LossHandlers for UsageReceiver {
    async fn report_loss_evidence(
        &self,
        caller: WorkloadIdentity,
        request: ReportLossEvidenceRequest,
    ) -> Result<ReportLossEvidenceResponse, Status> {
        UsageReceiver::report_loss_evidence(self, caller, request).await
    }
}

fn loss_status(error: StorageLossError) -> Status {
    use hiroute_management_storage::tier1::loss::LossError;
    match error {
        StorageLossError::WrongScope => authority::quarantined(),
        StorageLossError::Conflict | StorageLossError::Evidence(LossError::Conflict) => {
            Status::data_loss("conflicting durable Tier 1 loss evidence")
        }
        StorageLossError::Evidence(_) => Status::invalid_argument("invalid Tier 1 loss evidence"),
        StorageLossError::Storage(_) => Status::unavailable("Tier 1 loss commit unconfirmed"),
    }
}

fn report_status(error: ReportError) -> Status {
    match error {
        ReportError::InvalidRecord => Status::invalid_argument("invalid Tier 1 report"),
        ReportError::WrongScope => authority::quarantined(),
        ReportError::DataLoss => Status::data_loss("conflicting durable Tier 1 event"),
        ReportError::Storage(_) => Status::unavailable("Tier 1 commit unconfirmed"),
    }
}

#[cfg(test)]
mod tests;
