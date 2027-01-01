use super::*;
use hiroute_application::compute_management::{
    project_compute_management_v3, query_compute_management,
};

impl EnterpriseProvider {
    pub(super) fn saved_native_network(
        &self,
        query: NativeSourceNetworkQueryV1,
    ) -> Result<NativeSourceNetworkViewV1, Error> {
        let repository = &self.config.repository;
        let (source, record) = repository
            .compute_management_source_with_network(&query.source_id)
            .map_err(map_port)?
            .ok_or(Error::NotFound)?;
        let record = record.ok_or(Error::NotFound)?;
        if record.policy != NativeNetworkPolicyV1::Direct {
            return Err(Error::Unavailable);
        }
        let routes = std::iter::once(&source.target)
            .chain(
                source
                    .additional_native_endpoints
                    .iter()
                    .map(|endpoint| &endpoint.target),
            )
            .map(target_url)
            .chain(
                source
                    .decision_targets
                    .iter()
                    .map(|target| target.endpoint.clone()),
            )
            .map(|url| super::save::native_direct_route(&url))
            .collect::<Result<Vec<_>, _>>()?;
        let decisions = source
            .decision_targets
            .iter()
            .flat_map(|target| &target.consumers)
            .map(|consumer| {
                let service = repository
                    .saved_decision_service(&consumer.service_id, consumer.revision)
                    .map_err(map_port)?
                    .ok_or(Error::Corrupt)?;
                let display_name = match service {
                    DecisionServiceRecord::V1(service) => service.name,
                    DecisionServiceRecord::V2(service) => service.name,
                    DecisionServiceRecord::V3(service) => service.name,
                };
                Ok(NativeNetworkAffectedDecisionV1 {
                    service_id: consumer.service_id.clone(),
                    revision: consumer.revision,
                    display_name,
                    model: consumer.model.clone(),
                })
            })
            .collect::<Result<Vec<_>, Error>>()?;
        Ok(NativeSourceNetworkViewV1 {
            source_id: source.source_id,
            source_revision: source.revision,
            network_revision: record.network_revision,
            policy: record.policy,
            // PG supplies the saved revision. A remote Gateway installation has its own receipt.
            applied_revision: None,
            application_state: NativeNetworkApplicationStateV1::Unavailable,
            operation: None,
            routes,
            decisions,
            models: source
                .models
                .into_iter()
                .map(|model| NativeNetworkAffectedModelV1 {
                    binding_id: model.binding_id,
                    display_name: model.display_name,
                })
                .collect(),
        })
    }

    pub(super) fn snapshot(
        &self,
        query: &ComputeManagementQueryV2,
    ) -> Result<ComputeManagementSnapshotV2, Error> {
        query_compute_management(
            &self.config.repository,
            self,
            self.config.repository.workspace(),
            query,
        )
        .map_err(|_| Error::Unavailable)
    }
    pub(super) fn saved_result(
        &self,
        requested: &OperationReferenceV1,
    ) -> Result<ComputeSaveResultV2, Error> {
        let id = OperationId::parse(&requested.operation_id).map_err(|_| Error::Invalid)?;
        let operation = self
            .config
            .repository
            .load_operation(&id)
            .map_err(map_port)?
            .ok_or(Error::NotFound)?;
        if operation.idempotency.operation_kind != APPLY_COMPUTE_SAVE_OPERATION_V2 {
            return Err(Error::NotFound);
        }
        let change = hiroute_application_api::saved_compute_change(
            operation.plan.spec().desired_state.clone(),
        )
        .map_err(|_| Error::Corrupt)?;
        let candidate = match change.subject {
            ComputeManagementSubjectV2::Candidate { candidate } => Some(candidate),
            _ => None,
        };
        let mutation: ComputeManagementMutation =
            serde_json::from_value(operation.plan.control()["compute_management_mutation"].clone())
                .map_err(|_| Error::Corrupt)?;
        // A lost response may be retried after another save. Return the committed
        // result for the original operation, independently of the current projection.
        let source = if operation.state == OperationState::Succeeded {
            mutation.desired()
        } else {
            None
        };
        Ok(ComputeSaveResultV2 {
            candidate,
            validation: change.validation,
            disposition: match operation.state {
                OperationState::Succeeded => ComputeSaveDispositionV2::Saved,
                OperationState::RolledBack => ComputeSaveDispositionV2::Failed,
                OperationState::NeedsAttention => ComputeSaveDispositionV2::NeedsInput,
                _ => ComputeSaveDispositionV2::Pending,
            },
            source_id: source.map(|s| s.source_id.clone()),
            bindings: source
                .map(|s| {
                    s.models
                        .iter()
                        .map(|m| ComputeSavedBindingV2 {
                            model_ref: m.model_ref.clone(),
                            binding_id: m.binding_id.clone(),
                            revision: m.revision,
                        })
                        .collect()
                })
                .unwrap_or_default(),
            saved_revision: source.map(|s| s.revision),
            management_state: source.map(|s| s.state),
            operation: Some(OperationReferenceV1 {
                operation_id: operation.operation_id.to_string(),
                state: operation.state.as_str().into(),
                sequence: operation.generation,
                cancellable: !operation.state.is_terminal(),
            }),
            reason: operation.safe_error_code,
        })
    }
    pub(super) fn snapshot_v3(
        &self,
        query: &ComputeManagementQueryV2,
    ) -> Result<ComputeManagementSnapshotV3, Error> {
        let repository = &self.config.repository;
        let workspace = repository.workspace();
        let (stored, mut network_modes) = repository
            .compute_management_snapshot_with_network_modes(workspace)
            .map_err(|_| Error::Unavailable)?;
        let mut snapshot =
            project_compute_management_v3(repository, self, workspace, stored, query, None)
                .map_err(|_| Error::Unavailable)?;
        if let Some(source_id) = &query.source_id {
            network_modes.retain(|id, _| id == source_id);
        }
        snapshot.source_network_modes = network_modes;
        Ok(snapshot)
    }
}

fn target_url(target: &ComputeManagementTargetV2) -> String {
    let host = if target.authority.contains(':') {
        format!(
            "[{}]",
            target
                .authority
                .trim_start_matches('[')
                .trim_end_matches(']')
        )
    } else {
        target.authority.clone()
    };
    format!(
        "{}://{}:{}{}",
        target.scheme, host, target.port, target.request_path
    )
}

// Runtime health lives on Gateway/Redis. No fabricated management-local healthy
// row is introduced to make a configured provider look like a successful call.
impl ComputeRuntimeStateStoreV1 for EnterpriseProvider {
    fn runtime_state(&self, _: &RuntimeStateIdentityV1) -> PortResult<Option<RuntimeStateV1>> {
        Err(unavailable())
    }
    fn compare_and_set_runtime_state(&self, _: u64, _: &RuntimeStateV1) -> PortResult<()> {
        Err(unavailable())
    }
    fn acquire_runtime_probe(
        &self,
        _: &RuntimeStateIdentityV1,
        _: u64,
        _: &RuntimeProbeLeaseRequestV1,
    ) -> PortResult<RuntimeProbeAcquireOutcomeV1> {
        Err(unavailable())
    }
    fn complete_runtime_probe(
        &self,
        _: &RuntimeProbeLeaseV1,
        _: &RuntimeStateV1,
    ) -> PortResult<()> {
        Err(unavailable())
    }
}
fn unavailable() -> PortError {
    PortError::new(
        PortErrorCode::Unavailable,
        "management.provider.gateway_runtime",
    )
}
