use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use hiroute_control_protocol::bundles::manifest_sha256;
use hiroute_control_protocol::snapshots::{
    NativeNetworkComponentV1, PricingSnapshotV1, SnapshotCodecError,
};
use hiroute_control_protocol::v1::{BundleManifest, BundleVersion, RecoveryTransition};
use hiroute_domain::{
    ConnectorRuntimeKind, NativeNetworkErrorV1, NativeProxyEnvironmentV1, WorkspaceId,
};
use sha2::{Digest, Sha256};

use super::BundleError;
use super::clock::{BundleClock, ClockSample, ValidityWindow};
use super::context::{HmacGeneration, RequestSnapshot};
use super::credentials::SnapshotCredentials;
use crate::server::publication::{
    AliasRequestOwnedRouteV1, CandidateBindingV1, GATEWAY_PUBLICATION_SCHEMA,
    GatewayPublicationSnapshotV3, ModelRouteV2,
};
use crate::server::request_plan::RestBranchClassifierAuthorityV1;

pub(super) fn version(value: &BundleVersion, workspace: &WorkspaceId) -> Result<(), BundleError> {
    if value.workspace_id != workspace.as_str() {
        return Err(BundleError::Workspace);
    }
    if value.control_epoch.is_empty()
        || value.bundle_revision == 0
        || value.bundle_sha256.len() != 32
    {
        return Err(BundleError::Incomplete);
    }
    Ok(())
}

pub(super) fn transition(
    previous: Option<&RequestSnapshot>,
    target: &BundleVersion,
    recovery: Option<&RecoveryTransition>,
) -> Result<(), BundleError> {
    let Some(previous) = previous else {
        return Ok(());
    };
    if previous.version.control_epoch == target.control_epoch {
        if recovery.is_some()
            || target.bundle_revision < previous.version.bundle_revision
            || (target.bundle_revision == previous.version.bundle_revision
                && target.bundle_sha256 != previous.version.bundle_sha256)
        {
            return Err(BundleError::Rollback);
        }
        return Ok(());
    }
    let recovery = recovery.ok_or(BundleError::Rollback)?;
    if recovery.previous_control_epoch != previous.version.control_epoch
        || recovery.next_control_epoch != target.control_epoch
        || recovery.recovery_id.is_empty()
    {
        return Err(BundleError::Rollback);
    }
    Ok(())
}

pub(super) fn hmac_transition(
    previous: &RequestSnapshot,
    next: &RequestSnapshot,
) -> Result<(), BundleError> {
    if previous.version.control_epoch == next.version.control_epoch
        && (next.write_hmac.epoch < previous.write_hmac.epoch
            || (next.write_hmac.epoch == previous.write_hmac.epoch
                && *next.write_hmac.key != *previous.write_hmac.key))
    {
        return Err(BundleError::Rollback);
    }
    if previous.version.control_epoch == next.version.control_epoch
        && let Some(incoming) = &next.previous_hmac
        && std::iter::once(&previous.write_hmac)
            .chain(previous.previous_hmac.as_ref())
            .any(|known| known.epoch == incoming.epoch && *known.key != *incoming.key)
    {
        return Err(BundleError::Rollback);
    }
    Ok(())
}

pub(super) fn compile(
    manifest: &BundleManifest,
    workspace: &WorkspaceId,
    now: ClockSample,
    clock: Arc<dyn BundleClock>,
    environment: Result<NativeProxyEnvironmentV1, NativeNetworkErrorV1>,
    redis: Option<Arc<crate::shared_redis::SharedRedis>>,
) -> Result<(GatewayPublicationSnapshotV3, RequestSnapshot), BundleError> {
    let version_value = manifest.version.as_ref().ok_or(BundleError::Incomplete)?;
    version(version_value, workspace)?;
    if manifest.worker_delegation_enabled {
        return Err(BundleError::UnsupportedSchema);
    }
    if manifest_sha256(manifest).as_slice() != version_value.bundle_sha256 {
        return Err(BundleError::DigestMismatch);
    }
    let validity = ValidityWindow::at(manifest.validity.as_ref(), now)?;
    let component = manifest
        .publication
        .as_ref()
        .ok_or(BundleError::Incomplete)?;
    if component.schema_version != GATEWAY_PUBLICATION_SCHEMA {
        return Err(BundleError::UnsupportedSchema);
    }
    if Sha256::digest(&component.payload).as_slice() != component.sha256 {
        return Err(BundleError::DigestMismatch);
    }
    let publication: GatewayPublicationSnapshotV3 =
        serde_json::from_slice(&component.payload).map_err(|_| BundleError::Publication)?;
    publication
        .validate()
        .map_err(|_| BundleError::Publication)?;
    if publication.workspace_id != workspace.as_str() {
        return Err(BundleError::Workspace);
    }
    let prices = Arc::new(
        PricingSnapshotV1::decode(
            manifest.pricing.as_ref().ok_or(BundleError::Incomplete)?,
            workspace,
        )
        .map_err(codec_error)?,
    );
    let network = NativeNetworkComponentV1::decode(
        manifest
            .native_network
            .as_ref()
            .ok_or(BundleError::Incomplete)?,
        workspace,
        environment,
    )
    .map_err(codec_error)?;
    let network = network.pin().map_err(|_| BundleError::Dependencies)?;

    let mut bindings = BTreeMap::new();
    for source in network.entries().map_err(|_| BundleError::Dependencies)? {
        for binding in source.bindings() {
            bindings.insert(binding.as_str(), source.record());
        }
    }
    let price_references = super::pricing::PriceReferences::new(&prices);
    let mut price_bindings = BTreeMap::new();
    for candidate in candidates(&publication) {
        let execution = candidate.stable_target_key.as_str();
        let native = candidate.connector_runtime == ConnectorRuntimeKind::BuiltinNative;
        let binding = if native {
            let binding = candidate.source_binding_id.as_deref().unwrap_or(execution);
            let source = bindings.get(binding).ok_or(BundleError::Dependencies)?;
            if candidate
                .pricing_identity
                .as_ref()
                .is_some_and(|identity| identity.source_id != source.source_id)
            {
                return Err(BundleError::Dependencies);
            }
            binding
        } else {
            execution
        };
        if let Some(identity) = &candidate.pricing_identity {
            price_references.validate(
                identity,
                native.then_some(binding),
                (now.unix_ms / 1000) as i64,
            )?;
            if price_bindings
                .insert(execution.to_owned(), binding.to_owned())
                .is_some_and(|previous| previous != binding)
            {
                return Err(BundleError::Dependencies);
            }
        }
    }
    price_bindings.retain(|execution, source| execution != source);
    for classifier in classifiers(&publication)? {
        if let crate::server::request_plan::ClassifierAuthenticationAuthorityV1::SharedDecision {
            binding,
        } = &classifier.authentication
        {
            let record = network
                .source(&binding.source_id)
                .map_err(|_| BundleError::Dependencies)?;
            if record.lineage_digest != binding.source_lineage_digest {
                return Err(BundleError::Dependencies);
            }
        }
    }
    let spending = manifest
        .key_spending
        .as_ref()
        .map(|component| {
            let snapshot =
                hiroute_control_protocol::snapshots::KeySpendingSnapshotV1::decode(component)
                    .map_err(codec_error)?;
            for binding in &snapshot.bindings {
                let references = manifest
                    .credentials
                    .iter()
                    .filter(|credential| {
                        credential.key_id == binding.key_id
                            && credential.generation == binding.generation
                    })
                    .map(|credential| credential.credential_ref.as_str())
                    .collect::<BTreeSet<_>>();
                if references.is_empty() {
                    return Err(BundleError::Dependencies);
                }
                let execution = candidates(&publication).into_iter().any(|candidate| {
                    candidate.connector_runtime == ConnectorRuntimeKind::BuiltinNative
                        && candidate
                            .pricing_identity
                            .as_ref()
                            .is_some_and(|identity| identity.source_id == binding.source_id)
                        && candidate
                            .credential_refs
                            .iter()
                            .any(|reference| references.contains(reference.as_str()))
                });
                let decision = manifest.decision_source_credentials.iter().any(|source| {
                    source.source_id == binding.source_id
                        && source
                            .credential_refs
                            .iter()
                            .any(|reference| references.contains(reference.as_str()))
                });
                if !execution && !decision {
                    return Err(BundleError::Dependencies);
                }
            }
            crate::key_spending::Authority::new(
                snapshot,
                workspace.as_str(),
                &version_value.control_epoch,
                redis,
            )
            .map(|value| value as Arc<dyn crate::ports::AsyncKeySpendAuthority>)
            .map_err(|_| BundleError::Dependencies)
        })
        .transpose()?;
    let credentials = SnapshotCredentials::build(
        &publication,
        &manifest.credentials,
        &manifest.decision_source_credentials,
        spending,
        prices.clone(),
        Arc::clone(&clock),
        now,
    )?;
    let write_hmac = Arc::new(HmacGeneration::decode(
        manifest
            .write_hmac_key
            .as_ref()
            .ok_or(BundleError::Incomplete)?,
        now,
    )?);
    let previous_hmac = manifest
        .previous_read_hmac_key
        .as_ref()
        .map(|value| HmacGeneration::decode(value, now))
        .transpose()?
        .map(Arc::new);
    if previous_hmac
        .as_ref()
        .is_some_and(|key| key.epoch >= write_hmac.epoch)
    {
        return Err(BundleError::Rollback);
    }
    let mut material_deadline = write_hmac.validity.deadline;
    if let Some(previous) = &previous_hmac {
        material_deadline = material_deadline.min(previous.validity.deadline);
    }
    for credential in &manifest.credentials {
        material_deadline =
            material_deadline.min(ValidityWindow::at(credential.validity.as_ref(), now)?.deadline);
    }
    Ok((
        publication,
        RequestSnapshot {
            version: version_value.clone(),
            managed_content_capture_enabled: manifest.managed_content_capture_enabled == Some(true),
            managed_upstream_capture_enabled: manifest.managed_upstream_capture_enabled
                == Some(true),
            upstream_capture_limits:
                hiroute_control_protocol::upstream_capture::UpstreamCaptureLimits::from_wire(
                    manifest.upstream_capture_limits.as_ref(),
                )
                .ok_or(BundleError::UnsupportedSchema)?,
            upstream_capture_sender: None,
            validity,
            material_deadline,
            clock,
            credentials,
            native_network: network,
            prices,
            price_bindings: Arc::new(price_bindings),
            write_hmac,
            previous_hmac,
        },
    ))
}

pub(super) fn candidates(
    publication: &GatewayPublicationSnapshotV3,
) -> impl Iterator<Item = &CandidateBindingV1> {
    publication
        .aliases
        .iter()
        .flat_map(|alias| &alias.candidates)
        .chain(
            publication
                .grants
                .iter()
                .flat_map(|grant| grant.routes.values())
                .filter_map(|route| match route {
                    ModelRouteV2::Fixed { binding, .. } => Some(binding.as_ref()),
                    ModelRouteV2::Plan { .. } => None,
                }),
        )
}

pub(super) fn classifiers(
    publication: &GatewayPublicationSnapshotV3,
) -> Result<Vec<Arc<RestBranchClassifierAuthorityV1>>, BundleError> {
    publication
        .aliases
        .iter()
        .filter_map(|alias| alias.routing.as_ref())
        .filter_map(|routing| match &routing.request_owned {
            AliasRequestOwnedRouteV1::Branches { classifier, .. }
            | AliasRequestOwnedRouteV1::Classified { classifier, .. }
                if !matches!(
                    classifier.mode,
                    hiroute_domain::ComplexityClassifierModeV1::LocalRules
                ) =>
            {
                Some(&classifier.mode)
            }
            _ => None,
        })
        .map(|mode| {
            crate::server::publication::compile_classifier_mode_authority(
                mode,
                publication.publication_revision,
            )
            .map_err(|_| BundleError::Publication)
        })
        .collect()
}

fn codec_error(error: SnapshotCodecError) -> BundleError {
    match error {
        SnapshotCodecError::UnsupportedSchema => BundleError::UnsupportedSchema,
        SnapshotCodecError::Integrity => BundleError::DigestMismatch,
        SnapshotCodecError::Workspace => BundleError::Workspace,
        _ => BundleError::Dependencies,
    }
}
