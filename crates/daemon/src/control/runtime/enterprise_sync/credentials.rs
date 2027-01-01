//! Exact configured generations and transport authority; never select by a name prefix.
use super::{inputs::Inputs, *};
use hiroute_domain::*;
use std::collections::BTreeMap;

pub(super) fn decision_binding(
    mode: &ComplexityClassifierModeV1,
) -> PortResult<Option<DecisionCredentialBindingV1>> {
    match mode {
        ComplexityClassifierModeV1::LocalRules
        | ComplexityClassifierModeV1::DecisionService { .. } => Ok(None),
        ComplexityClassifierModeV1::DecisionServiceV2 { service } => {
            DecisionCredentialBindingV1::for_service(service)
                .map_err(|_| invalid("snapshot.decision.binding"))
        }
        ComplexityClassifierModeV1::DecisionServiceV3 { service } => {
            DecisionCredentialBindingV1::for_connection(
                &service.id,
                service.revision,
                &service.connection,
            )
            .map_err(|_| invalid("snapshot.decision.binding"))
        }
    }
}

pub(super) fn header(mode: &ComplexityClassifierModeV1) -> Option<&ClassifierAuthHeaderV1> {
    match mode {
        ComplexityClassifierModeV1::LocalRules => None,
        ComplexityClassifierModeV1::DecisionService { service } => service.connection.transport().2,
        ComplexityClassifierModeV1::DecisionServiceV2 { service } => {
            service.connection.transport().2
        }
        ComplexityClassifierModeV1::DecisionServiceV3 { service } => {
            service.connection.transport().2
        }
    }
}

// Source validation binds vector positions to administrator-selected ordinals.
// Preserve that order independently of the globally sorted material table.
fn decision_membership(source: &ComputeManagementSourceV2) -> v1::DecisionSourceCredentials {
    v1::DecisionSourceCredentials {
        source_id: source.source_id.clone(),
        source_lineage_digest: source.lineage_digest.to_string(),
        credential_refs: source
            .credentials
            .iter()
            .filter(|key| key.enabled)
            .map(|key| key.key_id.clone())
            .collect(),
    }
}

pub(super) struct Materials {
    values: BTreeMap<(String, String, u64), v1::CredentialLease>,
    pub decisions: BTreeMap<String, v1::DecisionSourceCredentials>,
    material_cache: BTreeMap<
        (String, u64, CanonicalDigest),
        hiroute_management_storage::snapshot::ProtectedCredentialMaterial,
    >,
}

impl Materials {
    pub fn capture(service: &ManagementSync, inputs: &Inputs, now: u64) -> PortResult<Self> {
        let mut result = Self {
            values: BTreeMap::new(),
            decisions: BTreeMap::new(),
            material_cache: BTreeMap::new(),
        };
        let mut compiled_sources = BTreeMap::new();
        for candidate in &inputs.candidates {
            let source_id = inputs.source_id(candidate)?;
            let binding = candidate
                .source_binding_id
                .as_deref()
                .unwrap_or(&candidate.stable_target_key);
            if candidate.connector_runtime != ConnectorRuntimeKind::BuiltinNative {
                return Err(unavailable(
                    "snapshot.connector.external_runtime_unavailable",
                ));
            }
            if let Some(source) = inputs
                .management
                .sources
                .iter()
                .find(|source| source.source_id == source_id)
            {
                if candidate.pricing_identity.as_ref().is_some_and(|identity| {
                    identity.source_identity_digest != source.lineage_digest
                }) {
                    return Err(invalid("snapshot.source.lineage"));
                }
                let facts = match compiled_sources.entry(source.source_id.as_str()) {
                    std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::btree_map::Entry::Vacant(entry) => entry.insert(
                        hiroute_application::compute_management::compile_compute_management_source(
                            source,
                        )
                        .map_err(|_| unavailable("snapshot.source.not_ready"))?,
                    ),
                };
                let fact = facts
                    .iter()
                    .find(|fact| fact.binding_id == binding)
                    .ok_or_else(|| unavailable("snapshot.source.model_missing"))?;
                let expected=match &fact.provenance{
                    ComputeManagementProvenanceV2::Registered{..} if fact.eligibility!=hiroute_application::compute_management::ComputeManagementEligibilityV2::RuntimeQualified=>super::super::candidate_execution::materialize_registered_management_candidate(fact,&service.catalog),
                    _=>super::super::candidate_execution::materialize_management_candidate(fact,Some(&service.catalog)),
                }.ok_or_else(||unavailable("snapshot.source.execution_missing"))?;
                validate_target(candidate, &expected)?;
                for key in source.credentials.iter().filter(|key| key.enabled) {
                    if !candidate.credential_refs.contains(&key.key_id) {
                        continue;
                    }
                    for auth in candidate.protocol_profiles.iter().map(|profile| {
                        profile
                            .connector
                            .authentication
                            .exact()
                            .ok_or_else(|| invalid("snapshot.authentication.unknown"))
                    }) {
                        result.provider(
                            service,
                            &key.key_id,
                            &key.credential,
                            &key.fingerprint,
                            auth?,
                            now,
                        )?;
                    }
                }
            } else {
                let (source, binding) = inputs
                    .typed
                    .iter()
                    .find(|(source, value)| {
                        source.source_id == source_id && value.binding_id == binding
                    })
                    .ok_or_else(|| unavailable("snapshot.binding.missing"))?;
                // Inventory is advisory to compiler ranking; the transport derives solely
                // from the validated source/catalog/binding/pool, and is compared below.
                let inventory = ComputeInventorySnapshotV1 {
                    source_id: source.source_id.clone(),
                    endpoint_profile_id: source.identity.endpoint_profile_id.clone(),
                    inventory_revision: 1,
                    inventory_digest: CanonicalDigest::of_bytes(b""),
                    observed_models: vec![],
                    captured_at: 0,
                };
                let expected = super::super::candidate_execution::materialize_saved_candidate(
                    &service.catalog,
                    source,
                    binding.clone(),
                    &inventory,
                    false,
                    |_, binding| {
                        Ok(binding
                            .credential_pool_id
                            .as_ref()
                            .and_then(|id| inputs.pools.get(id))
                            .cloned())
                    },
                    None,
                )
                .map_err(|_| unavailable("snapshot.binding.execution"))?
                .ok_or_else(|| unavailable("snapshot.binding.execution"))?;
                validate_target(candidate, &expected.candidate)?;
                if let Some(pool) = binding
                    .credential_pool_id
                    .as_ref()
                    .and_then(|id| inputs.pools.get(id))
                {
                    for key in pool.credentials.iter().filter(|key| key.enabled) {
                        for auth in candidate.protocol_profiles.iter().map(|profile| {
                            profile
                                .connector
                                .authentication
                                .exact()
                                .ok_or_else(|| invalid("snapshot.authentication.unknown"))
                        }) {
                            result.provider(
                                service,
                                key.credential.credential_id(),
                                &key.credential,
                                &key.fingerprint,
                                auth?,
                                now,
                            )?;
                        }
                    }
                }
            }
        }
        for mode in &inputs.classifiers {
            if let Some(header) = header(mode) {
                let material = service.store.header_material(&header.value_secret_ref)?;
                result.insert(v1::CredentialLease {
                    credential_ref: header.value_secret_ref.clone(),
                    key_id: material.reference.credential_id().into(),
                    generation: material.reference.generation(),
                    authorization_header: header.name.to_ascii_lowercase(),
                    authorization_value: material.secret.expose().to_vec(),
                    validity: Some(validity(service, now, material.valid_until_ms)?),
                })?;
            }
            if let Some(binding) = decision_binding(mode)? {
                let source = inputs
                    .management
                    .sources
                    .iter()
                    .find(|source| source.source_id == binding.source_id)
                    .ok_or_else(|| unavailable("snapshot.decision.source_missing"))?;
                source
                    .validate()
                    .map_err(|_| invalid("snapshot.decision.source"))?;
                if source.state != MaterializationState::Ready
                    || source.lineage_digest != binding.source_lineage_digest
                    || !source.decision_targets.iter().any(|target| {
                        target.destination_id == binding.destination_id
                            && target.endpoint == binding.endpoint
                            && target.wire_protocol == binding.wire_protocol
                            && target.consumers.iter().any(|consumer| {
                                consumer.consumer_binding_id == binding.consumer_binding_id
                                    && consumer.service_id == binding.service_id
                                    && consumer.revision == binding.service_revision
                                    && consumer.model == binding.model
                            })
                    })
                {
                    return Err(unavailable("snapshot.decision.authority_missing"));
                }
                for key in source.credentials.iter().filter(|key| key.enabled) {
                    result.provider(
                        service,
                        &key.key_id,
                        &key.credential,
                        &key.fingerprint,
                        &GatewayAuthenticationSemanticsV1::Bearer,
                        now,
                    )?;
                }
                let membership = decision_membership(source);
                if membership.credential_refs.is_empty() {
                    return Err(unavailable("snapshot.decision.credentials_missing"));
                }
                if let Some(previous) = result
                    .decisions
                    .insert(source.source_id.clone(), membership.clone())
                    && previous != membership
                {
                    return Err(invalid("snapshot.decision.membership_ambiguous"));
                }
            }
        }
        Ok(result)
    }

    fn provider(
        &mut self,
        service: &ManagementSync,
        selector: &str,
        reference: &CredentialRefV1,
        fingerprint: &CanonicalDigest,
        auth: &GatewayAuthenticationSemanticsV1,
        now: u64,
    ) -> PortResult<()> {
        if matches!(auth, GatewayAuthenticationSemanticsV1::None) {
            return Ok(());
        }
        let cache_key = (
            reference.credential_id().to_owned(),
            reference.generation(),
            fingerprint.clone(),
        );
        if !self.material_cache.contains_key(&cache_key) {
            let loaded = service
                .store
                .configured_credential_material(reference, fingerprint)?;
            self.material_cache.insert(cache_key.clone(), loaded);
        }
        let material = self
            .material_cache
            .get(&cache_key)
            .expect("populated above");
        let (header, value) = match auth {
            GatewayAuthenticationSemanticsV1::Bearer => {
                let mut value = b"Bearer ".to_vec();
                value.extend_from_slice(material.secret.expose());
                ("authorization".to_owned(), value)
            }
            GatewayAuthenticationSemanticsV1::ApiKeyHeader { header } => (
                header.to_ascii_lowercase(),
                material.secret.expose().to_vec(),
            ),
            GatewayAuthenticationSemanticsV1::None => unreachable!(),
        };
        let valid_until_ms = material.valid_until_ms;
        let lease_validity = validity(service, now, valid_until_ms)?;
        self.insert(v1::CredentialLease {
            credential_ref: selector.into(),
            key_id: reference.credential_id().into(),
            generation: reference.generation(),
            authorization_header: header,
            authorization_value: value,
            validity: Some(lease_validity),
        })
    }

    fn insert(&mut self, value: v1::CredentialLease) -> PortResult<()> {
        let identity = (
            value.credential_ref.clone(),
            value.key_id.clone(),
            value.generation,
        );
        if let Some(previous) = self.values.get(&identity) {
            if previous != &value {
                return Err(invalid("snapshot.credential.transport_ambiguous"));
            }
            return Ok(());
        }
        self.values.insert(identity, value);
        Ok(())
    }
    pub fn into_values(self) -> (Vec<v1::CredentialLease>, Vec<v1::DecisionSourceCredentials>) {
        (
            self.values.into_values().collect(),
            self.decisions.into_values().collect(),
        )
    }
}

fn validity(service: &ManagementSync, now: u64, cap: Option<u64>) -> PortResult<v1::Validity> {
    let expiry = now
        .checked_add(service.policy.credential_ttl_ms)
        .ok_or_else(|| invalid("snapshot.validity.overflow"))?;
    let expiry = cap.map_or(expiry, |cap| cap.min(expiry));
    if expiry <= now {
        return Err(unavailable("snapshot.credential.expired"));
    }
    Ok(v1::Validity {
        issued_at_unix_ms: now.saturating_sub(service.policy.issuance_skew_ms),
        expires_at_unix_ms: expiry,
    })
}

fn validate_target(
    candidate: &GatewayExecutableCandidateV2,
    expected: &hiroute_application::compiler::CandidateCompilationFactV1,
) -> PortResult<()> {
    // A credential-only source revision changes its derived execution model ID.
    // The publication owns that retained ID; compare current source membership
    // and actual wire target without rewriting it to the new derived ID.
    if candidate.native_transport_model != expected.native_transport_model
        || candidate.operational_target != expected.operational_target
        || candidate.credential_refs != expected.credential_refs
        || candidate.connector_runtime != expected.connector_runtime
    {
        return Err(unavailable("snapshot.execution.publication_stale"));
    }
    let destination = expected
        .credential_destination_ref
        .clone()
        .unwrap_or_else(|| format!("connection-option/{}", expected.connection_option_id));
    if candidate.credential_destination_ref != destination {
        return Err(invalid("snapshot.execution.destination"));
    }
    let catalog_identity = matches!(
        expected.authority,
        hiroute_application::compiler::CandidateFactAuthorityV1::RegisteredCatalog
    );
    for profile in &candidate.protocol_profiles {
        let expected = expected
            .protocol_profiles
            .iter()
            .find(|value| {
                value.capability.upstream_protocol == profile.capability.upstream_protocol
                    && value.connector.request_path == profile.connector.request_path
            })
            .ok_or_else(|| unavailable("snapshot.execution.protocol_stale"))?;
        if profile.native_target != expected.native_target
            || profile.connector.authentication != expected.connector.authentication
            || (catalog_identity
                && profile.connector.connector_id != expected.connector.connector_id)
        {
            return Err(unavailable("snapshot.execution.transport_stale"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hiroute_management_storage::test_support as common;

    #[test]
    fn decision_membership_preserves_enabled_source_key_order() {
        let mut source = common::source("decision-order");
        source.authentication = GatewayAuthenticationSemanticsV1::Bearer;
        source.credentials = ["key/z", "key/disabled", "key/a"]
            .into_iter()
            .enumerate()
            .map(|(ordinal, id)| ComputeManagedCredentialV2 {
                key_id: id.into(),
                credential: CredentialRefV1::new(
                    id,
                    format!("source/{}", source.source_id),
                    "hirouted",
                    "provider-auth",
                    source.native_destinations().unwrap(),
                    1,
                )
                .unwrap(),
                fingerprint: CanonicalDigest::of_bytes(id.as_bytes()),
                ordinal: ordinal as u32,
                enabled: ordinal != 1,
            })
            .collect();
        source.validate().unwrap();
        let membership = decision_membership(&source);
        assert_eq!(membership.source_id, source.source_id);
        assert_eq!(
            membership.source_lineage_digest,
            source.lineage_digest.to_string()
        );
        assert_eq!(membership.credential_refs, ["key/z", "key/a"]);
        source.credentials.reverse();
        for (ordinal, key) in source.credentials.iter_mut().enumerate() {
            key.ordinal = ordinal as u32;
        }
        source.validate().unwrap();
        assert_eq!(
            decision_membership(&source).credential_refs,
            ["key/a", "key/z"]
        );
    }
}
