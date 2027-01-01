//! Materialize one complete manifest, then admit it with the production Gateway validator.
use super::{credentials::Materials, inputs::Inputs, *};
use hiroute_application::prices::{PriceIndexEntryV1, PriceSnapshot, PriceSnapshotHandle};
use hiroute_control_protocol::{bundles::manifest_sha256, snapshots::*};
use hiroute_domain::*;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

impl ManagementSync {
    pub(super) fn assemble_and_publish(
        &self,
        now: u64,
        refresh: Option<&SnapshotStamp>,
    ) -> PortResult<v1::BundleVersion> {
        #[cfg(test)]
        self.at_refresh_checkpoint(RefreshCheckpoint::Capture);
        let inputs = Inputs::capture(self, refresh)?;
        let materials = Materials::capture(self, &inputs, now)?;
        let (credentials, decision_source_credentials) = materials.into_values();
        let prices = self.prices(&inputs, now)?;
        let mut memberships = BTreeMap::<String, BTreeSet<String>>::new();
        for candidate in &inputs.candidates {
            if candidate.connector_runtime == ConnectorRuntimeKind::BuiltinNative {
                memberships
                    .entry(inputs.source_id(candidate)?.into())
                    .or_default()
                    .insert(
                        candidate
                            .source_binding_id
                            .as_ref()
                            .unwrap_or(&candidate.stable_target_key)
                            .clone(),
                    );
            }
        }
        for mode in &inputs.classifiers {
            if let Some(binding) = super::credentials::decision_binding(mode)? {
                memberships
                    .entry(binding.source_id)
                    .or_default()
                    .insert(binding.consumer_binding_id);
            }
        }
        let network = NativeNetworkComponentV1 {
            schema_version: NATIVE_NETWORK_SNAPSHOT_SCHEMA_V1.into(),
            workspace_id: self.store.workspace().clone(),
            sources: memberships
                .into_iter()
                .map(|(id, bindings)| {
                    Ok(NativeNetworkSourceV1 {
                        network: inputs
                            .networks
                            .get(&id)
                            .cloned()
                            .ok_or_else(|| unavailable("snapshot.network.missing"))?,
                        binding_ids: bindings.into_iter().collect(),
                    })
                })
                .collect::<PortResult<_>>()?,
        };
        let spending = self.spending(&inputs, &credentials)?;
        let payload = serde_json::to_vec(inputs.projection.as_ref())
            .map_err(|_| invalid("snapshot.publication.encode"))?;
        let stamp = refresh.unwrap_or(&inputs.context.stamp);
        let previous_read_hmac_key = match (stamp.previous_key_epoch, stamp.previous_read_until_ms)
        {
            (Some(epoch), Some(until)) if until > now => {
                Some(self.hmac(epoch, now, Some(until))?)
            }
            (None, None) | (Some(_), Some(_)) => None,
            _ => return Err(invalid("snapshot.hmac.previous_window")),
        };
        let mut manifest = v1::BundleManifest {
            version: Some(v1::BundleVersion {
                workspace_id: self.store.workspace().to_string(),
                control_epoch: stamp.control_epoch.clone(),
                bundle_revision: stamp
                    .active_bundle_revision
                    .unwrap_or(0)
                    .checked_add(1)
                    .ok_or_else(|| invalid("snapshot.revision.overflow"))?,
                bundle_sha256: vec![],
            }),
            validity: Some(self.window(now, self.policy.manifest_ttl_ms, None)?),
            publication: Some(v1::SnapshotComponent {
                schema_version: GATEWAY_SNAPSHOT_SCHEMA_V3.into(),
                sha256: Sha256::digest(&payload).to_vec(),
                payload,
            }),
            pricing: Some(
                PricingSnapshotV1::encode_snapshot(self.store.workspace(), &prices)
                    .map_err(|_| invalid("snapshot.pricing.encode"))?,
            ),
            native_network: Some(
                network
                    .encode()
                    .map_err(|_| invalid("snapshot.network.encode"))?,
            ),
            credentials,
            write_hmac_key: Some(self.hmac(stamp.key_epoch, now, None)?),
            previous_read_hmac_key,
            managed_content_capture_enabled: stamp.content_capture_enabled.then_some(true),
            managed_upstream_capture_enabled: stamp.upstream_capture_enabled.then_some(true),
            upstream_capture_limits: stamp.upstream_capture_limits.to_wire(),
            decision_source_credentials,
            key_spending: spending
                .map(|value| value.encode())
                .transpose()
                .map_err(|_| invalid("snapshot.budget.encode"))?,
        };
        let digest = manifest_sha256(&manifest);
        manifest
            .version
            .as_mut()
            .expect("constructed version")
            .bundle_sha256 = digest.to_vec();
        // Reject before cloning the complete candidate into the Gateway validator.
        PgGatewaySnapshots::check_delivery_size(&manifest)?;
        let installer = hiroute_gateway::server::remote::bundle::BundleInstaller::new(
            self.store.workspace().clone(),
            self.clock.clone(),
            Err(NativeNetworkErrorV1::InvalidEnvironment),
        )
        .map_err(|_| unavailable("snapshot.validator.open"))?;
        installer
            .apply_verified_response(&v1::SyncConfigResponse {
                target_version: manifest.version.clone(),
                configuration: Some(v1::sync_config_response::Configuration::FullBundle(
                    manifest.clone(),
                )),
                ..Default::default()
            })
            .map_err(|_| unavailable("snapshot.validator.dependencies"))?;
        #[cfg(test)]
        self.at_refresh_checkpoint(RefreshCheckpoint::Publish);
        match self.store.publish_bundle(stamp, &manifest) {
            Err(error)
                if error.code == PortErrorCode::Conflict
                    && error.context == PgGatewaySnapshots::REFRESH_HEAD_ADVANCED =>
            {
                let version = self.reconcile_publication(stamp, manifest)?;
                let outcome = if refresh.is_some() {
                    "refresh_reused"
                } else {
                    "publication_reused"
                };
                eprintln!("management snapshot sync stage=publish outcome={outcome}");
                Ok(version)
            }
            result => result,
        }
    }

    fn prices(&self, inputs: &Inputs, now: u64) -> PortResult<PriceSnapshot> {
        let facts = super::super::prices::facts::build_price_facts(
            &self.catalog,
            None,
            super::super::prices::facts::PriceFactInputs {
                workspace: self.store.workspace().clone(),
                management: inputs.management.clone(),
                legacy_source_bindings: inputs.typed.clone(),
                overrides: inputs.overrides.clone(),
                legacy: vec![],
                revisions: inputs.context.stamp.configuration.clone(),
                effective: PriceSnapshotHandle::Unavailable(
                    PriceUnknownReasonV1::PriceNotCollected,
                ),
                evaluated_at: i64::try_from(now / 1000)
                    .map_err(|_| invalid("snapshot.pricing.clock"))?,
            },
            |source| Ok(inputs.budget_currencies(source)),
        )
        .map_err(|_| unavailable("snapshot.pricing.facts"))?;
        let mut entries = facts.entries;
        for mode in &inputs.classifiers {
            let Some(binding) = super::credentials::decision_binding(mode)? else {
                continue;
            };
            let digest =
                CanonicalDigest::of(&(&binding.endpoint, binding.wire_protocol, &binding.model))
                    .map_err(|_| invalid("snapshot.decision.price_identity"))?;
            let model =
                PriceModelIdentityV1::LocalModel(format!("decision/{}", &digest.as_str()[7..]));
            let mut currencies = inputs.budget_currencies(&binding.source_id);
            currencies.insert("USD".into());
            currencies.extend(
                inputs
                    .overrides
                    .iter()
                    .filter(|value| {
                        value.target.source_id == binding.source_id
                            && value.target.source_identity_digest == binding.source_lineage_digest
                            && value.target.model_identity == model
                    })
                    .map(|value| value.target.currency.clone()),
            );
            for currency in currencies {
                for valuation_kind in [
                    PriceValuationKindV1::UsageEstimate,
                    PriceValuationKindV1::ApiEquivalent,
                ] {
                    let target = PriceTargetV1 {
                        workspace_id: self.store.workspace().clone(),
                        source_id: binding.source_id.clone(),
                        source_identity_digest: binding.source_lineage_digest.clone(),
                        model_identity: model.clone(),
                        currency: currency.clone(),
                        valuation_kind,
                    };
                    if entries.iter().any(|entry| entry.target == target) {
                        continue;
                    }
                    entries.push(PriceIndexEntryV1 {
                        source_override: inputs
                            .overrides
                            .iter()
                            .find(|value| value.target == target)
                            .cloned(),
                        target,
                        execution_binding_id: None,
                        actual_offer_ref: None,
                        reference_model_offer_ref: None,
                        catalog_rules: vec![],
                        legacy_overrides: vec![],
                    });
                }
            }
        }
        PriceSnapshot::build(facts.configuration_revision, facts.catalog_refs, entries)
            .map_err(|_| invalid("snapshot.pricing.build"))
    }

    fn spending(
        &self,
        inputs: &Inputs,
        credentials: &[v1::CredentialLease],
    ) -> PortResult<Option<KeySpendingSnapshotV1>> {
        let mut budgets = BTreeMap::new();
        let mut bindings = Vec::new();
        for (source, keys) in &inputs.budget_bindings {
            for (key_id, budget_id) in keys {
                let selected = credentials
                    .iter()
                    .filter(|value| value.key_id == *key_id)
                    .map(|value| value.generation)
                    .collect::<BTreeSet<_>>();
                if selected.is_empty() {
                    continue;
                }
                if !budgets.contains_key(budget_id) {
                    let definition = inputs
                        .budgets
                        .get(budget_id)
                        .ok_or_else(|| unavailable("snapshot.budget.definition_missing"))?;
                    let period = self
                        .store
                        .budget_period(definition)?
                        .ok_or_else(|| unavailable("snapshot.budget.unprovisioned"))?;
                    // Keep the original deadline and binding. The quota gate checks expiry
                    // for this key at reservation and send, including after a snapshot refresh.
                    budgets.insert(budget_id.clone(), period);
                }
                for generation in selected {
                    bindings.push(KeySpendingBindingV1 {
                        key_id: key_id.clone(),
                        generation,
                        source_id: source.clone(),
                        budget_id: budget_id.clone(),
                    });
                }
            }
        }
        if bindings.is_empty() {
            return Ok(None);
        }
        bindings.sort_by(|a, b| {
            (&a.key_id, a.generation, &a.source_id).cmp(&(&b.key_id, b.generation, &b.source_id))
        });
        Ok(Some(KeySpendingSnapshotV1 {
            schema_version: KEY_SPENDING_SNAPSHOT_SCHEMA_V1.into(),
            budgets: budgets.into_values().collect(),
            bindings,
        }))
    }

    fn hmac(&self, epoch: u64, now: u64, cap: Option<u64>) -> PortResult<v1::HmacKey> {
        Ok(v1::HmacKey {
            key_epoch: epoch,
            key: self.store.hmac_material(epoch)?.expose().to_vec(),
            validity: Some(self.window(now, self.policy.hmac_ttl_ms, cap)?),
        })
    }
    fn window(&self, now: u64, ttl: u64, cap: Option<u64>) -> PortResult<v1::Validity> {
        let expiry = now
            .checked_add(ttl)
            .ok_or_else(|| invalid("snapshot.validity.overflow"))?;
        let expiry = cap.map_or(expiry, |cap| expiry.min(cap));
        if expiry <= now {
            return Err(unavailable("snapshot.material.expired"));
        }
        Ok(v1::Validity {
            issued_at_unix_ms: now.saturating_sub(self.policy.issuance_skew_ms),
            expires_at_unix_ms: expiry,
        })
    }
}
