//! Management queries capture the same price index from committed workspace PG facts.
use super::EnterpriseConfig;
use crate::control::runtime::prices::facts::{PriceFactInputs, build_price_facts};
use hiroute_application::control::{ApplicationClockPort, ControlReadAttempt, ControlReadError};
use hiroute_application::prices::{
    PriceControlFactsV1, PriceSnapshot, PriceSnapshotHandle, SourcePriceControlPort,
};
use hiroute_domain::{
    ComputeManagementRepositoryPort, ControlRepositoryPort, PriceUnknownReasonV1,
    SourcePriceReadPort,
};
use std::{collections::BTreeSet, sync::Arc, time::Instant};

impl SourcePriceControlPort for EnterpriseConfig {
    fn price_mutations_available(&self) -> bool {
        true
    }

    fn price_control_facts(&self) -> Result<PriceControlFactsV1, ControlReadError> {
        self.management_price_facts(None, None)
    }

    fn try_price_control_facts(
        &self,
        deadline: Instant,
    ) -> Result<ControlReadAttempt<PriceControlFactsV1>, ControlReadError> {
        self.management_price_facts(Some(deadline), None)
            .map(ControlReadAttempt::Ready)
    }
}

impl EnterpriseConfig {
    fn management_price_facts(
        &self,
        deadline: Option<Instant>,
        owner: Option<&hiroute_domain::OperationV1>,
    ) -> Result<PriceControlFactsV1, ControlReadError> {
        let check = || {
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                Err(ControlReadError::Unavailable)
            } else {
                Ok(())
            }
        };
        check()?;
        let repository = &self.repository;
        let workspace = repository.workspace();
        let revisions = repository
            .current_revisions(workspace)
            .map_err(super::super::map_port)?;
        if let Some(owner) = owner {
            repository
                .require_price_install_owner(owner)
                .map_err(super::super::map_port)?;
        }
        if owner.is_none()
            && repository
                .writer_recovery_required()
                .map_err(super::super::map_port)?
        {
            return Err(ControlReadError::Unavailable);
        }
        let inputs = PriceFactInputs {
            workspace: workspace.clone(),
            management: repository
                .compute_management_snapshot(workspace)
                .map_err(super::super::map_port)?,
            legacy_source_bindings: repository
                .price_source_bindings()
                .map_err(super::super::map_port)?,
            overrides: repository
                .source_price_overrides(workspace)
                .map_err(super::super::map_port)?,
            legacy: Vec::new(),
            revisions: revisions.clone(),
            effective: PriceSnapshotHandle::Unavailable(PriceUnknownReasonV1::PriceNotCollected),
            evaluated_at: 0,
        };
        check()?;
        let mut facts = build_price_facts(&self.catalog, deadline, inputs, |source| {
            repository
                .key_budget_bindings(source)
                .map_err(super::super::map_port)?
                .into_values()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .map(|id| {
                    repository
                        .key_budget_definition(&id)
                        .map_err(super::super::map_port)?
                        .ok_or(ControlReadError::Corrupt)
                        .map(|definition| definition.policy.currency)
                })
                .collect()
        })?;
        let snapshot = PriceSnapshot::build(
            facts.configuration_revision,
            facts.catalog_refs.clone(),
            facts.entries.clone(),
        )
        .map_err(|_| ControlReadError::Corrupt)?;
        if revisions
            != repository
                .current_revisions(workspace)
                .map_err(super::super::map_port)?
            || (owner.is_none()
                && repository
                    .writer_recovery_required()
                    .map_err(super::super::map_port)?)
        {
            return Err(ControlReadError::SnapshotChanged);
        }
        if let Some(owner) = owner {
            repository
                .require_price_install_owner(owner)
                .map_err(super::super::map_port)?;
        }
        check()?;
        facts.effective = PriceSnapshotHandle::Available(Arc::new(snapshot));
        facts.evaluated_at = crate::control::runtime::clock::HostClock
            .now_ms()?
            .div_euclid(1000);
        Ok(facts)
    }

    pub(crate) fn committed_price_generation(
        &self,
        operation: &hiroute_domain::OperationV1,
    ) -> hiroute_domain::PortResult<hiroute_domain::PriceGenerationRefV1> {
        let invalid = || {
            hiroute_domain::PortError::new(
                hiroute_domain::PortErrorCode::Conflict,
                "management.prices.committed",
            )
        };
        if !self.repository.operation_is_current(operation)? {
            return Err(invalid());
        }
        let change = operation.plan.source_price_change().ok_or_else(invalid)?;
        if self.repository.source_price_override(&change.target)? != Some(change.after) {
            return Err(invalid());
        }
        let facts = self
            .management_price_facts(None, Some(operation))
            .map_err(|_| invalid())?;
        facts
            .effective
            .generation_ref()
            .cloned()
            .ok_or_else(invalid)
    }
}
