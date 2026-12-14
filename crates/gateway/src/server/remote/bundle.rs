//! Complete enterprise configuration is validated and installed only in memory.

mod clock;
mod context;
mod credentials;
#[cfg(any(test, feature = "e2e-test-control"))]
#[doc(hidden)]
pub mod fixture;
mod identity;
mod pricing;
mod validation;

#[cfg(feature = "e2e-test-control")]
pub(crate) use clock::AdjustableBundleClock;
pub use clock::{BundleClock, ClockSample, SystemBundleClock};
pub(crate) use context::RequestSnapshot;
pub(crate) use identity::agent_scope;
pub use identity::{
    IdentityKeyVersion, SessionIdentity, SessionIdentityKeys, SharedStateIdentityKey,
};

use std::sync::{Arc, Mutex};

use hiroute_control_protocol::bundles::same_version;
use hiroute_control_protocol::v1::{
    BundleVersion, RejectionReason, SyncConfigResponse, sync_config_response,
};
use hiroute_domain::{NativeNetworkErrorV1, NativeProxyEnvironmentV1, WorkspaceId};
use hiroute_gateway_core::core::publication::adapter::AtomicPublicationSlot;
use thiserror::Error;

use self::clock::{ReceiptClock, ValidityWindow};
use crate::server::composition::{ProductionPorts, RuntimePublicationFeed};
use crate::server::publication::PublishedGatewayPublication;

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum BundleError {
    #[error("incomplete enterprise snapshot")]
    Incomplete,
    #[error("enterprise snapshot digest mismatch")]
    DigestMismatch,
    #[error("enterprise snapshot is expired or not yet valid")]
    Expired,
    #[error("enterprise snapshot rollback or unconfirmed renewal")]
    Rollback,
    #[error("unsupported enterprise snapshot schema")]
    UnsupportedSchema,
    #[error("enterprise snapshot workspace mismatch")]
    Workspace,
    #[error("enterprise snapshot dependency mismatch")]
    Dependencies,
    #[error("enterprise snapshot publication rejected")]
    Publication,
    #[error("enterprise process identity unavailable")]
    Identity,
}

impl BundleError {
    pub fn rejection_reason(self) -> RejectionReason {
        match self {
            Self::DigestMismatch => RejectionReason::DigestMismatch,
            Self::Expired => RejectionReason::Expired,
            Self::Rollback => RejectionReason::Rollback,
            Self::UnsupportedSchema => RejectionReason::UnsupportedSchema,
            _ => RejectionReason::Incomplete,
        }
    }
}

#[derive(Default)]
struct InstallationState {
    rejection: Option<(BundleVersion, RejectionReason)>,
}

pub struct BundleInstaller {
    workspace: WorkspaceId,
    process_epoch: String,
    tier2: Option<super::tier2_service::Tier2ScopePublisher>,
    upstream_capture:
        Option<crate::server::core_runtime::observation::upstream_capture::UpstreamCaptureQueue>,
    active: AtomicPublicationSlot<PublishedGatewayPublication>,
    state: Mutex<InstallationState>,
    clock: ReceiptClock,
    environment: Result<NativeProxyEnvironmentV1, NativeNetworkErrorV1>,
    redis: Option<Arc<crate::shared_redis::SharedRedis>>,
}

impl BundleInstaller {
    pub fn new(
        workspace: WorkspaceId,
        clock: Arc<dyn BundleClock>,
        environment: Result<NativeProxyEnvironmentV1, NativeNetworkErrorV1>,
    ) -> Result<Self, BundleError> {
        WorkspaceId::parse(workspace.as_str()).map_err(|_| BundleError::Workspace)?;
        let mut identity = [0_u8; 16];
        getrandom::fill(&mut identity).map_err(|_| BundleError::Identity)?;
        Ok(Self {
            workspace,
            tier2: None,
            upstream_capture: None,
            process_epoch: identity.iter().map(|byte| format!("{byte:02x}")).collect(),
            active: AtomicPublicationSlot::empty(),
            state: Mutex::new(InstallationState::default()),
            clock: ReceiptClock::new(clock),
            environment,
            redis: None,
        })
    }

    pub(crate) fn with_shared_redis(
        mut self,
        redis: Option<Arc<crate::shared_redis::SharedRedis>>,
    ) -> Self {
        self.redis = redis;
        self
    }

    pub(super) fn with_tier2(
        mut self,
        tier2: Option<super::tier2_service::Tier2ScopePublisher>,
    ) -> Self {
        self.tier2 = tier2;
        self
    }

    pub fn process_epoch(&self) -> &str {
        &self.process_epoch
    }

    pub(super) fn with_upstream_capture(
        mut self,
        queue: Option<
            crate::server::core_runtime::observation::upstream_capture::UpstreamCaptureQueue,
        >,
    ) -> Self {
        self.upstream_capture = queue;
        self
    }

    pub fn upstream_capture_resources(
        &self,
    ) -> Option<crate::server::core_runtime::observation::UpstreamCaptureSnapshot> {
        self.upstream_capture.as_ref().map(|queue| queue.snapshot())
    }

    pub fn confirmed_version(&self) -> Option<BundleVersion> {
        self.active
            .load()?
            .request_snapshot
            .as_ref()
            .map(|context| context.version.clone())
    }

    pub fn rejected_version(&self) -> Option<(BundleVersion, RejectionReason)> {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .rejection
            .clone()
    }

    pub fn production_ports(self: &Arc<Self>) -> ProductionPorts {
        let mut ports = ProductionPorts::with_publication_feed(self.clone());
        ports.runtime_state = Arc::new(crate::ports::InMemoryRuntimeStateStore::default());
        ports
    }

    /// In-process management diagnostics reuse only this validated generation's
    /// exact credentials and Native routes. No listener or snapshot renewal is started.
    pub fn classifier_diagnostic_ports(self: &Arc<Self>) -> Result<ProductionPorts, BundleError> {
        let publication = self.pin().ok_or(BundleError::Expired)?;
        let snapshot = publication
            .request_snapshot
            .as_ref()
            .ok_or(BundleError::Incomplete)?;
        if !snapshot.is_installable() {
            return Err(BundleError::Expired);
        }
        let network = hiroute_domain::NativeNetworkRegistryV1::new(self.environment.clone());
        network
            .initialize(
                snapshot
                    .native_network
                    .entries()
                    .map_err(|_| BundleError::Dependencies)?
                    .cloned(),
            )
            .map_err(|_| BundleError::Dependencies)?;
        let mut ports = self.production_ports();
        ports.credentials = snapshot.credentials.clone();
        ports.native_network = Some(Arc::new(network));
        Ok(ports)
    }

    /// The owning transport must authenticate management before calling this entry.
    /// It also owns deletion/reset callbacks and acknowledges only completed clearing.
    /// No response, timeout, local read or failed validation renews an installed deadline.
    pub fn apply_verified_response(
        &self,
        response: &SyncConfigResponse,
    ) -> Result<BundleVersion, BundleError> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let result = self.apply(response);
        match &result {
            Ok(_) => state.rejection = None,
            Err(error) => {
                state.rejection = response
                    .target_version
                    .clone()
                    .map(|version| (version, error.rejection_reason()));
            }
        }
        result
    }

    fn apply(&self, response: &SyncConfigResponse) -> Result<BundleVersion, BundleError> {
        let target = response
            .target_version
            .as_ref()
            .ok_or(BundleError::Incomplete)?;
        validation::version(target, &self.workspace)?;
        let current = self.active.load();
        let previous = current
            .as_ref()
            .and_then(|publication| publication.request_snapshot.as_ref());
        let now = self.clock.sample();
        let publication = match response
            .configuration
            .as_ref()
            .ok_or(BundleError::Incomplete)?
        {
            sync_config_response::Configuration::FullBundle(manifest) => {
                let version = manifest.version.as_ref().ok_or(BundleError::Incomplete)?;
                if !same_version(target, version) {
                    return Err(BundleError::DigestMismatch);
                }
                validation::transition(
                    previous.map(Arc::as_ref),
                    target,
                    response.recovery.as_ref(),
                )?;
                let (snapshot, mut context) = validation::compile(
                    manifest,
                    &self.workspace,
                    now,
                    self.clock.source(),
                    self.environment.clone(),
                    self.redis.clone(),
                )?;
                if context.managed_upstream_capture_enabled {
                    context.upstream_capture_sender = self.upstream_capture.as_ref().map(|queue| {
                        queue.for_source(context.version.clone(), context.upstream_capture_limits)
                    });
                }
                if let Some(previous) = previous {
                    if same_version(&previous.version, target)
                        && (context.validity.issued_at_ms < previous.validity.issued_at_ms
                            || context.validity.expires_at_ms < previous.validity.expires_at_ms
                            || context.upstream_capture_limits != previous.upstream_capture_limits)
                    {
                        return Err(BundleError::Rollback);
                    }
                    validation::hmac_transition(previous, &context)?;
                }
                let publication =
                    PublishedGatewayPublication::compile_memory(snapshot, Arc::new(context))
                        .map_err(|_| BundleError::Publication)?;
                if !publication
                    .request_snapshot
                    .as_ref()
                    .is_some_and(|context| context.is_installable())
                {
                    return Err(BundleError::Expired);
                }
                publication
            }
            sync_config_response::Configuration::Unchanged(unchanged) => {
                if response.recovery.is_some() {
                    return Err(BundleError::Rollback);
                }
                let current = current.as_ref().ok_or(BundleError::Rollback)?;
                let context = previous.ok_or(BundleError::Rollback)?;
                let version = unchanged.version.as_ref().ok_or(BundleError::Incomplete)?;
                if !same_version(target, version) || !same_version(&context.version, version) {
                    return Err(BundleError::Rollback);
                }
                let validity = ValidityWindow::at(unchanged.validity.as_ref(), now)?;
                if validity.issued_at_ms < context.validity.issued_at_ms
                    || validity.expires_at_ms < context.validity.expires_at_ms
                {
                    return Err(BundleError::Rollback);
                }
                current.with_request_snapshot(Arc::new(context.renewed(validity)))
            }
        };
        if !publication
            .request_snapshot
            .as_ref()
            .is_some_and(|context| context.is_valid())
        {
            return Err(BundleError::Expired);
        }
        if let Some(tier2) = &self.tier2 {
            tier2.install(target);
        }
        self.active.store(publication);
        Ok(target.clone())
    }
}

impl RuntimePublicationFeed for BundleInstaller {
    fn pin(&self) -> Option<Arc<PublishedGatewayPublication>> {
        let publication = self.active.load()?;
        publication
            .request_snapshot
            .as_ref()?
            .is_valid()
            .then_some(publication)
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod identity_tests;
