//! Sealed local transport substitute for the shared enterprise Protobuf contract.
use std::sync::Arc;

use base64::Engine;
use serde::Serialize;

use super::{ControlResponse, E2eControlHandle, PublicationSource};
use crate::server::composition::RuntimePublicationFeed;
use crate::server::remote::bundle::{AdjustableBundleClock, BundleInstaller};

#[derive(Debug, Serialize)]
pub(super) struct EnterpriseReceipt {
    process_epoch: String,
    ready: bool,
    workspace_id: Option<String>,
    control_epoch: Option<String>,
    bundle_revision: Option<u64>,
    bundle_sha256: Option<String>,
}

impl EnterpriseReceipt {
    fn capture(installer: &BundleInstaller) -> Self {
        let version = installer.confirmed_version();
        Self {
            process_epoch: installer.process_epoch().into(),
            ready: installer.pin().is_some(),
            workspace_id: version.as_ref().map(|version| version.workspace_id.clone()),
            control_epoch: version
                .as_ref()
                .map(|version| version.control_epoch.clone()),
            bundle_revision: version.as_ref().map(|version| version.bundle_revision),
            bundle_sha256: version.map(|version| {
                version
                    .bundle_sha256
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect()
            }),
        }
    }
}

impl E2eControlHandle {
    pub(crate) fn for_bundle(
        installer: Arc<BundleInstaller>,
        clock: Arc<AdjustableBundleClock>,
    ) -> Self {
        Self {
            publications: PublicationSource::Enterprise { installer, clock },
            runtime_state_faults: Default::default(),
        }
    }

    pub(super) fn install_enterprise(
        &self,
        request_id: String,
        protobuf_base64: String,
    ) -> ControlResponse {
        let PublicationSource::Enterprise { installer, .. } = &self.publications else {
            return wrong_source();
        };
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(protobuf_base64)
            .ok()
            .and_then(|bytes| hiroute_control_protocol::bundles::decode_sync_response(&bytes).ok());
        let Some(response) = decoded else {
            return ControlResponse::malformed(
                "E2E_CONTROL_PROTOBUF_INVALID",
                http::StatusCode::UNPROCESSABLE_ENTITY,
            );
        };
        match installer.apply_verified_response(&response) {
            Ok(_) => ack(
                request_id,
                "enterprise_sync_response",
                "ENTERPRISE_BUNDLE_APPLIED",
                installer,
            ),
            Err(error) => {
                let code = match error {
                    crate::server::remote::bundle::BundleError::DigestMismatch => {
                        "ENTERPRISE_BUNDLE_DIGEST_MISMATCH"
                    }
                    crate::server::remote::bundle::BundleError::Expired => {
                        "ENTERPRISE_BUNDLE_EXPIRED"
                    }
                    crate::server::remote::bundle::BundleError::Rollback => {
                        "ENTERPRISE_BUNDLE_ROLLBACK"
                    }
                    _ => "ENTERPRISE_BUNDLE_REJECTED",
                };
                let mut response = ControlResponse::nack(
                    http::StatusCode::UNPROCESSABLE_ENTITY,
                    Some(request_id),
                    Some("enterprise_sync_response"),
                    code,
                    None,
                    None,
                );
                response.enterprise = Some(EnterpriseReceipt::capture(installer));
                response
            }
        }
    }

    pub(super) fn advance_enterprise_clock(
        &self,
        request_id: String,
        milliseconds: u64,
    ) -> ControlResponse {
        let PublicationSource::Enterprise { installer, clock } = &self.publications else {
            return wrong_source();
        };
        if clock.advance(milliseconds).is_err() {
            return ControlResponse::malformed(
                "E2E_CONTROL_CLOCK_INVALID",
                http::StatusCode::UNPROCESSABLE_ENTITY,
            );
        }
        ack(
            request_id,
            "enterprise_advance_clock",
            "ENTERPRISE_CLOCK_ADVANCED",
            installer,
        )
    }

    pub(super) fn enterprise_status(&self, request_id: String) -> ControlResponse {
        let PublicationSource::Enterprise { installer, .. } = &self.publications else {
            return wrong_source();
        };
        ack(
            request_id,
            "enterprise_status",
            "ENTERPRISE_STATUS",
            installer,
        )
    }
}

fn ack(
    request_id: String,
    command: &'static str,
    code: &'static str,
    installer: &BundleInstaller,
) -> ControlResponse {
    let mut response = ControlResponse::nack(
        http::StatusCode::OK,
        Some(request_id),
        Some(command),
        code,
        None,
        None,
    );
    response.outcome = "ack";
    response.enterprise = Some(EnterpriseReceipt::capture(installer));
    response
}

fn wrong_source() -> ControlResponse {
    ControlResponse::malformed(
        "E2E_CONTROL_COMMAND_SOURCE_MISMATCH",
        http::StatusCode::UNPROCESSABLE_ENTITY,
    )
}
