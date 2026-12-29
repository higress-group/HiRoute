//! Convert only exact supplier/product/wire scopes and evaluable documented conditions.
use super::*;
use hiroute_domain::{DocumentedModelPriceV1, PriceUnknownReasonV1, TokenRateV1};

mod time_windows;

pub(super) fn documented_prices<'a>(
    catalog: &'a TrustedReleaseCatalog,
    binding: &PriceSourceBinding,
) -> Vec<&'a DocumentedModelPriceV1> {
    if binding.offer_ref.is_none() {
        return vec![];
    }
    let Some(resolved) = binding
        .connection_option_id
        .as_deref()
        .and_then(|id| catalog.resolve_connection_option(id).ok())
    else {
        return vec![];
    };
    let capabilities = catalog
        .model_data()
        .model_endpoint_capabilities
        .iter()
        .filter(|cap| {
            cap.model_configuration_id == binding.model_configuration_id
                && cap.connector_id == resolved.connector.connector_id
                && cap.connector_revision == resolved.connector.revision
                && cap.endpoint_profile_id == resolved.endpoint_profile.endpoint_profile_id
                && cap.endpoint_profile_revision == resolved.endpoint_profile.revision
                && binding
                    .protocol_endpoint_id
                    .as_ref()
                    .is_none_or(|id| &cap.protocol_endpoint_id == id)
        });
    let scopes = capabilities
        .flat_map(|cap| hiroute_integrations::compute::matching_endpoint_metadata(catalog, cap))
        .collect::<Vec<_>>();
    let Some(data) = catalog.complete_official_data() else {
        return vec![];
    };
    data.pricing_facts
        .iter()
        .filter(|price| {
            scopes.iter().any(|binding| {
                binding.product_key == price.product_key
                    && binding.model_key == price.model_key
                    && binding.upstream_model_id == price.upstream_model_id
            })
        })
        .collect()
}

fn rates(schedule: &hiroute_domain::DocumentedPriceScheduleV1) -> TokenRatesV1 {
    let rate = |keys: &[&str], absent| {
        let matches = keys
            .iter()
            .filter_map(|key| schedule.rates.get(*key))
            .collect::<Vec<_>>();
        match matches.as_slice() {
            [] => TokenRateV1::unknown(absent),
            [value] => TokenRateV1::parse_decimal(value).unwrap_or_else(|_| {
                TokenRateV1::unknown(PriceUnknownReasonV1::UnsupportedBillingCondition)
            }),
            _ => TokenRateV1::unknown(PriceUnknownReasonV1::AmbiguousRule),
        }
    };
    TokenRatesV1 {
        input_uncached: rate(
            &["input", "input-cache-miss"],
            PriceUnknownReasonV1::PriceNotCollected,
        ),
        output: rate(&["output"], PriceUnknownReasonV1::PriceNotCollected),
        cache_read: rate(
            &["cache-read", "input-cache-hit"],
            PriceUnknownReasonV1::CacheRateNotCollected,
        ),
        cache_write: rate(
            &["cache-write"],
            PriceUnknownReasonV1::CacheRateNotCollected,
        ),
    }
}

pub(super) fn rules(
    prices: &[&DocumentedModelPriceV1],
    currency: &str,
    revision: u64,
) -> Option<Vec<CatalogPriceRuleV2>> {
    if prices.is_empty() {
        return None;
    }
    let matching = prices
        .iter()
        .filter(|p| p.currency == currency)
        .copied()
        .collect::<Vec<_>>();
    // Presence of this product's documentation is authoritative even when its currency/components
    // or conditions cannot be evaluated. Never fall through to a two-component legacy price.
    let selected = match matching.as_slice() {
        [price] => Some(*price),
        _ => None,
    };
    let compiled = selected.and_then(time_windows::compile);
    let digest = CanonicalDigest::of(&matching).ok()?;
    let base = CatalogPriceRuleV2 {
        rule_ref: PriceFactRefV1 {
            id: format!(
                "documented/{}",
                &CanonicalDigest::of(&matching.iter().map(|p| &p.pricing_key).collect::<Vec<_>>())
                    .ok()?
                    .as_str()[7..]
            ),
            revision,
            digest,
        },
        rates: TokenRatesV1::unknown(if matching.len() > 1 {
            PriceUnknownReasonV1::AmbiguousRule
        } else {
            PriceUnknownReasonV1::UnsupportedBillingCondition
        }),
        schedule: None,
    };
    Some(match compiled {
        None => vec![base],
        Some(compiled) => compiled
            .into_iter()
            .enumerate()
            .map(|(index, (rates, schedule))| {
                let mut rule = base.clone();
                if index != 0 {
                    rule.rule_ref.id.push_str(&format!("/{index}"));
                }
                rule.rates = rates;
                rule.schedule = schedule;
                rule
            })
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn price() -> DocumentedModelPriceV1 {
        serde_json::from_value(json!({"pricing_key":"product/model/id","product_key":"product","model_key":"model","upstream_model_id":"id","currency":"USD","unit":"per-1m-tokens","price_state":"exact","evidence_refs":["source"],"schedules":[{"schedule_key":"standard","condition":{"kind":"unconditional"},"application":"whole-request","rates":{"input":"0","output":"12.5","cache-read":"0.025","cache-write":"0.1"}}]})).unwrap()
    }
    #[test]
    fn gpt62_conditional_tiers_never_fall_through_to_standard_or_legacy_rates() {
        let bundle: serde_json::Value = serde_json::from_slice(include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../assets/release-facts/current/bundle/official-model-data.json"
        )))
        .unwrap();
        for model in ["gpt-6.2-astra", "gpt-6.2-sol"] {
            let value = bundle["data"]["pricing_facts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p["model_key"] == model)
                .unwrap();
            let price: DocumentedModelPriceV1 = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(price.schedules.len(), 18);
            let compiled = rules(&[&price], "USD", 19).unwrap();
            assert_eq!(compiled.len(), 1);
            assert_eq!(
                compiled[0].rates,
                TokenRatesV1::unknown(PriceUnknownReasonV1::UnsupportedBillingCondition)
            );
        }
    }
    #[test]
    fn unsupported_price_dimensions_do_not_freeze_a_precise_quote() {
        use hiroute_application::prices::{PriceIndexEntryV1, PriceSnapshot, PriceSnapshotHandle};
        use hiroute_domain::*;

        let snapshot: OfficialModelSnapshotV1 = serde_json::from_slice(include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../assets/release-facts/current/bundle/official-model-data.json"
        )))
        .unwrap();
        snapshot.validate().unwrap();
        let monday = 1_798_416_000; // 2026-12-28 00:00 UTC
        // The meter only has an attempt clock. Neither endpoint of a crossing can
        // establish the correct price without the completion and calendar contract.
        let examples = [
            ("cross into peak", monday + 3540, Some(monday + 3660)),
            ("cross out of peak", monday + 14340, Some(monday + 14460)),
            ("holiday", 1_790_816_400, Some(1_790_816_520)),
            ("makeup weekend", 1_789_866_000, Some(1_789_866_120)),
            ("missing completion", monday + 3660, None),
        ];
        for (product, id) in [
            ("openai-platform-global", "gpt-6.3-astra"),
            ("deepseek-platform", "deepseek-flash"),
            ("bailian-payg-cn", "deepseek-v4.1-flash-1214"),
            (
                "bailian-payg-ap-southeast-1-international",
                "deepseek-v4.1-flash-1214",
            ),
            ("volcengine-ark-payg-cn", "deepseek-v4-1-flash-261214"),
            ("vertex-gemini", "gemini-4-neon"),
            ("vertex-gemini", "gemini-helium"),
        ] {
            let price = snapshot
                .data
                .pricing_facts
                .iter()
                .find(|p| p.product_key == product && p.upstream_model_id == id)
                .unwrap();
            let target = PriceTargetV1 {
                workspace_id: WorkspaceId::default(),
                source_id: product.into(),
                source_identity_digest: CanonicalDigest::of_bytes(product.as_bytes()),
                model_identity: PriceModelIdentityV1::CatalogModel(id.into()),
                currency: price.currency.clone(),
                valuation_kind: PriceValuationKindV1::UsageEstimate,
            };
            let entry = PriceIndexEntryV1 {
                target: target.clone(),
                execution_binding_id: None,
                actual_offer_ref: Some("fixture".into()),
                reference_model_offer_ref: None,
                catalog_rules: rules(&[price], &price.currency, snapshot.data_revision).unwrap(),
                legacy_overrides: vec![],
                source_override: None,
            };
            let handle = PriceSnapshotHandle::Available(std::sync::Arc::new(
                PriceSnapshot::build(1, vec![], vec![entry]).unwrap(),
            ));
            for (case, start, completion) in examples {
                for at in [Some(start), completion].into_iter().flatten() {
                    let quote = handle
                        .freeze_price(&target, at, PriceBillingContextV1::StandardTokens)
                        .unwrap();
                    assert_eq!(
                        quote.rates,
                        TokenRatesV1::unknown(PriceUnknownReasonV1::UnsupportedBillingCondition),
                        "{product}/{id}: {case} at {at}"
                    );
                    assert!(quote.applied_schedule.is_none());
                }
            }
        }
    }

    #[test]
    fn model_prices_preserve_four_components_zero_currency_and_unsupported_conditions() {
        let mut p = price();
        let rule = rules(&[&p], "USD", 3).unwrap().remove(0);
        assert_eq!(rule.rates.input_uncached, TokenRateV1::known(0));
        assert_eq!(rule.rates.output, TokenRateV1::known(12_500_000));
        assert_eq!(rule.rates.cache_read, TokenRateV1::known(25_000));
        assert_eq!(rule.rates.cache_write, TokenRateV1::known(100_000));
        assert_ne!(rules(&[&p], "CNY", 3).unwrap()[0].rates, rule.rates);
        p.schedules[0]
            .condition
            .insert("maximum_input_tokens".into(), json!(100));
        assert_eq!(
            rules(&[&p], "USD", 3).unwrap()[0].rates,
            TokenRatesV1::unknown(PriceUnknownReasonV1::UnsupportedBillingCondition)
        );
        assert!(rules(&[], "USD", 3).is_none());
    }
    #[test]
    fn model_documented_time_windows_keep_complements_finite_boundaries_and_four_components() {
        use hiroute_application::prices::{PriceIndexEntryV1, PriceSnapshot, PriceSnapshotHandle};
        use hiroute_domain::*;
        let mut p = price();
        let mut peak = p.schedules[0].clone();
        peak.schedule_key = "peak".into();
        peak.condition = serde_json::from_value(json!({"kind":"time-window","timezone":"UTC",
            "days":["monday"],"windows":[{"start":"01:00","end":"02:00"}],
            "effective_from":345600,"effective_until":950400}))
        .unwrap();
        peak.rates.insert("input".into(), "2".into());
        let mut rest = p.schedules[0].clone();
        rest.schedule_key = "off-peak".into();
        rest.condition = serde_json::from_value(
            json!({"kind":"time-window-complement","complement_of":"peak","timezone":"UTC"}),
        )
        .unwrap();
        p.schedules = vec![rest, peak];
        let target = PriceTargetV1 {
            workspace_id: WorkspaceId::default(),
            source_id: "source/price-window".into(),
            source_identity_digest: CanonicalDigest::of_bytes(b"source"),
            model_identity: PriceModelIdentityV1::CatalogModel("model".into()),
            currency: "USD".into(),
            valuation_kind: PriceValuationKindV1::UsageEstimate,
        };
        let entry = PriceIndexEntryV1 {
            target: target.clone(),
            execution_binding_id: None,
            actual_offer_ref: Some("offer".into()),
            reference_model_offer_ref: None,
            catalog_rules: rules(&[&p], "USD", 3).unwrap(),
            legacy_overrides: vec![],
            source_override: None,
        };
        let handle = PriceSnapshotHandle::Available(std::sync::Arc::new(
            PriceSnapshot::build(1, vec![], vec![entry]).unwrap(),
        ));
        for (at, input) in [
            (345600, Some(0)),
            (349199, Some(0)),
            (349200, Some(2_000_000)),
            (352799, Some(2_000_000)),
            (352800, Some(0)),
            (950399, Some(0)),
            (950400, None),
            (345599, None),
        ] {
            let quote = handle
                .freeze_price(&target, at, PriceBillingContextV1::StandardTokens)
                .unwrap();
            match input {
                Some(value) => {
                    assert_eq!(
                        quote.rates.input_uncached,
                        TokenRateV1::known(value),
                        "{at}"
                    );
                    assert_eq!(quote.rates.cache_read, TokenRateV1::known(25_000));
                }
                None => assert!(
                    matches!(quote.rates.input_uncached, TokenRateV1::Unknown { .. }),
                    "{at}"
                ),
            }
        }
        p.schedules[1].condition.remove("effective_until");
        assert!(p.schedules[1].compiled_time_windows().is_err());
        p.schedules[1].condition.remove("effective_from");
        assert!(p.schedules[1].compiled_time_windows().unwrap().is_none());
        assert_eq!(
            rules(&[&p], "USD", 3).unwrap()[0].rates,
            TokenRatesV1::unknown(PriceUnknownReasonV1::UnsupportedBillingCondition)
        );
    }
}
