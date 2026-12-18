//! Shared price index construction from workspace-bound durable inputs and release facts.
use super::*;
use hiroute_application::prices::PriceSnapshotHandle;
use hiroute_domain::{
    ComputeManagementStoredSnapshotV2, ComputeSourceV1, PriceOverrideV1, SourceBindingV1,
};
use std::collections::BTreeSet;

pub(in crate::control::runtime) struct PriceFactInputs {
    pub workspace: WorkspaceId,
    pub management: ComputeManagementStoredSnapshotV2,
    pub legacy_source_bindings: Vec<(ComputeSourceV1, SourceBindingV1)>,
    pub overrides: Vec<SourcePriceOverrideV1>,
    pub legacy: Vec<PriceOverrideV1>,
    pub revisions: RevisionSetV1,
    pub effective: PriceSnapshotHandle,
    pub evaluated_at: i64,
}

pub(in crate::control::runtime) fn build_price_facts(
    catalog: &TrustedReleaseCatalog,
    deadline: Option<std::time::Instant>,
    inputs: PriceFactInputs,
    mut budget_currency_reader: impl FnMut(&str) -> Result<BTreeSet<String>, ControlReadError>,
) -> Result<PriceControlFactsV1, ControlReadError> {
    let PriceFactInputs {
        workspace,
        management,
        legacy_source_bindings,
        overrides,
        legacy,
        revisions,
        effective,
        evaluated_at,
    } = inputs;
    if overrides
        .iter()
        .any(|value| value.target.workspace_id != workspace)
    {
        return Err(ControlReadError::Corrupt);
    }
    let check = || {
        if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
            Err(ControlReadError::Unavailable)
        } else {
            Ok(())
        }
    };
    check()?;
    let mut catalog_model_ids = catalog
        .model_data()
        .models
        .iter()
        .map(|m| m.model_configuration_id.clone())
        .collect::<BTreeSet<_>>();
    catalog_model_ids.extend(
        management
            .sources
            .iter()
            .flat_map(|s| &s.models)
            .filter_map(|m| m.catalog_configuration_id.clone()),
    );
    catalog_model_ids.extend(
        legacy_source_bindings
            .iter()
            .map(|(_, binding)| binding.model_configuration_id.clone()),
    );
    let configuration_revision = revisions.target;
    let identity = catalog.official_snapshot();
    let catalog_refs = vec![PriceFactRefV1 {
        id: "official-model-data".into(),
        revision: identity.data_revision,
        digest: identity.data_digest,
    }];
    check()?;
    let mut source_bindings = Vec::new();
    let mut budget_currencies = std::collections::BTreeMap::new();
    let mut identities = BTreeSet::new();
    for source in &management.sources {
        check()?;
        // The current management aggregate owns an exact source/binding identity even when
        // its retained catalog proof is stale. In that case the binding must disappear from
        // price facts instead of falling back to a pre-migration projection with the same
        // identity.
        identities.extend(
            source
                .models
                .iter()
                .map(|model| (source.source_id.clone(), model.binding_id.clone())),
        );
        let registered = match &source.provenance {
            ComputeManagementProvenanceV2::Registered {
                connection_option_id,
                ..
            } => catalog
                .resolve_connection_option(connection_option_id)
                .ok()
                .and_then(|resolved| {
                    super::super::model_connections::registered_source_matches_current_option(
                        source, &resolved,
                    )
                    .then_some((connection_option_id.clone(), resolved))
                }),
            _ => None,
        };
        let (source_origin, billing_class, connection_option_id) = match &source.provenance {
            ComputeManagementProvenanceV2::Registered { .. } => {
                let Some((connection_option_id, resolved)) = registered.as_ref() else {
                    continue;
                };
                (
                    source_origin(resolved.option.origin),
                    resolved.option.billing_class,
                    Some(connection_option_id.clone()),
                )
            }
            ComputeManagementProvenanceV2::UserConfigured { .. } => {
                (SourceOrigin::NativeApi, BillingClass::Unknown, None)
            }
            ComputeManagementProvenanceV2::ConnectorOwned { .. } => {
                (SourceOrigin::Cpa, BillingClass::Subscription, None)
            }
        };
        if source_origin == SourceOrigin::NativeApi
            && matches!(billing_class, BillingClass::Paid | BillingClass::Unknown)
        {
            let currencies = budget_currency_reader(&source.source_id)?;
            budget_currencies.insert(source.source_id.clone(), currencies);
        }
        let execution_models =
            hiroute_application::compute_management::compile_compute_management_source(source)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|fact| {
                    super::super::candidate_execution::management_execution_model_id(&fact)
                        .map(|id| (fact.binding_id, id))
                })
                .collect::<std::collections::BTreeMap<_, _>>();
        for model in &source.models {
            let model_configuration_id = model
                .catalog_configuration_id
                .clone()
                .unwrap_or_else(|| model.model_ref.clone());
            let offer_ref = registered.as_ref().and_then(|(_, resolved)| {
                unique_offer(catalog, resolved, &model_configuration_id)
                    .map(|offer| offer.offer_id.clone())
            });
            source_bindings.push(PriceSourceBinding {
                source_id: source.source_id.clone(),
                source_revision: source.revision,
                source_identity_digest: source.lineage_digest.clone(),
                source_origin,
                connection_option_id: connection_option_id.clone(),
                protocol_endpoint_id: super::super::model_connections::defaults::scoped_capability(
                    catalog, source, model,
                )
                .map(|cap| cap.protocol_endpoint_id.clone()),
                binding_id: model.binding_id.clone(),
                binding_revision: model.revision,
                model_configuration_id,
                execution_model_configuration_id: execution_models.get(&model.binding_id).cloned(),
                billing_class,
                offer_ref,
            });
        }
    }
    for (source, binding) in legacy_source_bindings {
        if source.identity_digest != binding.source_identity_digest {
            continue;
        }
        if !identities.insert((source.source_id.clone(), binding.binding_id.clone())) {
            continue;
        }
        let offer_ref = catalog
            .model_data()
            .offer(&binding.offer_ref)
            .filter(|offer| {
                offer.evidence_digest == binding.offer_evidence_digest
                    && offer.endpoint_profile_id == source.identity.endpoint_profile_id
                    && offer.service_offering_id == source.identity.service_offering_id
                    && offer.entitlement_id == source.identity.entitlement_id
                    && offer.usage_scope == source.identity.usage_scope
                    && offer.region_id == source.identity.region_id
                    && offer
                        .model_configuration_ids
                        .contains(&binding.model_configuration_id)
            })
            .map(|offer| offer.offer_id.clone());
        source_bindings.push(PriceSourceBinding {
            source_id: source.source_id,
            source_revision: source.revision,
            source_identity_digest: source.identity_digest,
            source_origin: source.origin,
            connection_option_id: Some(source.connection_option_id),
            protocol_endpoint_id: None,
            binding_id: binding.binding_id,
            binding_revision: binding.revision,
            model_configuration_id: binding.model_configuration_id,
            execution_model_configuration_id: None,
            billing_class: binding.billing_class,
            offer_ref,
        });
    }
    let mut entries = Vec::new();
    for binding in &source_bindings {
        check()?;
        let model = if catalog_model_ids.contains(&binding.model_configuration_id) {
            PriceModelIdentityV1::CatalogModel(binding.model_configuration_id.clone())
        } else {
            PriceModelIdentityV1::LocalModel(binding.model_configuration_id.clone())
        };
        let offer = binding
            .offer_ref
            .as_deref()
            .and_then(|offer_ref| catalog.model_data().offer(offer_ref));
        let rates = catalog
            .model_data()
            .price_rates
            .iter()
            .filter(|r| {
                offer.is_some()
                    && Some(r.offer_ref.as_str()) == binding.offer_ref.as_deref()
                    && r.model_configuration_id == binding.model_configuration_id
            })
            .collect::<Vec<_>>();
        let documented = official::documented_prices(catalog, binding);
        let mut currencies = rates
            .iter()
            .map(|r| r.currency.clone())
            .collect::<BTreeSet<_>>();
        currencies.extend(documented.iter().map(|p| p.currency.clone()));
        currencies.insert("USD".into());
        if let Some(budget) = budget_currencies.get(&binding.source_id) {
            currencies.extend(budget.iter().cloned());
        }
        currencies.extend(
            overrides
                .iter()
                .filter(|o| {
                    o.target.source_id == binding.source_id
                        && o.target.source_identity_digest == binding.source_identity_digest
                        && o.target.model_identity == model
                })
                .map(|o| o.target.currency.clone()),
        );
        for currency in currencies {
            for kind in [
                PriceValuationKindV1::UsageEstimate,
                PriceValuationKindV1::ApiEquivalent,
            ] {
                let target = PriceTargetV1 {
                    workspace_id: workspace.clone(),
                    source_id: binding.source_id.clone(),
                    source_identity_digest: binding.source_identity_digest.clone(),
                    model_identity: model.clone(),
                    currency: currency.clone(),
                    valuation_kind: kind,
                };
                // Subscription reference mappings belong to 19. Until supplied, API equivalent
                // has no guessed catalog reference; a source-specific manual value can exist.
                let catalog_rules = if kind == PriceValuationKindV1::UsageEstimate {
                    if let Some(mut rules) = official::rules(
                        &documented,
                        &currency,
                        catalog.official_snapshot().data_revision,
                    ) {
                        // Enriched components retain the exact current legacy base identity.
                        let bases = rates
                            .iter()
                            .filter(|r| r.currency == currency && r.schedule.is_none())
                            .collect::<Vec<_>>();
                        if let [base] = bases.as_slice() {
                            rules[0].rule_ref.id = base.price_rate_id.clone();
                        }
                        rules
                    } else {
                        rates
                            .iter()
                            .filter(|r| r.currency == currency)
                            .map(|r| {
                                Ok(CatalogPriceRuleV2 {
                                    rule_ref: PriceFactRefV1 {
                                        id: r.price_rate_id.clone(),
                                        revision: r.revision,
                                        digest: CanonicalDigest::of(*r)
                                            .map_err(|_| ControlReadError::Corrupt)?,
                                    },
                                    rates: TokenRatesV1::from_legacy(
                                        r.input_micros_per_million,
                                        r.output_micros_per_million,
                                    ),
                                    schedule: r.schedule.clone(),
                                })
                            })
                            .collect::<Result<Vec<_>, ControlReadError>>()?
                    }
                } else {
                    vec![]
                };
                let legacy_overrides =
                    if kind == PriceValuationKindV1::UsageEstimate && offer.is_some() {
                        legacy
                            .iter()
                            .filter(|o| {
                                Some(o.offer_ref.as_str()) == binding.offer_ref.as_deref()
                                    && o.model_configuration_id == binding.model_configuration_id
                                    && o.currency == currency
                                    && o.target_rule_id.as_ref().is_none_or(|id| {
                                        catalog_rules.iter().any(|r| &r.rule_ref.id == id)
                                    })
                            })
                            .cloned()
                            .collect()
                    } else {
                        vec![]
                    };
                let source_override = overrides.iter().find(|o| o.target == target).cloned();
                entries.push(PriceIndexEntryV1 {
                    target,
                    execution_binding_id: Some(binding.binding_id.clone()),
                    actual_offer_ref: offer.map(|o| o.offer_id.clone()),
                    reference_model_offer_ref: None,
                    catalog_rules,
                    legacy_overrides,
                    source_override,
                });
            }
        }
    }
    Ok(PriceControlFactsV1 {
        workspace_id: workspace,
        configuration_revision,
        revisions,
        source_bindings,
        entries,
        catalog_refs,
        effective,
        evaluated_at,
        catalog_model_ids,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use hiroute_application::prices::resolve_price_target;
    use hiroute_application_api::PriceTargetLocatorV1;
    use hiroute_domain::{PriceBillingContextV1, PriceUnknownReasonV1, SourcePriceSettingV1};
    use std::collections::BTreeMap;

    #[allow(dead_code)]
    mod fixture {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../management-storage/tests/repository/common.rs"
        ));
    }

    #[test]
    fn management_prices_resolve_the_workspace_override_through_the_shared_index() {
        let workspace = WorkspaceId::parse("enterprise/price-regression").unwrap();
        let source = fixture::source("t03-source");
        let revisions = RevisionSetV1 {
            target: 7,
            dependencies: BTreeMap::new(),
        };
        let target = PriceTargetV1 {
            workspace_id: workspace.clone(),
            source_id: source.source_id.clone(),
            source_identity_digest: source.lineage_digest.clone(),
            model_identity: PriceModelIdentityV1::LocalModel("model-1".into()),
            currency: "USD".into(),
            valuation_kind: PriceValuationKindV1::ApiEquivalent,
        };
        let override_value = SourcePriceOverrideV1 {
            target: target.clone(),
            revision: 2,
            setting: SourcePriceSettingV1::Set {
                rates: TokenRatesV1::from_legacy(120_000, 480_000),
            },
        };
        let catalog = crate::release_catalog::load_production_release_catalog().unwrap();
        let mut facts = build_price_facts(
            &catalog,
            None,
            PriceFactInputs {
                workspace: workspace.clone(),
                management: ComputeManagementStoredSnapshotV2 {
                    revisions: revisions.clone(),
                    sources: vec![source],
                },
                legacy_source_bindings: vec![],
                overrides: vec![override_value],
                legacy: vec![],
                revisions: revisions.clone(),
                effective: PriceSnapshotHandle::Unavailable(
                    PriceUnknownReasonV1::PriceNotCollected,
                ),
                evaluated_at: 100,
            },
            |_| Ok(BTreeSet::new()),
        )
        .unwrap();
        assert_eq!(facts.workspace_id, workspace);
        assert_eq!(facts.revisions, revisions);
        assert!(
            facts
                .entries
                .iter()
                .all(|entry| entry.target.workspace_id == workspace)
        );
        facts.effective = PriceSnapshotHandle::Available(Arc::new(
            PriceSnapshot::build(
                facts.configuration_revision,
                facts.catalog_refs.clone(),
                facts.entries.clone(),
            )
            .unwrap(),
        ));
        let (resolved, _, _) = resolve_price_target(
            &facts,
            &PriceTargetLocatorV1::Binding {
                binding_id: "binding-t03-source".into(),
            },
            "USD",
            PriceValuationKindV1::ApiEquivalent,
        )
        .unwrap();
        assert_eq!(resolved, target);
        let quote = facts
            .effective
            .freeze_price(
                &resolved,
                facts.evaluated_at,
                PriceBillingContextV1::StandardTokens,
            )
            .unwrap();
        assert_eq!(quote.exact_target.workspace_id, workspace);
        assert_eq!(
            quote.rates.input_uncached,
            hiroute_domain::TokenRateV1::known(120_000)
        );
        assert_eq!(
            quote.rates.output,
            hiroute_domain::TokenRateV1::known(480_000)
        );
        assert_eq!(quote.applied_override_refs[0].revision, 2);
    }
}
