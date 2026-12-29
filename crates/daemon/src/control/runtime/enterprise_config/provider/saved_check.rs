//! Reconstruct and fence Native rechecks with the persisted source, network and key authority.

use super::{check::RESTRICTED_INFERENCE, *};
use crate::control::runtime::model_connections::{
    error::map_target_error,
    saved::{saved_registered_draft, saved_user_draft},
};
use hiroute_integrations::{
    ModelConnectionTargetInputV1, NativeModelConnectionDraftV1,
    NativeModelConnectionNetworkContextV1, normalize_model_connection_target,
};

impl EnterpriseProvider {
    pub(super) fn saved(
        &self,
        request: SavedModelConnectionCheckRequestV1,
        network_edit: Option<NativeNetworkEditV1>,
    ) -> Result<ModelConnectionCheckViewV2, Error> {
        self.require_provider()?;
        if !request.valid() {
            return Err(Error::Invalid);
        }
        self.with_check(&request.check_id, None, |cancel| {
            let source = self
                .check_source(
                    Some(&request.source_id),
                    Some(request.expected_source_revision),
                )?
                .ok_or(Error::NotFound)?;
            let draft = self.saved_draft(&request, &source)?;
            self.check_draft(draft, None, Some(&source), network_edit, true, cancel)
        })
    }

    pub(super) fn saved_draft(
        &self,
        request: &SavedModelConnectionCheckRequestV1,
        source: &ComputeManagementSourceV2,
    ) -> Result<NativeModelConnectionDraftV1, Error> {
        let candidate = saved_candidate(source)?;
        if request
            .candidate_ref
            .as_ref()
            .is_some_and(|id| id != &candidate.candidate_ref)
        {
            return Err(Error::SavedSourceMismatch);
        }
        let catalog = &self.config.catalog;
        let draft = match &source.provenance {
            ComputeManagementProvenanceV2::Registered { .. } => {
                let preferences = self
                    .config
                    .repository
                    .source_default_preferences(&source.source_id)
                    .map_err(map_port)?;
                saved_registered_draft(request, source, &candidate, catalog, &preferences)?
            }
            ComputeManagementProvenanceV2::UserConfigured { .. } => {
                saved_user_draft(request, source, Some(catalog))?
            }
            ComputeManagementProvenanceV2::ConnectorOwned { .. } => return Err(Error::Invalid),
        };
        Ok(draft)
    }

    pub(super) fn check_source(
        &self,
        id: Option<&str>,
        expected_revision: Option<u64>,
    ) -> Result<Option<ComputeManagementSourceV2>, Error> {
        let id = match (id, expected_revision) {
            (None, None) => return Ok(None),
            (Some(id), Some(1..))
                if !id.is_empty() && id.trim() == id && id.len() <= 256 && !id.contains('\0') =>
            {
                id
            }
            _ => return Err(Error::Invalid),
        };
        let source = self
            .config
            .repository
            .compute_management_source(id)
            .map_err(map_port)?
            .ok_or(Error::NotFound)?;
        source.validate().map_err(|_| Error::Corrupt)?;
        if Some(source.revision) != expected_revision {
            return Err(Error::Conflict);
        }
        if !source.provenance.is_native() {
            return Err(Error::Invalid);
        }
        Ok(Some(source))
    }

    pub(super) fn check_source_is_current(
        &self,
        source: &ComputeManagementSourceV2,
    ) -> Result<(), Error> {
        let actual = self
            .config
            .repository
            .compute_management_source(&source.source_id)
            .map_err(map_port)?;
        if actual.as_ref() != Some(source) {
            return Err(Error::Conflict);
        }
        Ok(())
    }

    pub(super) fn check_network(
        &self,
        source: Option<&ComputeManagementSourceV2>,
        edit: Option<NativeNetworkEditV1>,
    ) -> Result<NativeModelConnectionNetworkContextV1, Error> {
        let registry = NativeNetworkRegistryV1::new(Err(NativeNetworkErrorV1::InvalidEnvironment));
        let mut revision = 0;
        if let Some(source) = source {
            let record = self
                .config
                .repository
                .native_source_network(&source.source_id)
                .map_err(map_port)?
                .ok_or(Error::Unavailable)?;
            record.validate_for(source).map_err(|_| Error::Corrupt)?;
            if record.policy != NativeNetworkPolicyV1::Direct {
                return Err(Error::Unavailable);
            }
            revision = record.network_revision;
            let entry = NativeNetworkRegistryEntryV1::for_source(source, record)
                .map_err(|_| Error::Corrupt)?;
            registry.initialize([entry]).map_err(|_| Error::Corrupt)?;
        }
        let edit = edit.unwrap_or(NativeNetworkEditV1 {
            expected_network_revision: revision,
            policy: NativeNetworkPolicyV1::Direct,
        });
        if edit.expected_network_revision != revision {
            return Err(Error::Conflict);
        }
        if edit.policy != NativeNetworkPolicyV1::Direct {
            return Err(Error::Unavailable);
        }
        Ok(NativeModelConnectionNetworkContextV1 {
            snapshot: registry.pin().map_err(|_| Error::Unavailable)?,
            edit,
        })
    }

    pub(super) fn resolve_check_key(
        &self,
        source: &ComputeManagementSourceV2,
        key: &ComputeManagedCredentialV2,
        destination: &str,
    ) -> Result<ProtectedSecret, Error> {
        let subject = VerifiedSecretSubjectV1::from_authenticated_transport(
            "hirouted",
            format!("source/{}", source.source_id),
        )
        .map_err(|_| Error::Corrupt)?;
        let secrets = self.require_provider()?;
        let secret = secrets
            .resolve_secret(
                &subject,
                &key.credential,
                "provider-auth",
                destination,
                key.credential.generation(),
            )
            .map_err(|error| match error.code {
                PortErrorCode::NotFound => Error::ActionRequired,
                PortErrorCode::PermissionDenied | PortErrorCode::InvalidData => {
                    Error::SavedSourceMismatch
                }
                _ => map_port(error),
            })?;
        if secrets.fingerprint(&secret).map_err(map_port)? != key.fingerprint {
            return Err(Error::Corrupt);
        }
        Ok(secret)
    }

    pub(super) fn confirm_inference_scope(
        &self,
        source: &ComputeManagementSourceV2,
        network_revision: u64,
    ) -> PortResult<()> {
        let repository = &self.config.repository;
        if repository
            .native_source_network(&source.source_id)?
            .is_none_or(|record| {
                record.network_revision != network_revision
                    || record.policy != NativeNetworkPolicyV1::Direct
                    || record.validate_for(source).is_err()
            })
            || repository
                .compute_management_source(&source.source_id)?
                .as_ref()
                != Some(source)
        {
            return Err(PortError::new(
                PortErrorCode::Conflict,
                "management.provider.inference_scope_changed",
            ));
        }
        Ok(())
    }

    pub(super) fn admit_check_inference(
        &self,
        source: &ComputeManagementSourceV2,
        key_id: &str,
    ) -> PortResult<()> {
        // The enterprise read adapter has no budget reservation/settlement authority.
        let bindings = self
            .config
            .repository
            .key_budget_bindings(&source.source_id)?;
        if bindings.contains_key(key_id) {
            return Err(PortError::new(
                PortErrorCode::PermissionDenied,
                RESTRICTED_INFERENCE,
            ));
        }
        Ok(())
    }
}

pub(super) fn saved_candidate(
    source: &ComputeManagementSourceV2,
) -> Result<ComputeCandidateRefV2, Error> {
    let candidate = ComputeCandidateRefV2 {
        candidate_ref: source.last_candidate_ref.clone(),
        candidate_revision: source.last_candidate_revision,
    };
    candidate.validate_shape().map_err(|_| Error::Corrupt)?;
    Ok(candidate)
}

/// The inference target identity covers the request path/profile, but excludes directory
/// routing and header semantics. Bind those and all additional endpoints before leasing a key.
pub(in crate::control::runtime) fn checked_destination(
    source: &ComputeManagementSourceV2,
    draft: &NativeModelConnectionDraftV1,
) -> Result<Option<String>, Error> {
    Ok(checked_target(source, draft)?.map(|(_, destination)| destination))
}

pub(super) fn checked_target(
    source: &ComputeManagementSourceV2,
    draft: &NativeModelConnectionDraftV1,
) -> Result<
    Option<(
        hiroute_integrations::NormalizedModelConnectionTargetV1,
        String,
    )>,
    Error,
> {
    let normalized = normalize_model_connection_target(ModelConnectionTargetInputV1 {
        base_url: &draft.base_url,
        base_kind: draft.base_kind,
        protocol: draft.protocol,
        request_path_override: draft.request_path_override.as_deref(),
        inventory_path_override: draft.inventory_path_override.as_deref(),
        protocol_profile_id: &draft.protocol_profile_id,
        protocol_profile_revision: draft.protocol_profile_revision,
        protocol_header_semantics: &draft.protocol_header_semantics,
        authentication: &draft.authentication,
    })
    .map_err(map_target_error)?;
    let target = normalized.candidate_target.clone();
    let destination = ComputeManagementTargetV2 {
        scheme: target.scheme,
        authority: target.authority,
        port: target.port,
        request_path: target.request_path,
        upstream_protocol: target.upstream_protocol,
        protocol_profile_id: target.protocol_profile_id,
        protocol_profile_revision: target.protocol_profile_revision,
    };
    if destination != source.target
        || draft.authentication != source.authentication
        || source.native_recheck.as_ref().is_none_or(|descriptor| {
            descriptor.inventory_path != normalized.inventory_path
                || descriptor.protocol_header_semantics != draft.protocol_header_semantics
        })
        || draft.additional_native_endpoints.len() != source.additional_native_endpoints.len()
        || source
            .additional_native_endpoints
            .iter()
            .any(|endpoint| !draft.additional_native_endpoints.contains(endpoint))
    {
        return Ok(None);
    }
    destination
        .credential_destination()
        .map(|destination| Some((normalized, destination)))
        .map_err(|_| Error::Corrupt)
}
