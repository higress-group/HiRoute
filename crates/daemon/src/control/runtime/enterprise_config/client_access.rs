use super::super::map_port;
use super::{EnterpriseConfig, principal};
use hiroute_application::client_access::ClientAccessPort;
use hiroute_application::control::ControlReadError;
use hiroute_application_api::*;
use hiroute_domain::{
    ControlRepositoryPort, IdempotencyScopeV1, MaterializedOrderingV1, OperationStatus,
    PlanLifecycleV1,
};

impl ClientAccessPort for EnterpriseConfig {
    fn operation_status_for_idempotency(
        &self,
        kind: PrincipalKind,
        operation: &str,
        key: &str,
    ) -> Result<Option<OperationStatus>, ControlReadError> {
        let scope = IdempotencyScopeV1::new(principal(kind)?, operation, key)
            .map_err(|_| ControlReadError::Corrupt)?;
        Ok(self
            .repository
            .operation_for_idempotency(self.repository.workspace(), &scope)
            .map_err(map_port)?
            .map(|value| OperationStatus {
                failure_detail: value.failure_detail(),
                model_budget_conflict: value.model_budget_conflict(),
                operation_id: value.operation_id,
                state: value.state,
                generation: value.generation,
                accepted_digest: value.accepted_digest,
                safe_error_code: value.safe_error_code,
            }))
    }

    fn service_status(&self) -> Result<ClientServiceStatusV1, ControlReadError> {
        let workspace = self.repository.workspace();
        let revisions = self
            .repository
            .current_revisions(workspace)
            .map_err(map_port)?;
        let active = self.active_publication(workspace).map_err(map_port)?;
        let ready = !self
            .repository
            .writer_recovery_required()
            .map_err(map_port)?
            && self
                .repository
                .recoverable_operations()
                .map_err(map_port)?
                .is_empty();
        if revisions
            != self
                .repository
                .current_revisions(workspace)
                .map_err(map_port)?
        {
            return Err(ControlReadError::SnapshotChanged);
        }
        Ok(ClientServiceStatusV1 {
            schema: "hiroute.client-service-status/v1".into(),
            daemon_role: "management".into(),
            recovery_ready: ready,
            mutation_available: ready,
            gateway: ClientGatewayStateV1::NotComposed,
            active_publication: active.map(|record| PublicationIdentityViewV1 {
                revision: record.publication_revision.get(),
                digest: record.digest,
            }),
            revisions,
        })
    }

    fn plan_catalog(&self) -> Result<AgentPlanCatalogViewV2, ControlReadError> {
        let status = self.service_status()?;
        if !status.recovery_ready {
            return Err(ControlReadError::Unavailable);
        }
        let control = &self.repository;
        let workspace = self.repository.workspace().clone();
        if control.current_revisions(&workspace).map_err(map_port)? != status.revisions {
            return Err(ControlReadError::Unavailable);
        }
        let Some(record) = self.active_publication(&workspace).map_err(map_port)? else {
            let drafts = control.plan_drafts(&workspace).map_err(map_port)?;
            self.verify_catalog_status(&status)?;
            return Ok(AgentPlanCatalogViewV2 {
                next_cursor: None,
                schema: "hiroute.agent-plan-catalog/v2".into(),
                plans: vec![],
                drafts,
            });
        };
        let publication = record.verify().map_err(|_| ControlReadError::Corrupt)?;
        let mut plans = Vec::new();
        for compiled in &publication.plans {
            let head = control
                .plan_head(&workspace, compiled.agent_plan_id())
                .map_err(map_port)?
                .ok_or(ControlReadError::SnapshotChanged)?;
            let version = control
                .lookup_exact_plan_version(&head.reference)
                .map_err(map_port)?;
            if version.compiled != *compiled {
                return Err(ControlReadError::SnapshotChanged);
            }
            let mut editable = compiled.body.materialized.clone();
            for group in &mut editable.attempt_owned.groups {
                group.ordering_evidence = MaterializedOrderingV1::ExplicitOrder;
                group.pinned_ratings.clear();
            }
            let editable_route_digest = editable
                .route_digest()
                .map_err(|_| ControlReadError::Corrupt)?;
            let desired = version.configuration;
            plans.push(AgentPlanStatusV2 {
                protocol_advice: hiroute_domain::agent_protocol_advice(&compiled.body.materialized),
                agent_plan_id: compiled.agent_plan_id().clone(),
                desired,

                head: head.clone(),
                editable_route_digest,
                agent_plan_revision: compiled.body.agent_plan_revision,
                model_alias: compiled.model_alias().clone(),
                materialized_route_digest: compiled.body.materialized_route_digest.clone(),
                publication: PublicationIdentityViewV1 {
                    revision: record.publication_revision.get(),
                    digest: record.digest.clone(),
                },
                execution: if head.status == PlanLifecycleV1::Enabled {
                    status.gateway
                } else {
                    ClientGatewayStateV1::NoNewCalls
                },
                revisions: status.revisions.clone(),
            });
        }
        let drafts = control.plan_drafts(&workspace).map_err(map_port)?;
        self.verify_catalog_status(&status)?;
        Ok(AgentPlanCatalogViewV2 {
            next_cursor: None,
            schema: "hiroute.agent-plan-catalog/v2".into(),
            plans,
            drafts,
        })
    }
}

impl EnterpriseConfig {
    fn verify_catalog_status(
        &self,
        before: &ClientServiceStatusV1,
    ) -> Result<(), ControlReadError> {
        let after = self.service_status()?;
        let identity = |status: &ClientServiceStatusV1| {
            status
                .active_publication
                .as_ref()
                .map(|value| (value.revision, value.digest.clone()))
        };
        if !after.recovery_ready
            || before.revisions != after.revisions
            || identity(before) != identity(&after)
        {
            return Err(ControlReadError::SnapshotChanged);
        }
        Ok(())
    }
}
