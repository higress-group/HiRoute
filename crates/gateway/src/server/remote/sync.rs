//! Active configuration synchronization using the shared authenticated channel.

use std::sync::Arc;

use super::UsageService;
use crate::server::core_runtime::observation::wal::{Tier1Wal, reporter::ReportGeneration};
use async_trait::async_trait;
use hiroute_control_protocol::v1::{
    DeletionBarrier, DeletionCursor, DeletionPage, InstanceIdentity, RejectionReason,
    SyncConfigRequest, SyncConfigResponse,
};
use hiroute_domain::WorkspaceId;
use thiserror::Error;
use tokio::sync::watch;

use super::bundle::{BundleError, BundleInstaller};
use super::channel::{ManagementChannel, ManagementChannelError};

#[cfg(all(unix, debug_assertions, feature = "e2e-test-control"))]
#[path = "sync_metadata.rs"]
mod metadata;

#[derive(Debug, Error)]
#[error("local mirror clearing incomplete")]
pub struct MirrorClearError;

/// Clearing must fence outstanding mirror loads and writes as well as retained values.
/// Alignment remains false through every page, failed callback and retry.
#[async_trait]
pub trait LocalMirrorInvalidator: Send + Sync {
    fn set_aligned(&self, aligned: bool);
    async fn clear_all(&self, workspace_id: &str) -> Result<(), MirrorClearError>;
    async fn clear_sessions(&self, barriers: &[DeletionBarrier]) -> Result<(), MirrorClearError>;
}

#[derive(Debug, Error)]
pub enum SyncConfigError {
    #[error("invalid control-plane process identity")]
    Identity,
    #[error(transparent)]
    Channel(#[from] ManagementChannelError),
    #[error("management SyncConfig failed ({0})")]
    Rpc(tonic::Code),
    #[error("invalid management deletion page")]
    DeletionPage,
    #[error(transparent)]
    Mirror(#[from] MirrorClearError),
    #[error(transparent)]
    Bundle(#[from] BundleError),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SyncProgress {
    /// Fetch the next page immediately while local shared-state access stays fenced.
    pub has_more: bool,
}

pub struct SyncConfigClient {
    channel: ManagementChannel,
    installer: Arc<BundleInstaller>,
    workspace: WorkspaceId,
    identity: InstanceIdentity,
    mirrors: Arc<dyn LocalMirrorInvalidator>,
    received: Option<DeletionCursor>,
    cleared: Option<DeletionCursor>,
    pending: Option<DeletionPage>,
    aligning_reset: bool,
    last_progress: Option<SyncProgress>,
    report_generation: watch::Sender<Option<ReportGeneration>>,
}

impl SyncConfigClient {
    pub fn new(
        channel: ManagementChannel,
        installer: Arc<BundleInstaller>,
        workspace: WorkspaceId,
        mut identity: InstanceIdentity,
        mirrors: Arc<dyn LocalMirrorInvalidator>,
    ) -> Result<Self, SyncConfigError> {
        if WorkspaceId::parse(workspace.as_str()).is_err()
            || [
                &identity.namespace,
                &identity.service_account,
                &identity.pod_name,
                &identity.pod_uid,
            ]
            .into_iter()
            .any(|field| field.is_empty() || field.chars().any(char::is_control))
        {
            return Err(SyncConfigError::Identity);
        }
        identity.process_epoch = installer.process_epoch().to_owned();
        mirrors.set_aligned(false);
        Ok(Self {
            channel,
            installer,
            workspace,
            identity,
            mirrors,
            received: None,
            cleared: None,
            pending: None,
            aligning_reset: false,
            last_progress: None,
            report_generation: watch::Sender::new(None),
        })
    }

    pub(super) fn usage_service(&self, wal: Arc<Tier1Wal>) -> UsageService {
        UsageService {
            wal,
            channel: self.channel.clone(),
            identity: self.identity.clone(),
            generations: self.report_generation.subscribe(),
            drain: Arc::default(),
        }
    }

    /// Reports only the installer's committed in-memory version for this process.
    pub fn request(&self) -> SyncConfigRequest {
        let rejection = self.installer.rejected_version();
        SyncConfigRequest {
            instance: Some(self.identity.clone()),
            workspace_id: self.workspace.as_str().to_owned(),
            confirmed_version: self.installer.confirmed_version(),
            deletion_cursor: self.received.clone(),
            cleared_through: self.cleared.clone(),
            rejected_version: rejection.as_ref().map(|(version, _)| version.clone()),
            rejection_reason: rejection
                .map_or(RejectionReason::Unspecified, |(_, reason)| reason)
                .into(),
        }
    }

    /// One bounded RPC. Call again immediately when `has_more` is true.
    /// Busy mirror clearing withholds its ACK while configuration contact continues.
    pub async fn sync_once(&mut self) -> Result<SyncProgress, SyncConfigError> {
        self.last_progress = None;
        let _ = self.clear_pending().await;
        let request = self.request();
        #[cfg(all(unix, debug_assertions, feature = "e2e-test-control"))]
        let observation = metadata::Observation::start(&request);
        let (mut client, request) = match self.channel.prepare(request).await {
            Ok(prepared) => prepared,
            Err(error) => {
                #[cfg(all(unix, debug_assertions, feature = "e2e-test-control"))]
                if let Some(observation) = observation {
                    observation.fail("prepare_error", None);
                }
                self.mirrors.set_aligned(false);
                return Err(error.into());
            }
        };
        #[cfg(all(unix, debug_assertions, feature = "e2e-test-control"))]
        if let Some(observation) = observation.as_ref() {
            observation.dispatched();
        }
        let response = match client.sync_config(request).await {
            Ok(response) => response.into_inner(),
            Err(status) => {
                #[cfg(all(unix, debug_assertions, feature = "e2e-test-control"))]
                if let Some(observation) = observation {
                    observation.fail("rpc_error", Some(status.code()));
                }
                self.mirrors.set_aligned(false);
                return Err(SyncConfigError::Rpc(status.code()));
            }
        };
        #[cfg(all(unix, debug_assertions, feature = "e2e-test-control"))]
        if let Some(observation) = observation.as_ref() {
            observation.received(&response);
        }
        let result = self.accept_response(response).await;
        #[cfg(all(unix, debug_assertions, feature = "e2e-test-control"))]
        if let Some(observation) = observation {
            observation.applied(result.is_ok(), self.installer.confirmed_version().as_ref());
        }
        result
    }

    /// A received page can make progress while clearing is busy or a bundle is rejected.
    /// This resets before each RPC, so a failed RPC cannot cause an immediate retry loop.
    pub fn last_progress(&self) -> Option<SyncProgress> {
        self.last_progress
    }

    async fn accept_response(
        &mut self,
        response: SyncConfigResponse,
    ) -> Result<SyncProgress, SyncConfigError> {
        self.last_progress = None;
        let (Some(target), Some(page)) = (&response.target_version, &response.deletions) else {
            self.mirrors.set_aligned(false);
            return Err(SyncConfigError::DeletionPage);
        };
        let validated_page = validate_page(
            page,
            self.received.as_ref(),
            self.workspace.as_str(),
            &target.workspace_id,
            &target.control_epoch,
        );
        if let Err(error) = validated_page {
            self.mirrors.set_aligned(false);
            return Err(error);
        }
        if self.pending.is_some()
            || page.reset_required
            || !page.barriers.is_empty()
            || page.has_more
        {
            self.mirrors.set_aligned(false);
        }
        let accepted_epoch = self
            .installer
            .confirmed_version()
            .is_some_and(|version| version.control_epoch == target.control_epoch);
        // An unauthorized recovery or corrupt candidate cannot advance the ACK
        // into an epoch this process has never accepted. Within the accepted
        // epoch, deletion clearing remains independent of candidate validity.
        let installed = self.installer.apply_verified_response(&response);
        // Accounting follows the committed bundle, independently of mirror cleanup.
        // Notify only on scope changes: each notification cancels an in-flight report.
        if let Ok(version) = &installed {
            self.report_generation.send_if_modified(|scope| {
                if scope.as_ref().is_some_and(|current| {
                    current.control_epoch == version.control_epoch
                        && current.workspace_id == version.workspace_id
                }) {
                    return false;
                }
                *scope = Some(ReportGeneration {
                    workspace_id: version.workspace_id.clone(),
                    control_epoch: version.control_epoch.clone(),
                });
                true
            });
        }
        if !accepted_epoch {
            installed.as_ref().map_err(|error| *error)?;
            self.cleared = None;
        }
        self.aligning_reset |= page.reset_required;
        self.received = page.next.clone();
        self.retain_pending(page);
        let progress = SyncProgress {
            has_more: page.has_more,
        };
        self.last_progress = Some(progress);
        self.clear_pending().await?;
        // Only a fresh validated page can reopen access. A successful pre-RPC
        // retry may advance the ACK while the management connection is still down.
        self.mirrors.set_aligned(!page.has_more);
        installed?;
        Ok(progress)
    }

    fn retain_pending(&mut self, page: &DeletionPage) {
        if let Some(pending) = &mut self.pending {
            // One real full clear covers every outstanding barrier without retaining
            // an unbounded backlog while an old request still owns mirror access.
            if page.reset_required || !page.barriers.is_empty() {
                pending.reset_required = true;
                pending.barriers.clear();
            }
            pending.next = page.next.clone();
            pending.has_more = page.has_more;
        } else {
            self.pending = Some(page.clone());
        }
    }

    async fn clear_pending(&mut self) -> Result<(), MirrorClearError> {
        let Some(page) = &self.pending else {
            return Ok(());
        };
        if page.reset_required {
            self.mirrors.clear_all(self.workspace.as_str()).await?;
        } else if !page.barriers.is_empty() {
            self.mirrors.clear_sessions(&page.barriers).await?;
        }
        // A reset can span multiple pages. Its read cursor advances through
        // them, but the reset watermark is confirmed only after full alignment.
        if !self.aligning_reset || !page.has_more {
            self.cleared = page.next.clone();
            self.aligning_reset = false;
        }
        self.pending = None;
        Ok(())
    }
}

fn validate_page(
    page: &DeletionPage,
    requested: Option<&DeletionCursor>,
    workspace: &str,
    target_workspace: &str,
    target_epoch: &str,
) -> Result<(), SyncConfigError> {
    let invalid = || SyncConfigError::DeletionPage;
    let next = page.next.as_ref().ok_or_else(invalid)?;
    let cold_anchor = requested.is_none()
        && page
            .after
            .as_ref()
            .is_some_and(|after| after.control_epoch == target_epoch && after.sequence == 0);
    if target_workspace != workspace
        || target_epoch.is_empty()
        || next.control_epoch != target_epoch
        || (page.after.as_ref() != requested && !cold_anchor)
        || requested.is_some_and(|cursor| {
            cursor.control_epoch == target_epoch && next.sequence < cursor.sequence
        })
    {
        return Err(invalid());
    }
    let mut sequence = requested.map_or(0, |cursor| cursor.sequence);
    if !page.reset_required && requested.is_some_and(|cursor| cursor.control_epoch != target_epoch)
    {
        return Err(invalid());
    }
    if page.reset_required {
        sequence = 0;
    }
    for barrier in &page.barriers {
        if barrier.workspace_id != workspace
            || barrier.session_id.is_empty()
            || barrier.session_generation == 0
            || barrier.operation_id.is_empty()
            || barrier.sequence <= sequence
            || barrier.sequence > next.sequence
            || (!page.reset_required && sequence.checked_add(1) != Some(barrier.sequence))
        {
            return Err(invalid());
        }
        sequence = barrier.sequence;
    }
    let previous_sequence = requested
        .filter(|cursor| cursor.control_epoch == target_epoch)
        .map_or(0, |cursor| cursor.sequence);
    if (!page.reset_required && sequence != next.sequence)
        || (page.has_more && next.sequence == previous_sequence)
    {
        return Err(invalid());
    }
    Ok(())
}

#[cfg(test)]
mod tests;
