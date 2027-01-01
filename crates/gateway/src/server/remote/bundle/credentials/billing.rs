//! Frozen decision price lookup does not consult spending authorities.
use super::SnapshotCredentials;
use hiroute_domain::*;

/// Index once while installing a publication. Multiple matching currencies need
/// an explicit billing policy and must not silently choose a monetary unit.
pub(super) fn decision_targets<'a>(
    prices: &'a PriceSnapshot,
    workspace: &str,
) -> impl Fn(&DecisionCredentialBindingV1) -> Option<PriceTargetV1> + use<'a> {
    let mut targets = std::collections::BTreeMap::new();
    for entry in prices.entries() {
        let target = &entry.target;
        if target.workspace_id.as_str() != workspace
            || target.valuation_kind != PriceValuationKindV1::UsageEstimate
        {
            continue;
        }
        let PriceModelIdentityV1::LocalModel(model) = &target.model_identity else {
            continue;
        };
        if model.starts_with("decision/") {
            targets
                .entry((
                    target.source_id.as_str(),
                    &target.source_identity_digest,
                    model.as_str(),
                ))
                .and_modify(|unique| *unique = None)
                .or_insert(Some(target));
        }
    }
    move |binding| {
        if binding.wire_protocol != DecisionWireProtocolV2::OpenaiDecisions {
            return None;
        }
        let digest =
            CanonicalDigest::of(&(&binding.endpoint, binding.wire_protocol, &binding.model))
                .ok()?;
        let model = format!("decision/{}", &digest.as_str()[7..]);
        targets
            .get(&(
                binding.source_id.as_str(),
                &binding.source_lineage_digest,
                model.as_str(),
            ))
            .copied()
            .flatten()
            .cloned()
    }
}

impl SnapshotCredentials {
    pub(super) fn freeze_decision_price(
        &self,
        target: &PriceTargetV1,
        at_ms: i64,
    ) -> Option<ExecutionPricingEvidenceV1> {
        let quote = PriceSnapshotHandle::Available(self.prices.clone())
            .freeze_price(target, at_ms / 1000, PriceBillingContextV1::StandardTokens)
            .ok()?;
        Some(ExecutionPricingEvidenceV1 {
            schema_version: EXECUTION_PRICING_SCHEMA_V1.into(),
            request_generation: Some(self.prices.generation_ref().clone()),
            captured_at_ms: at_ms,
            attempt_execution_at_ms: at_ms,
            unknown_reason: quote.unknown_reasons.first().copied(),
            quote: Some(quote),
            reference_quote: None,
            usage_semantics: UsageSemanticsV1 {
                frame_kind: UsageFrameKindV1::Cumulative,
                input: InputUsageMeaningV1::IncludesExclusiveCache,
                output: OutputUsageMeaningV1::IncludesReasoning,
                cache_buckets_exclusive: true,
            },
        })
    }
}
