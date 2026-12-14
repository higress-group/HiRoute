use super::*;
pub(in crate::control::runtime) mod facts;
mod official;
use hiroute_application::prices::{
    CatalogPriceRuleV2, PriceControlFactsV1, PriceIndexEntryV1, PriceSnapshot, PriceSnapshotHandle,
    PriceSnapshotSlot, PriceSourceBinding, SourcePriceControlPort,
};
use hiroute_domain::{
    BillingClass, ComputeManagementProvenanceV2, ComputeManagementRepositoryPort, ConnectionOrigin,
    PriceFactRefV1, PriceGenerationRefV1, PriceModelIdentityV1, PriceTargetV1,
    PriceUnknownReasonV1, PriceValuationKindV1, SourceOrigin, SourcePriceOverrideV1, TokenRatesV1,
};
use std::collections::BTreeSet;

impl ProductionControlRuntime {
    /// The role=all producer and control writer must share this exact slot. A consumer captures
    /// it once at LogicalRequest admission and retains that handle across all Attempts.
    pub fn price_snapshot_slot(&self) -> Arc<PriceSnapshotSlot> {
        self.adapter.price_snapshot.clone()
    }
}

fn source_origin(origin: ConnectionOrigin) -> SourceOrigin {
    match origin {
        ConnectionOrigin::NativeApi => SourceOrigin::NativeApi,
        ConnectionOrigin::AgentSubscription => SourceOrigin::Cpa,
        ConnectionOrigin::FreeCatalog => SourceOrigin::ReleaseFree,
    }
}

fn unique_offer<'a>(
    catalog: &'a hiroute_integrations::TrustedReleaseCatalog,
    resolved: &hiroute_domain::ResolvedConnectionOptionV1,
    model_configuration_id: &str,
) -> Option<&'a hiroute_domain::OfferV1> {
    let mut offers = catalog.model_data().offers.iter().filter(|offer| {
        offer.endpoint_profile_id == resolved.endpoint_profile.endpoint_profile_id
            && offer.endpoint_profile_revision == resolved.endpoint_profile.revision
            && offer.service_offering_id == resolved.endpoint_profile.service_offering_id
            && offer.entitlement_id == resolved.endpoint_profile.entitlement_id
            && offer.usage_scope == resolved.endpoint_profile.usage_scope
            && offer.region_id == resolved.endpoint_profile.region_id
            && offer.billing_class == resolved.option.billing_class
            && offer
                .model_configuration_ids
                .iter()
                .any(|id| id == model_configuration_id)
    });
    let first = offers.next()?;
    offers.next().is_none().then_some(first)
}

impl SourcePriceControlPort for LocalControlAdapter {
    fn price_control_facts(&self) -> Result<PriceControlFactsV1, ControlReadError> {
        let stores = self
            .stores
            .lock()
            .map_err(|_| ControlReadError::Unavailable)?;
        self.price_facts_locked(&stores, None)
    }
    fn try_price_control_facts(
        &self,
        deadline: std::time::Instant,
    ) -> Result<
        hiroute_application::control::ControlReadAttempt<PriceControlFactsV1>,
        ControlReadError,
    > {
        use hiroute_application::control::ControlReadAttempt;
        match self.stores.try_lock() {
            Ok(stores) => self
                .price_facts_locked(&stores, Some(deadline))
                .map(ControlReadAttempt::Ready),
            Err(std::sync::TryLockError::WouldBlock) => Ok(ControlReadAttempt::Busy),
            Err(std::sync::TryLockError::Poisoned(_)) => Err(ControlReadError::Unavailable),
        }
    }
}
impl LocalControlAdapter {
    fn price_facts_locked(
        &self,
        stores: &hiroute_local_storage::LocalStorageSet,
        deadline: Option<std::time::Instant>,
    ) -> Result<PriceControlFactsV1, ControlReadError> {
        let catalog = self
            .current_catalog()
            .ok_or(ControlReadError::Unavailable)?;
        self.price_facts_for(stores, deadline, &catalog)
    }
    pub(super) fn price_facts_for(
        &self,
        stores: &hiroute_local_storage::LocalStorageSet,
        deadline: Option<std::time::Instant>,
        catalog: &crate::model_feed::ReleaseCatalogSnapshot,
    ) -> Result<PriceControlFactsV1, ControlReadError> {
        if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
            return Err(ControlReadError::Unavailable);
        }
        let control = stores.control();
        let mut facts = facts::build_price_facts(
            catalog,
            deadline,
            facts::PriceFactInputs {
                workspace: WorkspaceId::default(),
                legacy_source_bindings: control.price_source_bindings().map_err(map_port)?,
                management: control
                    .compute_management_snapshot(&WorkspaceId::default())
                    .map_err(map_port)?,
                overrides: control
                    .source_price_overrides(&WorkspaceId::default())
                    .map_err(map_port)?,
                legacy: control.price_overrides().map_err(map_port)?,
                revisions: control
                    .current_revisions(&WorkspaceId::default())
                    .map_err(map_port)?,
                effective: PriceSnapshotHandle::Unavailable(
                    PriceUnknownReasonV1::PriceNotCollected,
                ),
                evaluated_at: 0,
            },
            |source| {
                control
                    .validate_current_key_budgets(source)
                    .map_err(map_port)?;
                control
                    .key_budget_bindings(source)
                    .map_err(map_port)?
                    .into_values()
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .map(|id| {
                        control
                            .key_budget_definition(&id)
                            .map_err(map_port)?
                            .ok_or(ControlReadError::Corrupt)
                            .map(|definition| definition.policy.currency)
                    })
                    .collect()
            },
        )?;
        facts.effective = self.price_snapshot.capture_current_price_snapshot();
        facts.evaluated_at = self.now_ms()?.div_euclid(1000);
        Ok(facts)
    }
}

pub(super) struct PreparedCatalogPrices {
    snapshot: PriceSnapshot,
    revisions: RevisionSetV1,
    previous_price: Option<PriceGenerationRefV1>,
}
impl LocalControlAdapter {
    pub(super) fn prepare_catalog_prices(
        &self,
        catalog: &crate::model_feed::ReleaseCatalogSnapshot,
    ) -> Result<PreparedCatalogPrices, String> {
        let stores = self.stores_lock().map_err(|e| e.to_string())?;
        let revisions = stores
            .control()
            .current_revisions(&WorkspaceId::default())
            .map_err(|e| e.to_string())?;
        let facts = self
            .price_facts_for(&stores, None, catalog)
            .map_err(|_| "prices.candidate.facts")?;
        drop(stores);
        let snapshot = PriceSnapshot::build(
            facts.configuration_revision,
            facts.catalog_refs,
            facts.entries,
        )
        .map_err(|_| "prices.candidate.build")?;
        Ok(PreparedCatalogPrices {
            snapshot,
            revisions,
            previous_price: self
                .price_snapshot
                .capture_current_price_snapshot()
                .generation_ref()
                .cloned(),
        })
    }
    pub(super) fn activate_catalog_prices(
        &self,
        catalog: &crate::model_feed::ReleaseCatalogSnapshot,
        prepared: PreparedCatalogPrices,
        commit: &mut dyn FnMut() -> Result<(), String>,
    ) -> Result<(), String> {
        let stores = self.stores_lock().map_err(|e| e.to_string())?;
        if stores
            .control()
            .current_revisions(&WorkspaceId::default())
            .map_err(|e| e.to_string())?
            != prepared.revisions
            || self
                .price_snapshot
                .capture_current_price_snapshot()
                .generation_ref()
                != prepared.previous_price.as_ref()
        {
            return Err("prices.candidate.dependencies_changed".into());
        }
        commit()?;
        stores
            .control()
            .activate_model_feed_generation(
                &WorkspaceId::default(),
                catalog.generation,
                catalog.accepted_sequence,
            )
            .map_err(|e| e.to_string())?;
        if self
            .price_snapshot
            .install(prepared.snapshot, prepared.previous_price.as_ref())
            .is_err()
        {
            self.price_snapshot.invalidate_current();
            return Err("prices.candidate.restart_required".into());
        }
        Ok(())
    }
    pub(super) fn rebuild_price_snapshot(&self) -> PortResult<PriceGenerationRefV1> {
        let facts = self
            .price_control_facts()
            .map_err(|_| PortError::new(PortErrorCode::Unavailable, "prices.snapshot.facts"))?;
        let snapshot = PriceSnapshot::build(
            facts.configuration_revision,
            facts.catalog_refs,
            facts.entries,
        )
        .map_err(|_| PortError::new(PortErrorCode::InvalidData, "prices.snapshot.build"))?;
        let generation = snapshot.generation_ref().clone();
        let current = self.price_snapshot.capture_current_price_snapshot();
        if current.generation_ref() == Some(&generation) {
            return Ok(generation);
        }
        // Serialize the final generation check and installation with feed activation. An old
        // builder must not reinstall withdrawn default prices after the slot was invalidated.
        let stores = self.stores_lock()?;
        if stores
            .control()
            .current_revisions(&WorkspaceId::default())?
            != facts.revisions
        {
            return Err(PortError::new(
                PortErrorCode::Conflict,
                "prices.feed.changed",
            ));
        }
        self.price_snapshot
            .install(snapshot, current.generation_ref())
            .map_err(|_| PortError::new(PortErrorCode::Conflict, "prices.snapshot.install"))?;
        Ok(generation)
    }
    pub(super) fn install_committed_price_snapshot(
        &self,
        operation: &OperationV1,
    ) -> PortResult<PriceGenerationRefV1> {
        let Some(change) = operation.plan.source_price_change() else {
            return self.rebuild_price_snapshot();
        };
        let persisted: Option<SourcePriceOverrideV1> = self
            .stores_lock()?
            .control()
            .source_price_override(&change.target)?;
        if persisted != Some(change.after) {
            return Err(PortError::new(
                PortErrorCode::Conflict,
                "prices.operation.committed",
            ));
        }
        #[cfg(test)]
        if tests::take_install_failure() {
            return Err(PortError::new(
                PortErrorCode::Unavailable,
                "prices.test.after_commit",
            ));
        }
        self.rebuild_price_snapshot()
    }
}

#[cfg(test)]
mod tests;
