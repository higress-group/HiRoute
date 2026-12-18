use super::*;
use hiroute_integrations::{ModelDirectoryTransportV1, NATIVE_MODEL_CONNECTION_CANDIDATE_CAPACITY};

#[derive(Default)]
pub(super) struct ProviderInputs(Mutex<BTreeMap<String, ProtectedSecret>>);

impl EnterpriseProvider {
    pub(crate) fn register_input(
        &self,
        candidate: ComputeCandidateRefV2,
        secret: ProtectedSecret,
    ) -> Result<(), String> {
        self.secrets
            .as_ref()
            .ok_or("protected provider input unavailable")?;
        self.check_slots
            .while_input_idle(&candidate.candidate_ref, || {
                self.inputs.register(&self.checks, &candidate, secret)
            })
    }

    pub(crate) fn release_input(&self, id: &str) -> Result<(), String> {
        self.secrets
            .as_ref()
            .ok_or("protected provider input unavailable")?;
        self.inputs
            .release(&self.checks, &self.saved_check_proofs, id)
    }
}

impl ProviderInputs {
    fn register<T: ModelDirectoryTransportV1>(
        &self,
        checks: &ProviderChecks<T>,
        candidate: &ComputeCandidateRefV2,
        secret: ProtectedSecret,
    ) -> Result<(), String> {
        candidate
            .validate_shape()
            .map_err(|_| "protected provider input invalid")?;
        if candidate.candidate_revision != 1
            || !candidate.candidate_ref.starts_with("candidate/native/")
            || candidate.candidate_ref.len() > 256
            || candidate.candidate_ref.contains('\0')
            || secret.expose().len() > 32 * 1024
        {
            return Err("protected provider input invalid".into());
        }
        let mut inputs = self
            .0
            .lock()
            .map_err(|_| "protected provider input unavailable")?;
        if inputs.len() >= NATIVE_MODEL_CONNECTION_CANDIDATE_CAPACITY
            || inputs.contains_key(&candidate.candidate_ref)
        {
            return Err("protected provider input duplicate or full".into());
        }
        checks
            .reserve_candidate_ref(candidate)
            .map_err(|_| "protected provider input invalid")?;
        inputs.insert(candidate.candidate_ref.clone(), secret);
        Ok(())
    }

    fn release<T: ModelDirectoryTransportV1>(
        &self,
        checks: &ProviderChecks<T>,
        saved_check_proofs: &Mutex<BTreeMap<String, save::SavedCheckProof>>,
        id: &str,
    ) -> Result<(), String> {
        let mut inputs = self
            .0
            .lock()
            .map_err(|_| "protected provider input unavailable")?;
        if inputs.contains_key(id) {
            let mut proofs = saved_check_proofs
                .lock()
                .map_err(|_| "protected provider input unavailable")?;
            checks
                .release_protected_candidate_ref(id)
                .map_err(|_| "protected provider input unavailable")?;
            proofs.remove(id);
            inputs.remove(id);
        }
        Ok(())
    }

    fn read(&self, id: &str) -> PortResult<ProtectedSecret> {
        self.0
            .lock()
            .map_err(|_| unavailable())?
            .get(id)
            .map(|s| ProtectedSecret::new(s.expose().to_vec()).map_err(|_| unavailable()))
            .transpose()?
            .ok_or_else(unavailable)
    }
}

impl ProtectedInputPort for EnterpriseProvider {
    fn read_secret(&self, id: &str) -> PortResult<ProtectedSecret> {
        self.inputs.read(id)
    }

    fn validate_discovery_evidence(&self, _: &str, _: &CanonicalDigest) -> PortResult<()> {
        // Fresh management accepts protected manual Native inputs only. It does
        // not adopt a workstation scanner's evidence or external descriptor.
        Err(unavailable())
    }
}
fn unavailable() -> PortError {
    PortError::new(PortErrorCode::Unavailable, "management.provider.input")
}

#[cfg(test)]
mod tests {
    use super::*;
    use hiroute_application::compute_management::ProtectedInputSourceDescriptorV1;
    use hiroute_integrations::{
        ModelConnectionBaseKindV1, ModelConnectionProbeCancellationV1,
        ModelConnectionProbeCredentialV1, ModelDirectoryHttpResponseV1,
        ModelDirectoryTransportErrorV1, NativeConnectionProvenanceInputV1,
        NativeConnectionQualificationV1, NativeModelConnectionDraftV1,
        NativeModelConnectionNetworkContextV1, NativeModelDeclarationV1,
        NormalizedModelConnectionTargetV1,
    };
    use std::time::Duration;

    struct Directory;

    impl ModelDirectoryTransportV1 for Directory {
        fn get(
            &self,
            _: &NormalizedModelConnectionTargetV1,
            _: Option<&str>,
            credential: Option<ModelConnectionProbeCredentialV1<'_>>,
            _: Duration,
            _: usize,
        ) -> Result<ModelDirectoryHttpResponseV1, ModelDirectoryTransportErrorV1> {
            assert!(credential.is_some());
            Ok(ModelDirectoryHttpResponseV1 {
                status: 200,
                body: br#"{"data":[{"id":"model"}]}"#.to_vec(),
                truncated: false,
            })
        }
    }

    fn draft(input: &ComputeCandidateRefV2) -> NativeModelConnectionDraftV1 {
        NativeModelConnectionDraftV1 {
            display_template_id: None,
            inference_model_id: None,
            candidate_ref: Some(input.candidate_ref.clone()),
            lineage_ref: "lineage/native/test".into(),
            trusted_lineage_digest: None,
            display_name: "Native test".into(),
            existing_source_id: None,
            edit_revision: 1,
            check_id: "check/native".into(),
            base_url: "https://provider.invalid/v1".into(),
            base_kind: ModelConnectionBaseKindV1::ApiRoot,
            request_path_override: None,
            inventory_path_override: Some("/v1/models".into()),
            protocol: UpstreamProtocol::Responses,
            protocol_profile_id: "profile/custom/responses".into(),
            protocol_profile_revision: 1,
            protocol_header_semantics: GatewayHeaderSemanticsV1 {
                content_type: "application/json".into(),
                required_headers: Vec::new(),
                forbidden_forward_headers: Vec::new(),
            },
            authentication: GatewayAuthenticationSemanticsV1::Bearer,
            additional_native_endpoints: Vec::new(),
            provenance: NativeConnectionProvenanceInputV1::UserConfigured {
                configuration_revision: 1,
            },
            qualification: NativeConnectionQualificationV1 {
                free_access: None,
                evidence_ref: None,
            },
            runtime_fallback_denied_model_ids: Default::default(),
            models: vec![NativeModelDeclarationV1 {
                upstream_model_id: "model".into(),
                display_name: "Model".into(),
                catalog_configuration_id: None,
                membership: ComputeModelMembershipV2::UserDeclared,
                capabilities: Default::default(),
            }],
        }
    }

    #[test]
    fn protected_input_checks_release_capacity_and_reject_retired_refs() {
        let inputs = ProviderInputs::default();
        let proofs = Mutex::default();
        let checks = ProviderChecks::new(TrustedComputeCandidateRegistry::new(), Directory)
            .with_candidate_eviction();
        let registry = NativeNetworkRegistryV1::new(Err(NativeNetworkErrorV1::InvalidEnvironment));
        let context = NativeModelConnectionNetworkContextV1 {
            snapshot: registry.pin().unwrap(),
            edit: NativeNetworkEditV1 {
                expected_network_revision: 0,
                policy: NativeNetworkPolicyV1::Direct,
            },
        };
        let secret = || ProtectedSecret::new(b"fixture-key".to_vec()).unwrap();
        for cycle in 0..300 {
            let input = ComputeCandidateRefV2 {
                candidate_ref: format!("candidate/native/input-{cycle}"),
                candidate_revision: 1,
            };
            inputs.register(&checks, &input, secret()).unwrap();
            let stored = inputs.read(&input.candidate_ref).unwrap();
            let credential = || NativeModelConnectionCredentialV1::Protected {
                descriptor: ProtectedInputSourceDescriptorV1::ManualInput,
                input_slot: input.candidate_ref.clone(),
                secret: &stored,
            };
            let cancellation = ModelConnectionProbeCancellationV1::default();
            let result = checks
                .check_with_network(draft(&input), credential(), &cancellation, context.clone())
                .unwrap();
            assert!(result.failure.is_none());
            assert!(
                result
                    .check
                    .candidate
                    .models
                    .iter()
                    .any(|model| model.selectable)
            );
            let checked = result.check.candidate.candidate;
            assert!(
                checks
                    .candidate_port()
                    .get_compute_candidate(&checked)
                    .is_ok()
            );
            assert!(checks.network_check_evidence(&checked).is_ok());

            inputs
                .release(&checks, &proofs, &input.candidate_ref)
                .unwrap();
            assert!(inputs.read(&input.candidate_ref).is_err());
            assert!(
                checks
                    .candidate_port()
                    .get_compute_candidate(&checked)
                    .is_err()
            );
            assert!(checks.network_check_evidence(&checked).is_err());
            assert!(inputs.register(&checks, &input, secret()).is_err());
            assert!(
                checks
                    .check_with_network(draft(&input), credential(), &cancellation, context.clone())
                    .is_err()
            );
        }
        assert!(
            inputs
                .register(
                    &checks,
                    &ComputeCandidateRefV2 {
                        candidate_ref: "candidate/native/input-0".into(),
                        candidate_revision: 1,
                    },
                    secret()
                )
                .is_err()
        );
    }
}
