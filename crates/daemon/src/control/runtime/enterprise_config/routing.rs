use super::EnterpriseConfig;
use hiroute_application::compiler::{AgentPlanCompilationFactsV1, CandidateFactScope};
use hiroute_application::control::{
    ComputeFactsPort, ComputeProjectionReadError, ControlReadError, RoutingCompilationSnapshotV1,
    RoutingFactsPort,
};
use hiroute_application_api::*;
use hiroute_domain::*;

impl EnterpriseConfig {
    fn routing_snapshot(
        &self,
        workspace: &WorkspaceId,
    ) -> Result<RoutingCompilationSnapshotV1, ControlReadError> {
        let before = self
            .repository
            .current_revisions(workspace)
            .map_err(super::super::map_port)?;
        let (management, preferences) = self
            .repository
            .compute_management_snapshot_with_preferences(workspace)
            .map_err(super::super::map_port)?;
        let rows = self
            .repository
            .compute_projection_rows()
            .map_err(super::super::map_port)?;
        let catalog = &self.catalog;
        let control = &self.repository;
        let pool_ids = rows
            .iter()
            .filter_map(|(_, binding, _)| binding.credential_pool_id.clone())
            .collect::<Vec<_>>();
        let pools = control.credential_pools(&pool_ids);
        let provenance = catalog
            .compute_catalog_provenance()
            .map_err(|_| ControlReadError::Corrupt)?;
        let mut inventory_refs = Vec::new();
        let mut candidates = Vec::new();
        for (source, binding, inventory) in rows {
            let compiled = super::super::candidate_execution::materialize_saved_candidate(
                catalog,
                &source,
                binding,
                &inventory,
                false,
                |_, binding| {
                    let Some(id) = binding.credential_pool_id.as_deref() else {
                        return Ok(None);
                    };
                    pools
                        .as_ref()
                        .map_err(Clone::clone)?
                        .get(id)
                        .cloned()
                        .transpose()
                },
                None,
            );
            let compiled = match compiled {
                Ok(Some(compiled)) => compiled,
                Ok(None)
                | Err(super::super::candidate_execution::SavedCandidateError::Unavailable(_)) => {
                    continue;
                }
                Err(super::super::candidate_execution::SavedCandidateError::Read(error)) => {
                    return Err(error);
                }
            };
            inventory_refs.push((
                inventory.source_id.clone(),
                inventory.endpoint_profile_id.clone(),
                inventory.inventory_revision,
                inventory.inventory_digest.clone(),
            ));
            candidates.push(compiled.candidate);
        }
        for source in &management.sources {
            inventory_refs.push((
                source.source_id.clone(),
                "compute-management/v2".into(),
                source.revision,
                source.digest().map_err(|_| ControlReadError::Corrupt)?,
            ));
            if let ComputeManagementProvenanceV2::Registered {
                connection_option_id,
                ..
            } = &source.provenance
            {
                let Ok(resolved) = catalog.resolve_connection_option(connection_option_id) else {
                    continue;
                };
                if !super::super::model_connections::registered_source_matches_current_option(
                    source, &resolved,
                ) {
                    continue;
                }
            }
            let source_preferences = preferences.get(&source.source_id);
            let Ok(mut facts) =
                hiroute_application::compute_management::compile_compute_management_source(source)
            else {
                continue;
            };
            for fact in &mut facts {
                fact.default_preferences = source_preferences
                    .and_then(|preferences| preferences.get(&fact.binding_id))
                    .cloned()
                    .unwrap_or_default();
                let candidate = match fact.provenance {
                    ComputeManagementProvenanceV2::ConnectorOwned { .. } => None,
                    ComputeManagementProvenanceV2::Registered { .. } if fact.eligibility != hiroute_application::compute_management::ComputeManagementEligibilityV2::RuntimeQualified => super::super::candidate_execution::materialize_registered_management_candidate(fact, catalog),
                    _ => super::super::candidate_execution::materialize_management_candidate(fact, Some(catalog)),
                };
                if let Some(candidate) = candidate {
                    candidates.push(candidate);
                }
            }
        }
        inventory_refs.sort();
        candidates.sort_by(|left, right| left.binding.binding_id.cmp(&right.binding.binding_id));
        let rating_snapshot = catalog.rating_snapshot();
        let facts = AgentPlanCompilationFactsV1 {
            schema: AGENT_PLAN_FACTS_SCHEMA_V1.into(),
            compiler_revision: AGENT_PLAN_COMPILER_REVISION_V1.into(),
            candidate_scope: CandidateFactScope::AllMaterializedBindings,
            refs: AgentPlanFactRefsV1 {
                connector_registry_version: catalog.registry().registry_version.clone(),
                connector_registry_digest: provenance.connector_registry_digest,
                model_data_bundle_version: catalog.model_data().bundle_version.clone(),
                model_data_digest: provenance.model_data_digest,
                capability_slice_version: catalog.model_data().capability_slice_version.clone(),
                capability_slice_digest: CanonicalDigest::of(
                    &catalog.model_data().model_endpoint_capabilities,
                )
                .map_err(|_| ControlReadError::Corrupt)?,
                ratings_slice_version: rating_snapshot.version.clone(),
                ratings_slice_digest: rating_snapshot.digest.clone(),
                free_offers_slice_version: catalog.model_data().free_offers_slice_version.clone(),
                free_offers_slice_digest: CanonicalDigest::of(&catalog.model_data().free_offers)
                    .map_err(|_| ControlReadError::Corrupt)?,
                inventory_revision: inventory_refs
                    .iter()
                    .map(|value| value.2)
                    .max()
                    .unwrap_or(0),
                inventory_digest: CanonicalDigest::of(&inventory_refs)
                    .map_err(|_| ControlReadError::Corrupt)?,
                price_tracking: PriceTrackingMode::FollowLatest,
            },
            ordering_price_version: catalog.model_data().prices_slice_version.clone(),
            ordering_price_digest: CanonicalDigest::of(&catalog.model_data().price_rates)
                .map_err(|_| ControlReadError::Corrupt)?,
            candidates,
        };
        facts
            .validate_snapshot()
            .map_err(|_| ControlReadError::Corrupt)?;
        let active_publication = self
            .active_publication(workspace)
            .map_err(super::super::map_port)?
            .as_ref()
            .map(PublicationRecordV1::verify)
            .transpose()
            .map_err(|_| ControlReadError::Corrupt)?;
        if before
            != control
                .current_revisions(workspace)
                .map_err(super::super::map_port)?
        {
            return Err(ControlReadError::SnapshotChanged);
        }
        Ok(RoutingCompilationSnapshotV1 {
            facts,
            active_publication,
            expected_revisions: before,
            unavailable_candidates: vec![],
        })
    }
}

impl ComputeFactsPort for EnterpriseConfig {
    fn scan_compute(&self) -> Result<ComputeScanResultV1, ControlReadError> {
        Err(ControlReadError::Unavailable)
    }
    fn connection_options(&self) -> Result<ComputeConnectionOptionsResultV1, ControlReadError> {
        super::super::compute_routing::registered_connection_options(&self.catalog)
    }

    fn prepare_compute_projection(
        &self,
        _: &ComputeConnectionChangeV1,
    ) -> Result<PreparedComputeProjectionV1, ComputeProjectionReadError> {
        Err(ComputeProjectionReadError::Control(
            ControlReadError::Unavailable,
        ))
    }
}

impl RoutingFactsPort for EnterpriseConfig {
    fn preview_decision_removal(
        &self,
        workspace: &WorkspaceId,
        request: DecisionRemovalPreviewRequestV1,
    ) -> Result<DecisionRemovalPreviewV1, ControlReadError> {
        self.check_decision_workspace(workspace)?;
        let (configuration_digest, blockers) = self
            .repository
            .decision_removal_preview(workspace, &request.id, request.expected_revision)
            .map_err(super::super::map_port)?;
        Ok(DecisionRemovalPreviewV1 {
            id: request.id,
            revision: request.expected_revision,
            configuration_digest,
            failure: (!blockers.is_empty()).then_some(DecisionFailureCodeV2::DecisionInUse),
            blockers,
        })
    }

    fn preview_decision_context(
        &self,
        request: DecisionContextPreviewRequestV1,
    ) -> Result<ResolvedDecisionContextV1, ControlReadError> {
        super::context::resolve(
            &self.catalog,
            &request.endpoint,
            request.wire_protocol,
            &request.model,
            &request.policy,
        )
        .map_err(super::super::map_port)
    }

    fn decision_service_record(
        &self,
        workspace: &WorkspaceId,
        id: &str,
        revision: u64,
    ) -> Result<Option<DecisionServiceRecord>, ControlReadError> {
        self.check_decision_workspace(workspace)?;
        self.repository
            .saved_decision_service(id, revision)
            .map_err(super::super::map_port)
    }
    fn decision_source_summary(
        &self,
        id: &str,
    ) -> Result<DecisionSourceSummaryV1, ControlReadError> {
        self.decision_source(id)
    }
    fn decision_services_v3(
        &self,
        workspace: &WorkspaceId,
    ) -> Result<DecisionServicesV3, ControlReadError> {
        self.saved_decisions(workspace)
    }
    fn decision_services_v2(
        &self,
        workspace: &WorkspaceId,
    ) -> Result<DecisionServicesV2, ControlReadError> {
        self.saved_decisions(workspace)
            .map(|value| DecisionServicesV2 {
                services: value.services,
            })
    }
    fn decision_connection_sources(
        &self,
        workspace: &WorkspaceId,
    ) -> Result<DecisionConnectionSourcesV1, ControlReadError> {
        self.check_decision_workspace(workspace)?;
        let snapshot = self
            .repository
            .compute_management_snapshot(workspace)
            .map_err(super::super::map_port)?;
        Ok(DecisionConnectionSourcesV1 {
            sources: snapshot
                .sources
                .iter()
                .filter(|source| super::super::decision_connections::eligible(source))
                .map(super::super::decision_connections::summary)
                .collect::<Result<_, _>>()?,
        })
    }
    fn routing_compilation_snapshot(
        &self,
        workspace: &WorkspaceId,
    ) -> Result<RoutingCompilationSnapshotV1, ControlReadError> {
        self.routing_snapshot(workspace)
    }

    fn try_active_publication(
        &self,
        workspace: &WorkspaceId,
        deadline: std::time::Instant,
    ) -> Result<
        hiroute_application::control::ControlReadAttempt<Option<GatewayPublicationV1>>,
        ControlReadError,
    > {
        if std::time::Instant::now() >= deadline {
            return Err(ControlReadError::Unavailable);
        }
        let publication = self
            .active_publication(workspace)
            .map_err(super::super::map_port)?
            .as_ref()
            .map(PublicationRecordV1::verify)
            .transpose()
            .map_err(|_| ControlReadError::Corrupt)?;
        Ok(hiroute_application::control::ControlReadAttempt::Ready(
            publication,
        ))
    }

    fn plan_authoring_snapshot(
        &self,
        workspace: &WorkspaceId,
        change: &PlanContentChangeV2,
    ) -> Result<hiroute_application::routing::PlanAuthoringSnapshotV2, ControlReadError> {
        let routing = self.routing_snapshot(workspace)?;
        let current_head = match &change.target {
            PlanContentTargetV2::Create { .. } => None,
            PlanContentTargetV2::Update { plan_id, .. } => self
                .repository
                .plan_head(workspace, plan_id)
                .map_err(super::super::map_port)?,
        };
        let draft = change
            .consumed_draft
            .as_ref()
            .map(|draft| {
                self.repository
                    .plan_draft(workspace, &draft.draft_id)
                    .map_err(super::super::map_port)
            })
            .transpose()?
            .flatten();
        let plan_heads = self
            .repository
            .plan_heads(workspace)
            .map_err(super::super::map_port)?;
        let configuration = change.editor.effective().ok();
        if configuration.as_ref().is_some_and(|configuration| {
            configuration.decision_service().is_some()
                || configuration.decision_service_v2().is_some()
                || configuration.decision_service_v3().is_some()
        }) {
            return Err(ControlReadError::Unavailable);
        }
        if routing.expected_revisions
            != self
                .repository
                .current_revisions(workspace)
                .map_err(super::super::map_port)?
        {
            return Err(ControlReadError::SnapshotChanged);
        }
        Ok(hiroute_application::routing::PlanAuthoringSnapshotV2 {
            workspace: workspace.clone(),
            aliases: routing
                .active_publication
                .as_ref()
                .map(|publication| publication.alias_registry.clone())
                .unwrap_or_default(),
            active_publication: routing.active_publication,
            current_head,
            legacy_source: None,
            plan_heads,
            draft,
            facts: routing.facts,
            decision_service: None,
            decision_service_v2: None,
            decision_service_v3: None,
            decision_source: None,
            expected_revisions: routing.expected_revisions,
        })
    }

    fn plan_draft_snapshot(
        &self,
        workspace: &WorkspaceId,
        change: &PlanDraftChangeV1,
    ) -> Result<hiroute_application::routing::PlanDraftSnapshotV1, ControlReadError> {
        let expected_revisions = self
            .repository
            .current_revisions(workspace)
            .map_err(super::super::map_port)?;
        let draft = self
            .repository
            .plan_draft(workspace, &change.draft_id)
            .map_err(super::super::map_port)?;
        if expected_revisions
            != self
                .repository
                .current_revisions(workspace)
                .map_err(super::super::map_port)?
        {
            return Err(ControlReadError::SnapshotChanged);
        }
        Ok(hiroute_application::routing::PlanDraftSnapshotV1 {
            workspace: workspace.clone(),
            draft,
            legacy_source: None,
            expected_revisions,
        })
    }

    fn claude_client_capability_preview(
        &self,
        plan: &CompiledAgentPlanV1,
    ) -> Result<ClaudeClientCapabilityPreviewV1, ControlReadError> {
        Ok(hiroute_integrations::agents::claude_plan_capability_preview(plan))
    }

    fn codex_client_capability_preview(
        &self,
        plan: &CompiledAgentPlanV1,
    ) -> Result<CodexClientCapabilityPreviewV1, ControlReadError> {
        Ok(hiroute_integrations::agents::codex_plan_capability_preview(
            plan,
        ))
    }
}

#[cfg(test)]
mod tests {
    use hiroute_management_storage::test_support as fixture;

    #[test]
    fn management_host_fixture_materializes_a_routable_saved_binding() {
        let source = fixture::source("t03-source");
        source.validate().unwrap();
        let facts =
            hiroute_application::compute_management::compile_compute_management_source(&source)
                .unwrap();
        assert_eq!(facts.len(), 1);
        let catalog = crate::release_catalog::load_production_release_catalog().unwrap();
        let candidate = super::super::super::candidate_execution::materialize_management_candidate(
            &facts[0],
            Some(&catalog),
        )
        .expect("the independently prepared PG source must be selectable by the Plan editor");
        assert_eq!(candidate.binding.binding_id, "binding-t03-source");
        assert!(candidate.is_routable());
    }
}
