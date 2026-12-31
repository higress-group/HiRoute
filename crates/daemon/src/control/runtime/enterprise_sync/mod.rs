//! Complete, version-bound enterprise snapshots through the existing T05/T09 RPC.
mod assembler;
mod credentials;
mod inputs;
mod refresh;

use hiroute_control_protocol::v1::{self, SyncConfigRequest, SyncConfigResponse};
use hiroute_domain::{PortError, PortErrorCode, PortResult, WorkspaceId};
use hiroute_gateway::server::remote::bundle::{BundleClock, SystemBundleClock};
use hiroute_integrations::TrustedReleaseCatalog;
use hiroute_management_rpc::WorkloadIdentity;
use hiroute_management_storage::{
    repository::PgControlRepository,
    snapshot::{
        BundleRefreshPolicy, FrozenGatewayBundle, PgGatewaySnapshots, SnapshotProtectionKey,
        SnapshotStamp,
    },
};
use serde::Deserialize;
use std::collections::HashSet;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::time::Instant;
use tonic::Status;

/// Explicit deployment policy; T65 owns production calibration, not hidden defaults.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewaySyncPolicy {
    pub manifest_ttl_ms: u64,
    pub credential_ttl_ms: u64,
    pub hmac_ttl_ms: u64,
    pub refresh_ahead_ms: u64,
    pub issuance_skew_ms: u64,
    pub deletion_page_size: u32,
}

impl GatewaySyncPolicy {
    pub fn validate(&self) -> PortResult<()> {
        if self.manifest_ttl_ms == 0
            || self.credential_ttl_ms == 0
            || self.hmac_ttl_ms == 0
            || self.deletion_page_size == 0
            || self.refresh_ahead_ms >= self.credential_ttl_ms.min(self.hmac_ttl_ms)
            || self.issuance_skew_ms > self.credential_ttl_ms.min(self.hmac_ttl_ms)
        {
            return Err(failure(PortErrorCode::InvalidData, "snapshot.policy"));
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct ManagementSync {
    store: PgGatewaySnapshots,
    catalog: Arc<TrustedReleaseCatalog>,
    clock: Arc<dyn BundleClock>,
    policy: GatewaySyncPolicy,
    initialized_workspaces: Arc<RwLock<HashSet<WorkspaceId>>>,
    #[cfg(test)]
    pub(crate) refresh_checkpoint: Option<Arc<dyn Fn(refresh::RefreshCheckpoint) + Send + Sync>>,
}

#[cfg(test)]
pub(crate) use refresh::RefreshCheckpoint;

impl ManagementSync {
    pub fn open(
        repository: PgControlRepository,
        key: SnapshotProtectionKey,
        policy: GatewaySyncPolicy,
    ) -> PortResult<Self> {
        Self::open_with_clock(repository, key, policy, Arc::new(SystemBundleClock))
    }

    pub fn open_with_clock(
        repository: PgControlRepository,
        key: SnapshotProtectionKey,
        policy: GatewaySyncPolicy,
        clock: Arc<dyn BundleClock>,
    ) -> PortResult<Self> {
        let catalog = Arc::new(
            crate::release_catalog::load_production_release_catalog()
                .map_err(|_| failure(PortErrorCode::Unavailable, "snapshot.catalog"))?,
        );
        Self::open_with_catalog(repository, key, policy, clock, catalog)
    }

    pub(crate) fn open_with_catalog(
        repository: PgControlRepository,
        key: SnapshotProtectionKey,
        policy: GatewaySyncPolicy,
        clock: Arc<dyn BundleClock>,
        catalog: Arc<TrustedReleaseCatalog>,
    ) -> PortResult<Self> {
        policy.validate()?;
        let store = PgGatewaySnapshots::open(repository, key)?;
        store.initialize_workspace()?;
        let mut initialized = HashSet::new();
        initialized.insert(store.workspace().clone());
        Ok(Self {
            store,
            catalog,
            clock,
            policy,
            initialized_workspaces: Arc::new(RwLock::new(initialized)),
            #[cfg(test)]
            refresh_checkpoint: None,
        })
    }

    /// Return a workspace-scoped view sharing the underlying database pool,
    /// protection key, release catalog, clock, policy, and snapshot caches.
    pub fn for_workspace(&self, workspace: WorkspaceId) -> Self {
        Self {
            store: self.store.for_workspace(workspace),
            catalog: Arc::clone(&self.catalog),
            clock: Arc::clone(&self.clock),
            policy: self.policy.clone(),
            initialized_workspaces: Arc::clone(&self.initialized_workspaces),
            #[cfg(test)]
            refresh_checkpoint: self.refresh_checkpoint.clone(),
        }
    }

    fn ensure_workspace_initialized(&self) -> PortResult<()> {
        let workspace = self.store.workspace();
        if let Ok(set) = self.initialized_workspaces.read()
            && set.contains(workspace)
        {
            return Ok(());
        }
        self.store.initialize_workspace()?;
        if let Ok(mut set) = self.initialized_workspaces.write() {
            set.insert(workspace.clone());
        }
        Ok(())
    }

    pub fn snapshots(&self) -> &PgGatewaySnapshots {
        &self.store
    }

    pub fn publish_current(&self) -> PortResult<v1::BundleVersion> {
        let now = self.clock.sample().unix_ms;
        match self.store.active_bundle() {
            Ok(Some(active)) if active.matches_current_dependencies() => {
                if self.needs_refresh(&active, now) {
                    return self.assemble_and_publish(now, Some(&active.current_stamp));
                }
                active
                    .manifest
                    .version
                    .ok_or_else(|| failure(PortErrorCode::Corrupt, "snapshot.version"))
            }
            Ok(_) => self.assemble_and_publish(now, None),
            Err(error) if error.context == "snapshot.bundle.material_revoked" => {
                self.assemble_and_publish(now, None)
            }
            Err(error) => Err(error),
        }
    }

    fn needs_refresh(&self, bundle: &FrozenGatewayBundle, now: u64) -> bool {
        let ahead = now.saturating_add(self.policy.refresh_ahead_ms);
        let capped = |validity: Option<&v1::Validity>, ttl: u64| {
            validity.is_some_and(|v| {
                v.expires_at_unix_ms.saturating_sub(v.issued_at_unix_ms)
                    < ttl.saturating_add(self.policy.issuance_skew_ms)
            })
        };
        bundle.manifest.write_hmac_key.as_ref().is_none_or(|key| {
            key.validity
                .as_ref()
                .is_none_or(|v| v.expires_at_unix_ms <= ahead)
        }) || bundle
            .manifest
            .previous_read_hmac_key
            .as_ref()
            .is_some_and(|key| {
                key.validity
                    .as_ref()
                    .is_none_or(|v| v.expires_at_unix_ms <= now)
            })
            || bundle.manifest.credentials.iter().any(|key| {
                !capped(key.validity.as_ref(), self.policy.credential_ttl_ms)
                    && key
                        .validity
                        .as_ref()
                        .is_none_or(|v| v.expires_at_unix_ms <= ahead)
            })
    }

    /// This input is the T09-reviewed identity, not unverified JWT/request claims.
    /// T12 can compose this exact async method with UsageReceiver::with_sync_config.
    pub async fn sync_config(
        &self,
        caller: WorkloadIdentity,
        request: SyncConfigRequest,
    ) -> Result<SyncConfigResponse, Status> {
        let instance = request.instance.as_ref().ok_or_else(|| {
            report_sync_failure("identity", &invalid("snapshot.instance.missing"));
            Status::invalid_argument("missing process identity")
        })?;
        let target = if let Some(bound_workspace) = &caller.workspace_id {
            if caller.namespace != instance.namespace
                || caller.service_account != instance.service_account
                || caller.pod_name != instance.pod_name
                || caller.pod_uid != instance.pod_uid
                || request.workspace_id != *bound_workspace
            {
                report_sync_failure(
                    "identity",
                    &failure(PortErrorCode::PermissionDenied, "snapshot.instance.scope"),
                );
                return Err(Status::permission_denied("workload/workspace mismatch"));
            }
            if bound_workspace == self.store.workspace().as_str() {
                self.clone()
            } else {
                let workspace = WorkspaceId::parse(bound_workspace.clone()).map_err(|_| {
                    report_sync_failure("identity", &invalid("snapshot.workspace.invalid"));
                    Status::invalid_argument("invalid workspace_id")
                })?;
                self.for_workspace(workspace)
            }
        } else {
            if caller.namespace != instance.namespace
                || caller.service_account != instance.service_account
                || caller.pod_name != instance.pod_name
                || caller.pod_uid != instance.pod_uid
                || request.workspace_id != self.store.workspace().as_str()
            {
                report_sync_failure(
                    "identity",
                    &failure(PortErrorCode::PermissionDenied, "snapshot.instance.scope"),
                );
                return Err(Status::permission_denied("workload/workspace mismatch"));
            }
            self.clone()
        };
        // Leave headroom in the Gateway's five-second RPC timeout. Never hold a
        // blocking worker or a database transaction across the backoff.
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut delays = [100, 200, 400, 800, 1_000].into_iter();
        let mut retries = 0;
        let request = Arc::new(request);
        loop {
            let service = target.clone();
            let request = request.clone();
            let pod_uid = caller.pod_uid.clone();
            let result = tokio::task::spawn_blocking(move || {
                service
                    .ensure_workspace_initialized()
                    .map_err(|error| ("initialize", error))?;
                let result = service.sync_attempt(&request, &pod_uid);
                #[cfg(test)]
                if matches!(&result, Err((_, error)) if writer_pending(error)) {
                    service.at_refresh_checkpoint(RefreshCheckpoint::WriterPending);
                }
                result
            })
            .await
            .map_err(|_| {
                report_sync_failure("worker", &unavailable("snapshot.worker.unavailable"));
                Status::unavailable("snapshot worker unavailable")
            })?;
            let (stage, error) = match result {
                Ok(reply) => {
                    if retries > 0 {
                        eprintln!(
                            "management snapshot sync outcome=writer_recovered retries={retries}"
                        );
                    }
                    return Ok(reply);
                }
                Err(failure) => failure,
            };
            // A pending writer fences both publish and reply. Restart from a
            // fresh read, never from a partially assembled reply or cached lease.
            let Some(ms) = delays.next().filter(|_| writer_pending(&error)) else {
                return Err(status(stage, error));
            };
            let wake = Instant::now() + Duration::from_millis(ms);
            if wake >= deadline {
                return Err(status(stage, error));
            }
            tokio::time::sleep_until(wake).await;
            if Instant::now() >= deadline {
                return Err(status(stage, error));
            }
            retries += 1;
        }
    }

    fn sync_attempt(
        &self,
        request: &SyncConfigRequest,
        pod_uid: &str,
    ) -> Result<SyncConfigResponse, (&'static str, PortError)> {
        let use_fast_path = {
            #[cfg(test)]
            {
                self.refresh_checkpoint.is_none()
            }
            #[cfg(not(test))]
            {
                true
            }
        };
        if use_fast_path {
            let now = self.clock.sample().unix_ms;
            let refresh = BundleRefreshPolicy {
                credential_ttl_ms: self.policy.credential_ttl_ms,
                refresh_ahead_ms: self.policy.refresh_ahead_ms,
                issuance_skew_ms: self.policy.issuance_skew_ms,
            };
            if let Some(reply) = self
                .store
                .try_sync_reply_if_fresh(
                    request,
                    pod_uid,
                    now,
                    self.policy.manifest_ttl_ms,
                    self.policy.deletion_page_size,
                    refresh,
                )
                .map_err(|error| ("reply", error))?
            {
                return Ok(reply);
            }
        }
        self.publish_current().map_err(|error| ("publish", error))?;
        #[cfg(test)]
        self.at_refresh_checkpoint(RefreshCheckpoint::BeforeReply);
        self.store
            .sync_reply(
                request,
                pod_uid,
                self.clock.sample().unix_ms,
                self.policy.manifest_ttl_ms,
                self.policy.deletion_page_size,
            )
            .map_err(|error| ("reply", error))
    }
}

fn failure(code: PortErrorCode, context: &'static str) -> PortError {
    PortError::new(code, context)
}
fn unavailable(context: &'static str) -> PortError {
    failure(PortErrorCode::Unavailable, context)
}
fn invalid(context: &'static str) -> PortError {
    failure(PortErrorCode::InvalidData, context)
}

fn writer_pending(error: &PortError) -> bool {
    error.code == PortErrorCode::Unavailable && error.context == "snapshot.control_writer_pending"
}

fn report_sync_failure(stage: &'static str, error: &PortError) {
    // Port errors carry static reason labels. Keep request data and PG error text out.
    eprintln!(
        "management snapshot sync stage={stage} code={:?} reason={}",
        error.code, error.context
    );
}

fn status(stage: &'static str, error: PortError) -> Status {
    report_sync_failure(stage, &error);
    if error.context == PgGatewaySnapshots::RESPONSE_TOO_LARGE {
        return Status::resource_exhausted("snapshot exceeds the GatewayControl response budget");
    }
    match error.code {
        PortErrorCode::PermissionDenied => {
            Status::permission_denied("snapshot identity/authority rejected")
        }
        PortErrorCode::InvalidData => {
            Status::invalid_argument("invalid snapshot synchronization input")
        }
        PortErrorCode::Conflict => {
            Status::failed_precondition("snapshot version or cursor requires alignment")
        }
        _ => Status::unavailable("committed complete snapshot unavailable"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_budget_failure_is_not_a_writer_retry_or_a_bad_gateway_request() {
        let error = invalid(PgGatewaySnapshots::RESPONSE_TOO_LARGE);
        assert!(!writer_pending(&error));
        assert_eq!(
            status("publish", error).code(),
            tonic::Code::ResourceExhausted
        );
    }

    #[test]
    fn only_a_pending_control_writer_is_retryable() {
        assert!(writer_pending(&unavailable(
            "snapshot.control_writer_pending"
        )));
        for reason in [
            "snapshot.pg.acquire.timeout",
            "snapshot.pg.acquire.query_timeout",
            "snapshot.pg.acquire.connection",
            "snapshot.pg.acquire.permission",
            "control.pg.operation_timeout",
            "snapshot.bundle.material_revoked",
            "snapshot.recovery.not_fenced",
        ] {
            assert!(!writer_pending(&unavailable(reason)));
        }
        assert!(!writer_pending(&failure(
            PortErrorCode::Conflict,
            "snapshot.control_writer_pending"
        )));
    }
}
