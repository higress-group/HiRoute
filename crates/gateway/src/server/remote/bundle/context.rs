use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use hiroute_control_protocol::v1::{BundleVersion, HmacKey};
use hiroute_domain::NativeNetworkSnapshotV1;
use hiroute_domain::{PriceSnapshot, PriceSnapshotHandle};
use hiroute_gateway_core::runtime::attempt::{AttemptError, RequestSendGuard};
use zeroize::Zeroizing;

use super::BundleError;
use super::clock::{BundleClock, ClockSample, ValidityWindow};
use crate::server::composition::CredentialResolver;
use crate::server::core_runtime::observation::{RequestPriceSnapshot, capture_price_snapshot};
use crate::server::request_plan::RequestPriceBindingV1;

pub(super) struct HmacGeneration {
    pub(super) epoch: u64,
    pub(super) key: Zeroizing<[u8; 32]>,
    pub(super) validity: ValidityWindow,
}

impl HmacGeneration {
    pub(super) fn decode(value: &HmacKey, now: ClockSample) -> Result<Self, BundleError> {
        hiroute_control_protocol::snapshots::validate_hmac_key_material(value)
            .map_err(|_| BundleError::Incomplete)?;
        let key: [u8; 32] = value
            .key
            .as_slice()
            .try_into()
            .map_err(|_| BundleError::Incomplete)?;
        Ok(Self {
            epoch: value.key_epoch,
            key: Zeroizing::new(key),
            validity: ValidityWindow::at(value.validity.as_ref(), now)?,
        })
    }
}

/// All request-side configuration comes from this one immutable installed generation.
/// Debug intentionally exposes no credentials, proxy material or HMAC keys.
pub(crate) struct RequestSnapshot {
    pub(crate) version: BundleVersion,
    pub(crate) billing: Option<Arc<dyn crate::ports::BillingSink>>,
    pub(super) runtime_state_namespace: Arc<str>,
    pub(crate) managed_content_capture_enabled: bool,
    pub(crate) managed_upstream_capture_enabled: bool,
    pub(crate) upstream_capture_limits:
        hiroute_control_protocol::upstream_capture::UpstreamCaptureLimits,
    pub(crate) upstream_capture_sender:
        Option<crate::server::core_runtime::observation::upstream_capture::UpstreamCaptureSender>,
    pub(super) validity: ValidityWindow,
    pub(super) material_deadline: std::time::Instant,
    pub(super) renewal_deadline: std::time::Instant,
    pub(super) clock: Arc<dyn BundleClock>,
    pub(crate) credentials: Arc<dyn CredentialResolver>,
    pub(crate) native_network: Arc<NativeNetworkSnapshotV1>,
    pub(super) prices: Arc<PriceSnapshot>,
    pub(super) price_bindings: Arc<BTreeMap<String, String>>,
    pub(super) write_hmac: Arc<HmacGeneration>,
    pub(super) previous_hmac: Option<Arc<HmacGeneration>>,
}

impl fmt::Debug for RequestSnapshot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RequestSnapshot")
            .field("workspace_id", &self.version.workspace_id)
            .field("control_epoch", &self.version.control_epoch)
            .field("bundle_revision", &self.version.bundle_revision)
            .finish_non_exhaustive()
    }
}

impl RequestSnapshot {
    pub(crate) fn runtime_state_namespace(&self) -> Arc<str> {
        Arc::clone(&self.runtime_state_namespace)
    }

    pub(crate) fn is_valid(&self) -> bool {
        let now = self.clock.monotonic();
        now < self.validity.deadline && now < self.write_hmac.validity.deadline
    }

    pub(super) fn is_installable(&self) -> bool {
        let now = self.clock.monotonic();
        now < self.validity.deadline
            && now < self.write_hmac.validity.deadline
            && now < self.material_deadline
    }

    /// A captured request may finish after expiry; admission/write authority remains separate.
    pub(crate) fn fingerprint_mode(&self) -> crate::runtime_fingerprint::FingerprintMode {
        crate::runtime_fingerprint::FingerprintMode::shared(
            self.write_hmac.epoch,
            *self.write_hmac.key,
        )
    }

    pub(crate) fn read_fingerprint_mode(
        &self,
        version: &super::IdentityKeyVersion,
    ) -> Option<crate::runtime_fingerprint::FingerprintMode> {
        if version.workspace_id() != self.version.workspace_id
            || version.control_epoch() != self.version.control_epoch
        {
            return None;
        }
        std::iter::once(&self.write_hmac)
            .chain(self.previous_hmac.as_ref())
            .find(|key| {
                key.epoch == version.key_epoch() && key.validity.is_valid(self.clock.as_ref())
            })
            .map(|key| crate::runtime_fingerprint::FingerprintMode::shared(key.epoch, *key.key))
    }

    pub(crate) fn correlation_key(&self) -> [u8; 32] {
        *self.write_hmac.key
    }

    pub(crate) fn capture_prices(
        &self,
        bindings: &[RequestPriceBindingV1],
        captured_at_ms: i64,
    ) -> Arc<dyn RequestPriceSnapshot> {
        let capture = |bindings: &[RequestPriceBindingV1]| {
            capture_price_snapshot(
                PriceSnapshotHandle::Available(Arc::clone(&self.prices)),
                &self.version.workspace_id,
                bindings,
                captured_at_ms,
            )
        };
        super::pricing::capture(&self.price_bindings, bindings, capture)
    }

    pub(super) fn renewed(&self, validity: ValidityWindow) -> Self {
        Self {
            version: self.version.clone(),
            billing: None,
            runtime_state_namespace: Arc::clone(&self.runtime_state_namespace),
            validity,
            material_deadline: self.material_deadline,
            renewal_deadline: self.renewal_deadline,
            managed_content_capture_enabled: self.managed_content_capture_enabled,
            managed_upstream_capture_enabled: self.managed_upstream_capture_enabled,
            upstream_capture_limits: self.upstream_capture_limits,
            upstream_capture_sender: self.upstream_capture_sender.clone(),
            clock: Arc::clone(&self.clock),
            credentials: Arc::clone(&self.credentials),
            native_network: Arc::clone(&self.native_network),
            prices: Arc::clone(&self.prices),
            price_bindings: Arc::clone(&self.price_bindings),
            write_hmac: Arc::clone(&self.write_hmac),
            previous_hmac: self.previous_hmac.as_ref().map(Arc::clone),
        }
    }
}

impl RequestSendGuard for RequestSnapshot {
    fn check(&self) -> Result<(), AttemptError> {
        self.is_valid()
            .then_some(())
            .ok_or(AttemptError::SendGuardRejected)
    }
}

pub(super) struct CredentialDeadline {
    pub(super) clock: Arc<dyn BundleClock>,
    pub(super) validity: ValidityWindow,
}

impl fmt::Debug for CredentialDeadline {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CredentialDeadline")
            .finish_non_exhaustive()
    }
}

impl RequestSendGuard for CredentialDeadline {
    fn check(&self) -> Result<(), AttemptError> {
        self.validity
            .is_valid(self.clock.as_ref())
            .then_some(())
            .ok_or(AttemptError::SendGuardRejected)
    }
}
