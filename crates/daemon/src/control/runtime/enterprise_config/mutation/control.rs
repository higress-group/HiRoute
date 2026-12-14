use super::*;

impl ControlRepositoryPort for EnterpriseMutation {
    fn begin_local_operation(&self, operation: &OperationV1) -> PortResult<BeginOperationOutcome> {
        let secret = hiroute_product_session::random_id().map_err(|_| unavailable())?;
        let capability = ProtectedApplyCapability::new(secret).map_err(|_| invalid())?;
        let digest = CanonicalDigest::of_bytes(capability.expose());
        let expires = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| unavailable())?
            .as_secs()
            .checked_add(60)
            .and_then(|v| i64::try_from(v).ok())
            .ok_or_else(unavailable)?;
        let repository = &self.config.repository;
        repository.grant_apply_capability(
            &digest,
            &operation.idempotency.principal,
            &operation.idempotency.operation_kind,
            &operation.accepted_digest,
            &operation.expected_revisions,
            expires,
        )?;
        let authorization = repository.verify_apply_authorization(
            &capability,
            &operation.workspace_id,
            &operation.idempotency.principal,
            &operation.idempotency.operation_kind,
            &operation.accepted_digest,
            &operation.expected_revisions,
        )?;
        repository.begin_operation(operation, &authorization)
    }

    fn current_revisions(&self, workspace: &WorkspaceId) -> PortResult<RevisionSetV1> {
        self.config.repository.current_revisions(workspace)
    }
    fn operation_for_idempotency(
        &self,
        workspace: &WorkspaceId,
        scope: &IdempotencyScopeV1,
    ) -> PortResult<Option<OperationV1>> {
        self.config
            .repository
            .operation_for_idempotency(workspace, scope)
    }
    fn verify_apply_authorization(
        &self,
        capability: &ProtectedApplyCapability,
        workspace: &WorkspaceId,
        principal: &str,
        operation_kind: &str,
        accepted_digest: &CanonicalDigest,
        expected_revisions: &RevisionSetV1,
    ) -> PortResult<VerifiedApplyAuthorizationV1> {
        self.config.repository.verify_apply_authorization(
            capability,
            workspace,
            principal,
            operation_kind,
            accepted_digest,
            expected_revisions,
        )
    }
    fn begin_operation(
        &self,
        operation: &OperationV1,
        authorization: &VerifiedApplyAuthorizationV1,
    ) -> PortResult<BeginOperationOutcome> {
        self.config
            .repository
            .begin_operation(operation, authorization)
    }
    fn operation_is_current(&self, operation: &OperationV1) -> PortResult<bool> {
        self.config.repository.operation_is_current(operation)
    }
    fn load_operation(&self, operation_id: &OperationId) -> PortResult<Option<OperationV1>> {
        self.config.repository.load_operation(operation_id)
    }
    fn recoverable_operations(&self) -> PortResult<Vec<OperationV1>> {
        self.config.repository.recoverable_operations()
    }
    fn writer_recovery_required(&self) -> PortResult<bool> {
        self.config.repository.writer_recovery_required()
    }
    fn operation_finalization_pending(&self, operation: &OperationV1) -> PortResult<bool> {
        self.config
            .repository
            .operation_finalization_pending(operation)
    }
    fn complete_operation_finalization(&self, operation: &OperationV1) -> PortResult<()> {
        self.config
            .repository
            .complete_operation_finalization(operation)
    }
    fn save_operation(&self, operation: &mut OperationV1) -> PortResult<()> {
        self.config.repository.save_operation(operation)
    }
    fn worker_dependency_selection_revision(
        &self,
        workspace: &WorkspaceId,
        harness: hiroute_domain::delegation::WorkerHarnessV1,
    ) -> PortResult<u64> {
        self.config
            .repository
            .worker_dependency_selection_revision(workspace, harness)
    }
    fn apply_worker_dependency_selection(
        &self,
        operation_id: &OperationId,
        workspace: &WorkspaceId,
        change: &WorkerDependencySelectionChangeV1,
    ) -> PortResult<OwnedEffectV1> {
        self.config
            .repository
            .apply_worker_dependency_selection(operation_id, workspace, change)
    }
    fn apply_control(
        &self,
        operation_id: &OperationId,
        workspace: &WorkspaceId,
        expected_revision: u64,
        desired: &serde_json::Value,
    ) -> PortResult<OwnedEffectV1> {
        self.config
            .repository
            .apply_control(operation_id, workspace, expected_revision, desired)
    }
    fn observe_control(
        &self,
        operation_id: &OperationId,
        workspace: &WorkspaceId,
    ) -> PortResult<EffectReconciliation> {
        self.config
            .repository
            .observe_control(operation_id, workspace)
    }
    fn activate_control(&self, effect: &OwnedEffectV1) -> PortResult<OwnedEffectV1> {
        self.config.repository.activate_control(effect)
    }
    fn compensate_control(&self, effect: &OwnedEffectV1) -> PortResult<CompensationOutcome> {
        self.config.repository.compensate_control(effect)
    }
    fn reconcile_compute_compensation(
        &self,
        operation: &OperationV1,
        references: &[hiroute_domain::CredentialRefV1],
    ) -> PortResult<()> {
        self.config
            .repository
            .reconcile_compute_compensation(operation, references)
    }
    fn finish_operation(&self, operation: &mut OperationV1) -> PortResult<u64> {
        self.config.repository.finish_operation(operation)
    }
    fn save_operation_tail(&self, operation: &mut OperationV1) -> PortResult<()> {
        self.config.repository.save_operation_tail(operation)
    }
    fn reclaim_operation_writer(&self, operation_id: &OperationId) -> PortResult<()> {
        self.config
            .repository
            .reclaim_operation_writer(operation_id)
    }
    fn save_agent_surface_check(
        &self,
        workspace: &WorkspaceId,
        record: &hiroute_domain::AgentSurfaceCheckRecordV1,
    ) -> PortResult<bool> {
        self.config
            .repository
            .save_agent_surface_check(workspace, record)
    }
    fn agent_surface_checks(
        &self,
        workspace: &WorkspaceId,
        context_id: &str,
    ) -> PortResult<Vec<hiroute_domain::AgentSurfaceCheckRecordV1>> {
        self.config
            .repository
            .agent_surface_checks(workspace, context_id)
    }
}

impl ComputeSourceControlPort for EnterpriseMutation {
    fn apply_compute_source(
        &self,
        operation_id: &OperationId,
        workspace: &WorkspaceId,
        expected_target_revision: u64,
        mutation: &ComputeSourceMutationV1,
    ) -> PortResult<OwnedEffectV1> {
        self.config.repository.apply_compute_source(
            operation_id,
            workspace,
            expected_target_revision,
            mutation,
        )
    }
}

impl CredentialPoolControlPort for EnterpriseMutation {
    fn apply_credential_pool(
        &self,
        operation_id: &OperationId,
        workspace: &WorkspaceId,
        expected_target_revision: u64,
        mutation: &CredentialPoolMutationV1,
    ) -> PortResult<OwnedEffectV1> {
        self.config.repository.apply_credential_pool(
            operation_id,
            workspace,
            expected_target_revision,
            mutation,
        )
    }
}
