//! Route a pinned attempt's execution key to the source binding in its price generation.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use hiroute_application::prices::{MAX_PRICE_TARGETS, PriceSnapshot, PriceSnapshotHandle};
use hiroute_domain::{
    CanonicalDigest, ExecutionPricingEvidenceV1, GatewayCandidatePricingIdentityV1,
    PriceBillingContextV1, PriceModelIdentityV1, PriceOriginV1, PriceTargetV1,
    PriceUnknownReasonV1,
};

use super::BundleError;

use crate::server::core_runtime::observation::RequestPriceSnapshot;
use crate::server::request_plan::RequestPriceBindingV1;

type PriceReferenceKey<'a> = (&'a str, &'a CanonicalDigest, &'a str);

pub(super) struct PriceReferences<'a> {
    snapshot: PriceSnapshotHandle,
    catalog: BTreeSet<PriceReferenceKey<'a>>,
    by_binding: BTreeMap<PriceReferenceKey<'a>, Vec<&'a PriceTargetV1>>,
}

impl<'a> PriceReferences<'a> {
    pub(super) fn new(prices: &'a Arc<PriceSnapshot>) -> Self {
        let mut references = Self {
            snapshot: PriceSnapshotHandle::Available(prices.clone()),
            catalog: BTreeSet::new(),
            by_binding: BTreeMap::new(),
        };
        for entry in prices.entries() {
            let target = &entry.target;
            let source = target.source_id.as_str();
            let digest = &target.source_identity_digest;
            if let PriceModelIdentityV1::CatalogModel(model) = &target.model_identity {
                references.catalog.insert((source, digest, model));
            }
            if let Some(binding) = &entry.execution_binding_id {
                references
                    .by_binding
                    .entry((source, digest, binding))
                    .or_default()
                    .push(target);
            }
        }
        references
    }

    pub(super) fn validate(
        &self,
        identity: &GatewayCandidatePricingIdentityV1,
        native_binding: Option<&str>,
        at: i64,
    ) -> Result<(), BundleError> {
        let source = identity.source_id.as_str();
        let digest = &identity.source_identity_digest;
        let Some((binding, targets)) = native_binding.and_then(|binding| {
            self.by_binding
                .get(&(source, digest, binding))
                .map(|targets| (binding, targets))
        }) else {
            return if self
                .catalog
                .contains(&(source, digest, &identity.model_configuration_id))
            {
                Ok(())
            } else {
                Err(BundleError::Dependencies)
            };
        };
        // Resolve the executed ID against the signed source binding for each published
        // currency and valuation basis. An unpriced native source is still a valid target.
        for &authored in targets {
            let target = PriceTargetV1 {
                model_identity: PriceModelIdentityV1::CatalogModel(
                    identity.model_configuration_id.clone(),
                ),
                ..authored.clone()
            };
            let quote = self
                .snapshot
                .freeze_execution_price(&target, binding, at, PriceBillingContextV1::StandardTokens)
                .map_err(|_| BundleError::Dependencies)?;
            let ambiguous = quote.origin == PriceOriginV1::Unknown
                && quote.actual_offer_ref.is_none()
                && quote
                    .unknown_reasons
                    .contains(&PriceUnknownReasonV1::UnverifiedOfferMapping);
            let wrong_offer = quote.origin != PriceOriginV1::Manual
                && quote
                    .actual_offer_ref
                    .as_ref()
                    .is_some_and(|offer| offer != &identity.actual_offer_ref);
            if ambiguous || wrong_offer {
                return Err(BundleError::Dependencies);
            }
        }
        Ok(())
    }
}

type Snapshot = Arc<dyn RequestPriceSnapshot>;

pub(super) fn capture(
    source_bindings: &BTreeMap<String, String>,
    bindings: &[RequestPriceBindingV1],
    capture: impl Fn(&[RequestPriceBindingV1]) -> Snapshot,
) -> Snapshot {
    if source_bindings.is_empty() || bindings.len() > MAX_PRICE_TARGETS {
        return capture(bindings);
    }
    let mut direct = Vec::new();
    let mut mapped = BTreeMap::new();
    // The publication compiler sorts bindings by execution key, model and profile.
    // Keep each execution's profiles together, even when two plans use one source binding.
    for group in bindings.chunk_by(|a, b| a.stable_binding_id == b.stable_binding_id) {
        let execution = &group[0].stable_binding_id;
        if let Some(source) = source_bindings.get(execution.as_ref()) {
            let source: Arc<str> = Arc::from(source.as_str());
            let mut targets = group.to_vec();
            for target in &mut targets {
                target.stable_binding_id = source.clone();
            }
            mapped.insert(execution.clone(), (source, capture(&targets)));
        } else {
            direct.extend_from_slice(group);
        }
    }
    let direct = capture(&direct);
    if mapped.is_empty() {
        return direct;
    }
    Arc::new(BoundPrices { direct, mapped })
}

struct BoundPrices {
    direct: Snapshot,
    mapped: BTreeMap<Arc<str>, (Arc<str>, Snapshot)>,
}

impl BoundPrices {
    fn resolve<'a>(&'a self, execution: &'a str) -> (&'a str, &'a dyn RequestPriceSnapshot) {
        match self.mapped.get(execution) {
            Some((binding, prices)) => (binding, prices.as_ref()),
            None => (execution, self.direct.as_ref()),
        }
    }
}

impl RequestPriceSnapshot for BoundPrices {
    fn freeze_attempt(
        &self,
        execution: &str,
        model: &str,
        profile: &str,
        at_ms: i64,
    ) -> ExecutionPricingEvidenceV1 {
        let (binding, prices) = self.resolve(execution);
        prices.freeze_attempt(binding, model, profile, at_ms)
    }

    fn freeze_spending_attempt(
        &self,
        execution: &str,
        model: &str,
        profile: &str,
        at_ms: i64,
        currency: &str,
    ) -> Option<ExecutionPricingEvidenceV1> {
        let (binding, prices) = self.resolve(execution);
        prices.freeze_spending_attempt(binding, model, profile, at_ms, currency)
    }
}
