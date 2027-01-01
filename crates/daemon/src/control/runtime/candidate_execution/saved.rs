//! The same durable registered binding compiles through local and enterprise management.
use super::*;
use hiroute_application::compiler::{FreeCandidateEvidenceV1, OrderingPriceFactV1};
use hiroute_application::control::ControlReadError;
use hiroute_application_api::PlanCandidateUnavailableReasonV1 as UnavailableReason;
use hiroute_domain::PortResult;
use hiroute_domain::{
    ComputeInventorySnapshotV1, ComputeSourceV1, MaterializationState, SourceOrigin,
};

#[derive(Debug)]
pub(in crate::control::runtime) enum SavedCandidateError {
    Unavailable(UnavailableReason),
    Read(ControlReadError),
}
impl From<UnavailableReason> for SavedCandidateError {
    fn from(reason: UnavailableReason) -> Self {
        Self::Unavailable(reason)
    }
}
impl From<ControlReadError> for SavedCandidateError {
    fn from(error: ControlReadError) -> Self {
        Self::Read(error)
    }
}

pub(in crate::control::runtime) struct SavedCandidate {
    pub candidate: CandidateCompilationFactV1,
    pub resolved: ResolvedConnectionOptionV1,
}

pub(in crate::control::runtime) fn materialize_saved_candidate(
    catalog: &TrustedReleaseCatalog,
    source: &ComputeSourceV1,
    binding: SourceBindingV1,
    inventory: &ComputeInventorySnapshotV1,
    skip_owned_binding: bool,
    load_pool: impl FnOnce(&ComputeSourceV1, &SourceBindingV1) -> PortResult<Option<CredentialPoolV1>>,
    cpa_targets: Option<&CpaRoutingBatch<'_>>,
) -> Result<Option<SavedCandidate>, SavedCandidateError> {
    source
        .validate_shape()
        .map_err(|_| ControlReadError::Corrupt)?;
    if !hiroute_domain::valid_upstream_model_id(&binding.upstream_model_id) {
        return Err(UnavailableReason::InvalidModelId.into());
    }
    binding
        .validate_shape()
        .map_err(|_| ControlReadError::Corrupt)?;
    if skip_owned_binding {
        return Ok(None);
    }
    if catalog.validate_source(source, true).is_err()
        || binding.validate(source, catalog.model_data()).is_err()
    {
        // A structurally valid durable projection can legitimately become stale when a
        // newer client-bundled catalog removes or revises its exact connector/model/Offer facts.
        // Exclude only that candidate; persisted corruption was already rejected above.
        return Err(UnavailableReason::CatalogMismatch.into());
    }
    let Some(model) = catalog
        .model_data()
        .model(&binding.model_configuration_id)
        .cloned()
    else {
        return Err(UnavailableReason::CatalogMismatch.into());
    };
    let Some(capability) = catalog
        .model_data()
        .model_endpoint_capabilities
        .iter()
        .find(|capability| capability.capability_id == binding.capability_id)
        .cloned()
    else {
        return Err(UnavailableReason::CatalogMismatch.into());
    };
    let Ok(resolved) = catalog.resolve_connection_option(&source.connection_option_id) else {
        return Err(UnavailableReason::CatalogMismatch.into());
    };
    let Some(protocol_endpoint) = resolved
        .endpoint_profile
        .protocol_endpoints
        .iter()
        .find(|endpoint| endpoint.protocol_endpoint_id == capability.protocol_endpoint_id)
        .cloned()
    else {
        return Err(UnavailableReason::CatalogMismatch.into());
    };
    let Some(offer) = catalog.model_data().offer(&binding.offer_ref) else {
        return Err(UnavailableReason::CatalogMismatch.into());
    };
    // Storage reads are reached only after the saved binding resolves against this catalog.
    let pool = load_pool(source, &binding).map_err(super::super::map_port)?;
    if let Some(pool) = pool.as_ref()
        && (catalog.validate_pool(pool, source).is_err()
            || pool.validate_against_binding(&binding).is_err())
    {
        return Err(UnavailableReason::CredentialUnavailable.into());
    }
    let Some(reasoning) = catalog
        .native_reasoning()
        .iter()
        .find(|reasoning| reasoning.model_configuration_id == binding.model_configuration_id)
        .cloned()
    else {
        return Err(UnavailableReason::CapabilityUnavailable.into());
    };
    let source_state = match resolved.connector.authentication {
        AuthenticationKind::None => source.state,
        _ if source.state == MaterializationState::Disabled => source.state,
        _ if pool
            .as_ref()
            .is_some_and(|pool| pool.credentials.iter().any(|entry| entry.enabled)) =>
        {
            MaterializationState::Ready
        }
        _ => MaterializationState::NeedsCredential,
    };
    let Some(execution) = super::materialize_candidate_execution(
        &resolved,
        &model,
        &capability,
        &protocol_endpoint,
        &reasoning,
        pool.as_ref(),
        cpa_targets,
    ) else {
        let reason = if source.origin == SourceOrigin::Cpa && cpa_targets.is_none() {
            UnavailableReason::RuntimeUnavailable
        } else if source_state == MaterializationState::NeedsCredential {
            UnavailableReason::CredentialUnavailable
        } else {
            UnavailableReason::InvalidConfiguration
        };
        return Err(reason.into());
    };
    // The current catalog keeps configuration-scoped ratings separate. Explicit
    // compilation must not collapse them into this legacy model-level field.
    let rating = None;
    let ordering_price = catalog
        .model_data()
        .price_rates
        .iter()
        .find(|price| {
            price.offer_ref == binding.offer_ref
                && price.model_configuration_id == binding.model_configuration_id
        })
        .map(|price| -> Result<_, ControlReadError> {
            Ok(OrderingPriceFactV1 {
                price_rate_id: price.price_rate_id.clone(),
                price_rate_revision: price.revision,
                offer_ref: price.offer_ref.clone(),
                model_configuration_id: price.model_configuration_id.clone(),
                currency: price.currency.clone(),
                input_micros_per_million: price.input_micros_per_million,
                output_micros_per_million: price.output_micros_per_million,
                frozen_digest: CanonicalDigest::of(price).map_err(|_| ControlReadError::Corrupt)?,
            })
        })
        .transpose()?;
    let free_evidence = if binding.billing_class == hiroute_domain::BillingClass::Free {
        let Some(free) = catalog.model_data().free_offers.iter().find(|free| {
            free.offer_ref == binding.offer_ref
                && free
                    .model_configuration_ids
                    .contains(&binding.model_configuration_id)
        }) else {
            return Ok(None);
        };
        Some(FreeCandidateEvidenceV1 {
            free_offer_id: free.free_offer_id.clone(),
            free_offer_revision: free.revision,
            offer_ref: free.offer_ref.clone(),
            access: free.access,
            evidence_digest: free
                .direct_verification_evidence
                .as_ref()
                .map(|value| CanonicalDigest::of_bytes(value.as_bytes()))
                .unwrap_or_else(|| CanonicalDigest::of_bytes(b"api-key-required")),
        })
    } else {
        None
    };
    let inventory_model_matched = inventory
        .observed_models
        .iter()
        .any(|model| model.upstream_model_id == binding.upstream_model_id);
    let candidate = CandidateCompilationFactV1 {
        authority: hiroute_application::compiler::CandidateFactAuthorityV1::RegisteredCatalog,
        connection_option_id: source.connection_option_id.clone(),
        offer_revision: offer.revision,
        binding,
        model,
        capability,
        protocol_endpoint,
        connector_runtime: execution.connector_runtime,
        operational_target: execution.operational_target,
        native_transport_model: execution.native_transport_model,
        protocol_profiles: execution.protocol_profiles,
        credential_refs: execution.credential_refs,
        credential_destination_ref: None,
        source_state,
        inventory_model_matched,
        reasoning: reasoning.capability,
        rating,
        ordering_price,
        free_evidence,
    };
    Ok(Some(SavedCandidate {
        candidate,
        resolved,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hiroute_domain::{
        ComputeControlProjectionV1, ComputeProjectionExpectationV1, PortError, PortErrorCode,
    };
    use hiroute_integrations::RegisteredComputeDiscoveryFactV1;
    use std::cell::Cell;

    fn projection(catalog: &TrustedReleaseCatalog) -> ComputeControlProjectionV1 {
        let candidate = catalog
            .authorize_compute_discovery(RegisteredComputeDiscoveryFactV1 {
                agent_id: "agent.claude-code".into(),
                scanner_id: "scanner.claude.v1".into(),
                scanner_version: "1".into(),
                discovered_source_ref: "claude/settings/saved-order".into(),
                configuration_revision: 1,
                connection_option_id: "zhipu.coding-plan.cn.v1".into(),
                endpoint_profile_id: "endpoint.zhipu.coding-plan.cn.v1".into(),
                endpoint_profile_revision: 1,
                registered_base_url: "https://open.bigmodel.cn/api/anthropic".into(),
                observed_model_id: "glm-5.3".into(),
                model_configuration_id: "model.zhipu.glm-5.3".into(),
                protected_credential_available: true,
            })
            .unwrap();
        catalog
            .prepare_compute_projection(
                candidate,
                ComputeProjectionExpectationV1 {
                    source_revision: 0,
                    source_digest: None,
                    binding_revision: 0,
                    binding_digest: None,
                    inventory_revision: 0,
                    inventory_digest: None,
                },
                true,
            )
            .unwrap()
            .desired
    }

    #[test]
    fn saved_binding_validation_and_trial_ownership_precede_credential_storage() {
        let catalog = crate::release_catalog::current_fixture_catalog();
        let projection = projection(&catalog);
        let reads = Cell::new(0);
        let read_failure = |_: &ComputeSourceV1, _: &SourceBindingV1| {
            reads.set(reads.get() + 1);
            Err(PortError::new(PortErrorCode::Unavailable, "test.pool.read"))
        };
        let mut invalid = projection.binding.clone();
        invalid.upstream_model_id = "invalid\tmodel".into();
        invalid.revision = 0;
        assert!(matches!(
            materialize_saved_candidate(
                &catalog,
                &projection.source,
                invalid,
                &projection.inventory,
                true,
                read_failure,
                None
            ),
            Err(SavedCandidateError::Unavailable(
                UnavailableReason::InvalidModelId
            ))
        ));
        assert_eq!(reads.get(), 0);
        let mut malformed = projection.binding.clone();
        malformed.revision = 0;
        assert!(matches!(
            materialize_saved_candidate(
                &catalog,
                &projection.source,
                malformed,
                &projection.inventory,
                true,
                read_failure,
                None
            ),
            Err(SavedCandidateError::Read(ControlReadError::Corrupt))
        ));
        assert_eq!(reads.get(), 0);
        let mut stale = projection.binding.clone();
        stale.model_data_bundle_version = "stale-catalog".into();
        assert!(matches!(
            materialize_saved_candidate(
                &catalog,
                &projection.source,
                stale,
                &projection.inventory,
                false,
                read_failure,
                None
            ),
            Err(SavedCandidateError::Unavailable(
                UnavailableReason::CatalogMismatch
            ))
        ));
        assert_eq!(reads.get(), 0);
        assert!(matches!(
            materialize_saved_candidate(
                &catalog,
                &projection.source,
                projection.binding.clone(),
                &projection.inventory,
                true,
                read_failure,
                None
            ),
            Ok(None)
        ));
        assert_eq!(reads.get(), 0);
        assert!(matches!(
            materialize_saved_candidate(
                &catalog,
                &projection.source,
                projection.binding,
                &projection.inventory,
                false,
                read_failure,
                None
            ),
            Err(SavedCandidateError::Read(ControlReadError::Unavailable))
        ));
        assert_eq!(reads.get(), 1);
    }
}
