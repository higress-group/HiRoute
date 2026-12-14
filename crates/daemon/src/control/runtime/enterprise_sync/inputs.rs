use super::*;
use hiroute_domain::*;
use hiroute_management_storage::snapshot::SnapshotReadContext;
use std::collections::{BTreeMap, BTreeSet};

pub(super) struct Inputs {
    pub context: SnapshotReadContext,
    pub projection: Arc<GatewayPublicationSnapshotProjectionV3>,
    pub candidates: Vec<GatewayExecutableCandidateV2>,
    pub classifiers: Vec<ComplexityClassifierModeV1>,
    pub management: ComputeManagementStoredSnapshotV2,
    pub typed: Vec<(ComputeSourceV1, SourceBindingV1)>,
    pub networks: BTreeMap<String, NativeSourceNetworkRecordV1>,
    pub pools: BTreeMap<String, CredentialPoolV1>,
    pub overrides: Vec<SourcePriceOverrideV1>,
    pub budgets: BTreeMap<String, KeyBudgetDefinitionV1>,
    pub budget_bindings: BTreeMap<String, BTreeMap<String, String>>,
}

impl Inputs {
    pub fn capture(service: &ManagementSync, refresh: Option<&SnapshotStamp>) -> PortResult<Self> {
        let store = &service.store;
        let repository = store.control_repository();
        let context = store.current_context()?;
        if refresh.is_some_and(|stamp| !stamp.has_same_dependencies(&context.stamp)) {
            return Err(failure(PortErrorCode::Conflict, "snapshot.inputs.changed"));
        }
        let projection = context
            .publication
            .gateway_snapshot()
            .map_err(|_| invalid("snapshot.publication.projection"))?;
        let mut candidates = projection
            .aliases
            .iter()
            .flat_map(|alias| alias.candidates.iter().cloned())
            .collect::<Vec<_>>();
        for grant in &projection.grants {
            for route in grant.routes.values() {
                if let GatewayModelRouteV2::Fixed { binding, .. } = route {
                    candidates.push((**binding).clone());
                }
            }
        }
        let mut classifiers = Vec::new();
        for alias in &projection.aliases {
            if let Some(routing) = &alias.routing {
                match &routing.request_owned {
                    RequestOwnedRouteV1::Branches { classifier, .. }
                    | RequestOwnedRouteV1::Classified { classifier, .. } => {
                        classifiers.push(classifier.mode.clone())
                    }
                    RequestOwnedRouteV1::Ordered { .. } => {}
                }
            }
        }
        let publication = context
            .publication
            .verify()
            .map_err(|_| invalid("snapshot.publication.record"))?;
        let mut source_ids = BTreeSet::new();
        for candidate in &candidates {
            if let Some(identity) = &candidate.pricing_identity {
                source_ids.insert(identity.source_id.clone());
                continue;
            }
            let binding = candidate
                .source_binding_id
                .as_deref()
                .unwrap_or(&candidate.stable_target_key);
            let ids = publication
                .plans
                .iter()
                .flat_map(|plan| &plan.body.materialized.attempt_owned.groups)
                .flat_map(|group| &group.candidates)
                .filter(|value| value.binding_id == binding)
                .map(|value| value.source_id.clone())
                .collect::<BTreeSet<_>>();
            if ids.len() != 1 {
                return Err(unavailable("snapshot.binding.source_identity_missing"));
            }
            source_ids.extend(ids);
        }
        for mode in &classifiers {
            if let Some(binding) = super::credentials::decision_binding(mode)? {
                source_ids.insert(binding.source_id);
            }
        }
        let ids = source_ids.iter().cloned().collect::<Vec<_>>();
        let typed = store.price_bindings_for_sources(&ids)?;
        let mut sources = Vec::new();
        let mut networks = BTreeMap::new();
        let mut pools = BTreeMap::new();
        let mut budgets = BTreeMap::new();
        let mut budget_bindings = BTreeMap::new();
        for id in &source_ids {
            if let Some(source) = repository.compute_management_source(id)? {
                if source.provenance.is_native() {
                    let network = repository
                        .native_source_network(id)?
                        .ok_or_else(|| unavailable("snapshot.network.missing"))?;
                    network
                        .validate_for(&source)
                        .map_err(|_| invalid("snapshot.network.source"))?;
                    networks.insert(id.clone(), network);
                }
                let bindings = repository.key_budget_bindings(id)?;
                for budget_id in bindings.values() {
                    if !budgets.contains_key(budget_id) {
                        let definition = repository
                            .key_budget_definition(budget_id)?
                            .ok_or_else(|| unavailable("snapshot.budget.definition_missing"))?;
                        budgets.insert(budget_id.clone(), definition);
                    }
                }
                budget_bindings.insert(id.clone(), bindings);
                sources.push(source);
            } else {
                let rows = typed
                    .iter()
                    .filter(|(source, _)| &source.source_id == id)
                    .collect::<Vec<_>>();
                if rows.is_empty() {
                    return Err(unavailable("snapshot.source.missing"));
                }
                let source = &rows[0].0;
                if source.origin == SourceOrigin::NativeApi {
                    let network = store
                        .native_route(id, &source.identity_digest)?
                        .ok_or_else(|| unavailable("snapshot.network.explicit_route_missing"))?;
                    networks.insert(id.clone(), network);
                }
            }
        }
        for (_, binding) in &typed {
            if let Some(id) = &binding.credential_pool_id
                && !pools.contains_key(id)
            {
                let pool = repository
                    .credential_pool(id)?
                    .ok_or_else(|| unavailable("snapshot.pool.missing"))?;
                pool.validate_against_binding(binding)
                    .map_err(|_| invalid("snapshot.pool.binding"))?;
                pools.insert(id.clone(), pool);
            }
        }
        let overrides = store.price_overrides_for_sources(&ids)?;
        let current = store.current_context()?.stamp;
        // A lease refresh keeps its original head for the final CAS. Head-only
        // movement during capture can be checked against the assembled payload there.
        let unchanged = if refresh.is_some() {
            current.has_same_dependencies(&context.stamp)
        } else {
            current == context.stamp
        };
        if !unchanged {
            return Err(failure(PortErrorCode::Conflict, "snapshot.inputs.changed"));
        }
        Ok(Self {
            management: ComputeManagementStoredSnapshotV2 {
                revisions: context.stamp.configuration.clone(),
                sources,
            },
            context,
            projection,
            candidates,
            classifiers,
            typed,
            networks,
            pools,
            overrides,
            budgets,
            budget_bindings,
        })
    }

    pub fn source_id<'a>(
        &'a self,
        candidate: &'a GatewayExecutableCandidateV2,
    ) -> PortResult<&'a str> {
        if let Some(identity) = &candidate.pricing_identity {
            return Ok(&identity.source_id);
        }
        let binding = candidate
            .source_binding_id
            .as_deref()
            .unwrap_or(&candidate.stable_target_key);
        let mut ids = self
            .management
            .sources
            .iter()
            .filter(|source| {
                source
                    .models
                    .iter()
                    .any(|model| model.binding_id == binding)
            })
            .map(|source| source.source_id.as_str())
            .chain(
                self.typed
                    .iter()
                    .filter(|(_, value)| value.binding_id == binding)
                    .map(|(source, _)| source.source_id.as_str()),
            );
        let id = ids
            .next()
            .ok_or_else(|| unavailable("snapshot.binding.source_missing"))?;
        if ids.any(|other| other != id) {
            return Err(invalid("snapshot.binding.source_ambiguous"));
        }
        Ok(id)
    }

    pub fn budget_currencies(&self, source: &str) -> BTreeSet<String> {
        self.budget_bindings
            .get(source)
            .into_iter()
            .flat_map(|bindings| bindings.values())
            .filter_map(|id| self.budgets.get(id))
            .map(|definition| definition.policy.currency.clone())
            .collect()
    }
}
