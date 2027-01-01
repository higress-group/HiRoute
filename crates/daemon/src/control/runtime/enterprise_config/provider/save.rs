//! Admission for checked Native candidates on the existing management writer.
use super::*;
use hiroute_application::compute_management::{
    ComputeCredentialBindingV2, ProtectedInputSourceDescriptorV1,
};
use hiroute_application::{PreparedTransactionV1, TransactionError};
use hiroute_domain::COMPUTE_MANAGEMENT_CHANGE_SCHEMA_V2;
use hiroute_integrations::{NATIVE_MODEL_CONNECTION_CANDIDATE_CAPACITY, native_network_route_view};
use hiroute_management_storage::repository::PgControlRepository;
use serde_json::Value;

#[derive(Clone, Eq, PartialEq)]
pub(super) struct SavedCheckProof {
    candidate_revision: u64,
    source_id: String,
    source_digest: CanonicalDigest,
    protected_fingerprint: Option<CanonicalDigest>,
}

struct CandidateSaveFence {
    candidate: ComputeCandidateRefV2,
    network: NativeNetworkCheckEvidenceV1,
    saved: Option<SavedCheckProof>,
}

impl EnterpriseProvider {
    /// Register authority from the same saved source and protected bytes used by the check.
    pub(super) fn record_saved_check(
        &self,
        checked: &ModelConnectionCheckViewV2,
        source: &ComputeManagementSourceV2,
        protected_input: Option<&ProtectedSecret>,
    ) -> Result<(), Error> {
        if checked.failure.is_some()
            || checked.check.reachability == ModelConnectionReachabilityV1::TransportFailed
            || checked.check.authentication == ModelConnectionAuthenticationStatusV1::Rejected
            || !checked
                .check
                .candidate
                .models
                .iter()
                .any(|model| model.selectable)
        {
            return Ok(());
        }
        let candidate = &checked.check.candidate.candidate;
        let facts = self
            .checks
            .candidate_port()
            .resolve_compute_candidate(candidate)
            .map_err(map_port)?;
        if !source.provenance.is_native()
            || facts.producer != ComputeCandidateProducerV2::Native
            || facts.existing_source_id.as_deref() != Some(source.source_id.as_str())
            || facts.trusted_lineage_digest.as_ref() != Some(&source.lineage_digest)
            || checked.network.policy != NativeNetworkPolicyV1::Direct
            || checked.network.expected_network_revision == 0
        {
            return Err(Error::Conflict);
        }
        let protected_fingerprint = match (&facts.credential_binding, protected_input) {
            (
                ComputeCredentialBindingV2::NativeSaved { .. } | ComputeCredentialBindingV2::None,
                None,
            ) => None,
            (
                ComputeCredentialBindingV2::NativeProtected {
                    descriptor: ProtectedInputSourceDescriptorV1::ManualInput,
                    input_slot,
                },
                Some(secret),
            ) if input_slot == &candidate.candidate_ref => Some(
                self.require_provider()?
                    .fingerprint(secret)
                    .map_err(map_port)?,
            ),
            _ => return Ok(()),
        };
        let proof = SavedCheckProof {
            candidate_revision: candidate.candidate_revision,
            source_id: source.source_id.clone(),
            source_digest: source.digest().map_err(|_| Error::Corrupt)?,
            protected_fingerprint,
        };
        let mut proofs = self
            .saved_check_proofs
            .lock()
            .map_err(|_| Error::Unavailable)?;
        // Release takes the proof lock before revoking network evidence. A check that
        // lost its input or was evicted cannot leave a new proof after that cleanup.
        self.checks
            .network_check_evidence(candidate)
            .map_err(|_| Error::Conflict)?;
        if let Some(previous) = proofs.get(&candidate.candidate_ref)
            && previous.candidate_revision >= candidate.candidate_revision
        {
            return if previous == &proof {
                Ok(())
            } else {
                Err(Error::Conflict)
            };
        }
        if !proofs.contains_key(&candidate.candidate_ref)
            && proofs.len() >= NATIVE_MODEL_CONNECTION_CANDIDATE_CAPACITY
        {
            proofs.retain(|id, proof| {
                self.checks
                    .network_check_evidence(&ComputeCandidateRefV2 {
                        candidate_ref: id.clone(),
                        candidate_revision: proof.candidate_revision,
                    })
                    .is_ok()
            });
            if proofs.len() >= NATIVE_MODEL_CONNECTION_CANDIDATE_CAPACITY {
                return Err(Error::Conflict);
            }
        }
        proofs.insert(candidate.candidate_ref.clone(), proof);
        Ok(())
    }

    pub(super) fn preview_candidate_save(
        &self,
        change: Value,
        network: Option<NativeNetworkEditV1>,
    ) -> Result<ComputeSavePreviewV2, Error> {
        if !matches!(
            schema(&change),
            Some(COMPUTE_MANAGEMENT_CHANGE_SCHEMA_V2 | COMPUTE_MANAGEMENT_CHANGE_SCHEMA_V3)
        ) {
            return Err(Error::Invalid);
        }
        let planner = self.planner()?;
        let base = saved_compute_change(change.clone()).map_err(|_| Error::Invalid)?;
        let fence = self.candidate_save_fence(&base, network.as_ref())?;
        let preview = match network {
            Some(edit) => planner.preview_network(change, edit),
            None => planner.preview_saved_state(change),
        }
        .map_err(map_planning)?;
        self.validate_candidate_plan(&fence, preview.plan())?;
        Ok(preview.result)
    }

    pub(super) fn prepare_candidate_save(
        &self,
        request: ComputeConnectionApplyRequestV1,
    ) -> Result<PreparedTransactionV1, Error> {
        let state = &request.spec.desired_state;
        let network = match schema(state) {
            Some(COMPUTE_MANAGEMENT_CHANGE_SCHEMA_V2 | COMPUTE_MANAGEMENT_CHANGE_SCHEMA_V3) => None,
            Some(COMPUTE_MANAGEMENT_CHANGE_SCHEMA_V4)
                if !is_legacy_subscription_api_change(state) =>
            {
                // V4 preview takes an edit. The accepted spec carries the sealed before/after.
                let mutation: NativeNetworkMutationV1 =
                    serde_json::from_value(state["network"].clone()).map_err(|_| Error::Invalid)?;
                Some(NativeNetworkEditV1 {
                    expected_network_revision: mutation
                        .before
                        .as_ref()
                        .map_or(0, |r| r.network_revision),
                    policy: mutation.after.ok_or(Error::Invalid)?.policy,
                })
            }
            _ => return Err(Error::Unavailable),
        };
        let change = saved_compute_change(state.clone()).map_err(|_| Error::Invalid)?;
        let fence = self.candidate_save_fence(&change, network.as_ref())?;
        let planner = self.planner()?;
        let preview = planner
            .preview_saved_state(state.clone())
            .map_err(map_planning)?;
        self.validate_candidate_plan(&fence, preview.plan())?;
        let prepared = preview.into_prepared_apply(request).map_err(map_planning)?;
        let checks = Arc::clone(&self.checks);
        let repository = self.config.repository.clone();
        Ok(prepared.with_current_facts_check(move || {
            if let Some(proof) = &fence.saved {
                fence
                    .validate_saved_source(&repository, proof)
                    .map_err(|_| TransactionError::ChangePreviewStale)?;
            }
            checks
                .candidate_port()
                .resolve_compute_candidate(&fence.candidate)
                .map_err(|_| TransactionError::ChangePreviewStale)?;
            if checks
                .network_check_evidence(&fence.candidate)
                .as_ref()
                .ok()
                != Some(&fence.network)
            {
                return Err(TransactionError::ChangePreviewStale);
            }
            Ok(())
        }))
    }

    fn candidate_save_fence(
        &self,
        change: &ComputeManagementChangeV2,
        edit: Option<&NativeNetworkEditV1>,
    ) -> Result<CandidateSaveFence, Error> {
        let ComputeManagementSubjectV2::Candidate { candidate } = &change.subject else {
            return Err(Error::Unavailable);
        };
        if edit.is_some_and(|edit| edit.policy != NativeNetworkPolicyV1::Direct) {
            return Err(Error::Unavailable);
        }
        let facts = self
            .checks
            .candidate_port()
            .resolve_compute_candidate(candidate)
            .map_err(map_port)?;
        if facts.producer != ComputeCandidateProducerV2::Native {
            return Err(Error::Unavailable);
        }
        let saved = facts
            .existing_source_id
            .as_ref()
            .map(|source_id| {
                self.saved_check_proofs
                    .lock()
                    .map_err(|_| Error::Unavailable)?
                    .get(&candidate.candidate_ref)
                    .filter(|proof| {
                        proof.candidate_revision == candidate.candidate_revision
                            && &proof.source_id == source_id
                    })
                    .cloned()
                    .ok_or(Error::Conflict)
            })
            .transpose()?;
        let network = self
            .checks
            .network_check_evidence(candidate)
            .map_err(|_| Error::Conflict)?;
        if network.policy != NativeNetworkPolicyV1::Direct
            || network.route.failure.is_some()
            || native_direct_route(&network.route.destination)? != network.route
            || edit.is_some_and(|edit| {
                edit.expected_network_revision != network.expected_network_revision
            })
        {
            return Err(Error::Conflict);
        }
        let fence = CandidateSaveFence {
            candidate: candidate.clone(),
            network,
            saved,
        };
        if let Some(proof) = &fence.saved {
            fence.validate_saved_source(&self.config.repository, proof)?;
            if change
                .edit
                .as_ref()
                .is_some_and(|edit| !matches!(edit, ComputeManagementEditV1::Rename { .. }))
                || !saved_key_edit_is_checked(change, proof, candidate)
            {
                return Err(Error::Invalid);
            }
        } else if fence.network.expected_network_revision != 0 {
            return Err(Error::Conflict);
        }
        Ok(fence)
    }

    fn validate_candidate_plan(
        &self,
        fence: &CandidateSaveFence,
        plan: &TransactionPlanV1,
    ) -> Result<(), Error> {
        let mutation: ComputeManagementMutation =
            serde_json::from_value(plan.control()["compute_management_mutation"].clone())
                .map_err(|_| Error::Corrupt)?;
        let Some(proof) = &fence.saved else {
            // Matching a lineage alone must not turn a fresh check into saved edit authority.
            return if mutation.expected().is_none() {
                Ok(())
            } else {
                Err(Error::Conflict)
            };
        };
        let before = mutation.expected().ok_or(Error::Conflict)?;
        let after = mutation.desired().ok_or(Error::Invalid)?;
        if before.source_id != proof.source_id
            || before.digest().map_err(|_| Error::Corrupt)? != proof.source_digest
            || before.source_id != after.source_id
            || before.lineage_digest != after.lineage_digest
        {
            return Err(Error::Conflict);
        }
        if !same_source_kind(&before.provenance, &after.provenance)
            || !retains_model_bindings(before, after)
            || !preserves_source_state(before.state, after.state)
            || mutation.preferences().is_some_and(|(old, new)| old != new)
        {
            return Err(Error::Invalid);
        }
        match (plan.secrets(), &proof.protected_fingerprint) {
            ([], None) => {}
            ([secret], Some(fingerprint))
                if secret.kind() == SecretMutationKind::Upsert
                    && secret.input_slot() == Some(fence.candidate.candidate_ref.as_str())
                    && secret.fingerprint() == Some(fingerprint) => {}
            _ => return Err(Error::Conflict),
        }
        let transport_changed = before.target != after.target
            || before.authentication != after.authentication
            || before.additional_native_endpoints != after.additional_native_endpoints;
        let recheck_destination_changed = recheck_route(before) != recheck_route(after);
        if (transport_changed || recheck_destination_changed)
            && before.credentials.iter().any(|key| {
                !plan.secrets().iter().any(|secret| {
                    secret.credential().credential_id() == key.key_id
                        && secret
                            .fingerprint()
                            .is_some_and(|fingerprint| fingerprint != &key.fingerprint)
                })
            })
        {
            // The general planner can rebind a stored key. A reconnect here may only use
            // newly supplied material for a changed destination or authentication boundary.
            return Err(Error::Conflict);
        }
        if transport_changed
            || enabled_key_ids(before).ne(enabled_key_ids(after))
            || registered_provenance_changed(before, after)
            || model_execution_changed(before, after)
        {
            self.require_unreferenced(before)?;
        }
        Ok(())
    }

    fn require_unreferenced(&self, source: &ComputeManagementSourceV2) -> Result<(), Error> {
        if !source.decision_targets.is_empty() {
            return Err(Error::Conflict);
        }
        let repository = &self.config.repository;
        let workspace = repository.workspace();
        let bindings = source
            .models
            .iter()
            .map(|model| model.binding_id.clone())
            .collect::<Vec<_>>();
        if !repository
            .compute_management_references(workspace, &bindings)
            .map_err(map_port)?
            .is_empty()
        {
            return Err(Error::Conflict);
        }
        if let Some(publication) = self
            .config
            .active_publication(workspace)
            .map_err(map_port)?
        {
            let view = publication.gateway_snapshot().map_err(|_| Error::Corrupt)?;
            let referenced =
                view.aliases
                    .iter()
                    .flat_map(|alias| &alias.candidates)
                    .any(|candidate| {
                        bindings.contains(
                            candidate
                                .source_binding_id
                                .as_ref()
                                .unwrap_or(&candidate.stable_target_key),
                        ) || candidate
                            .pricing_identity
                            .as_ref()
                            .is_some_and(|identity| identity.source_id == source.source_id)
                    });
            if referenced {
                return Err(Error::Conflict);
            }
        }
        Ok(())
    }
}

impl CandidateSaveFence {
    fn validate_saved_source(
        &self,
        repository: &PgControlRepository,
        proof: &SavedCheckProof,
    ) -> Result<(), Error> {
        let (source, network) = repository
            .compute_management_source_with_network(&proof.source_id)
            .map_err(map_port)?
            .ok_or(Error::Conflict)?;
        let network = network.ok_or(Error::Conflict)?;
        if source.digest().map_err(|_| Error::Corrupt)? != proof.source_digest
            || network.policy != NativeNetworkPolicyV1::Direct
            || network.network_revision != self.network.expected_network_revision
        {
            return Err(Error::Conflict);
        }
        Ok(())
    }
}

pub(super) fn native_direct_route(url: &str) -> Result<NativeNetworkRouteViewV1, Error> {
    let registry = NativeNetworkRegistryV1::new(Err(NativeNetworkErrorV1::InvalidEnvironment));
    let snapshot = registry.pin().map_err(|_| Error::Unavailable)?;
    native_network_route_view(&snapshot, &NativeNetworkPolicyV1::Direct, url)
        .map_err(|_| Error::Corrupt)
}

fn schema(change: &Value) -> Option<&str> {
    change.get("schema").and_then(Value::as_str)
}

fn saved_key_edit_is_checked(
    change: &ComputeManagementChangeV2,
    proof: &SavedCheckProof,
    candidate: &ComputeCandidateRefV2,
) -> bool {
    match (change.key_edits.as_slice(), &proof.protected_fingerprint) {
        ([], None) => true,
        (
            [
                ComputeKeyEditV2::Add { input_candidate }
                | ComputeKeyEditV2::Replace {
                    input_candidate, ..
                },
            ],
            Some(_),
        ) => input_candidate == candidate,
        _ => false,
    }
}

fn same_source_kind(
    before: &ComputeManagementProvenanceV2,
    after: &ComputeManagementProvenanceV2,
) -> bool {
    match (before, after) {
        (
            ComputeManagementProvenanceV2::UserConfigured { .. },
            ComputeManagementProvenanceV2::UserConfigured { .. },
        ) => true,
        (
            ComputeManagementProvenanceV2::Registered {
                connection_option_id: before,
                ..
            },
            ComputeManagementProvenanceV2::Registered {
                connection_option_id: after,
                ..
            },
        ) => before == after,
        _ => false,
    }
}

fn preserves_source_state(before: MaterializationState, after: MaterializationState) -> bool {
    before == after
        || (before == MaterializationState::NeedsCredential && after == MaterializationState::Ready)
}

fn retains_model_bindings(
    before: &ComputeManagementSourceV2,
    after: &ComputeManagementSourceV2,
) -> bool {
    before.models.len() == after.models.len()
        && before.models.iter().all(|model| {
            after.models.iter().any(|saved| {
                saved.binding_id == model.binding_id
                    && saved.model_ref == model.model_ref
                    && saved.upstream_model_id == model.upstream_model_id
            })
        })
}

fn recheck_route(
    source: &ComputeManagementSourceV2,
) -> Option<(&Option<String>, &GatewayHeaderSemanticsV1)> {
    source.native_recheck.as_ref().map(|descriptor| {
        (
            &descriptor.inventory_path,
            &descriptor.protocol_header_semantics,
        )
    })
}

fn enabled_key_ids(source: &ComputeManagementSourceV2) -> impl Iterator<Item = &str> {
    source.enabled_credentials().map(|key| key.key_id.as_str())
}

fn registered_provenance_changed(
    before: &ComputeManagementSourceV2,
    after: &ComputeManagementSourceV2,
) -> bool {
    matches!(
        before.provenance,
        ComputeManagementProvenanceV2::Registered { .. }
    ) && before.provenance != after.provenance
}

fn model_execution_changed(
    before: &ComputeManagementSourceV2,
    after: &ComputeManagementSourceV2,
) -> bool {
    before.models.iter().any(|old| {
        after
            .models
            .iter()
            .find(|new| new.binding_id == old.binding_id)
            .is_none_or(|new| {
                old.catalog_configuration_id != new.catalog_configuration_id
                    || old.membership != new.membership
                    || old.capabilities != new.capabilities
                    || old.execution_eligible != new.execution_eligible
            })
    })
}
