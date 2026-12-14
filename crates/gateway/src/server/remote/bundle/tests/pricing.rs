use super::*;
use hiroute_application::prices::{PriceIndexEntryV1, PriceSnapshot};
use hiroute_control_protocol::snapshots::PricingSnapshotV1;
use hiroute_domain::{
    CanonicalDigest, PriceModelIdentityV1, PriceOriginV1, SourcePriceOverrideV1,
    SourcePriceSettingV1, TokenRateV1, TokenRatesV1,
};
use sha2::{Digest, Sha256};

fn native_response(
    revision: u64,
    change: impl FnOnce(&mut PriceIndexEntryV1) -> Option<PriceIndexEntryV1>,
) -> v1::SyncConfigResponse {
    let mut response = fixture::full_response(revision, 1_000_000, 120_000, None);
    let manifest = manifest(&mut response);
    let component = manifest.publication.as_mut().unwrap();
    let mut publication: crate::server::publication::GatewayPublicationSnapshotV3 =
        serde_json::from_slice(&component.payload).unwrap();
    let candidate = &mut publication.aliases[0].candidates[0];
    candidate.source_binding_id = Some("binding-primary".into());
    candidate.stable_target_key = "execution/pinned-plan/primary".into();
    candidate
        .pricing_identity
        .as_mut()
        .unwrap()
        .model_configuration_id = "model/source-local/compiled-identity".into();
    for profile in &mut candidate.protocol_profiles {
        profile.capability.model_configuration_id = "model/source-local/compiled-identity".into();
    }
    candidate.protocol_profile_digest =
        hiroute_domain::CanonicalDigest::of(&candidate.protocol_profiles).unwrap();
    publication.payload_digest = publication.canonical_digest().unwrap();
    component.payload = serde_json::to_vec(&publication).unwrap();
    component.sha256 = Sha256::digest(&component.payload).to_vec();
    let snapshot =
        PricingSnapshotV1::decode(manifest.pricing.as_ref().unwrap(), &WorkspaceId::default())
            .unwrap();
    let mut entries = snapshot.entries().cloned().collect::<Vec<_>>();
    let primary = entries
        .iter_mut()
        .find(|entry| entry.target.source_id == "source-primary")
        .unwrap();
    primary.target.model_identity = PriceModelIdentityV1::LocalModel("user-provider-model".into());
    if let Some(extra) = change(primary) {
        entries.push(extra);
    }
    let snapshot = PriceSnapshot::build(
        revision,
        snapshot.generation_ref().catalog_refs.clone(),
        entries,
    )
    .unwrap();
    manifest.pricing = Some(
        PricingSnapshotV1::from_snapshot(WorkspaceId::default(), &snapshot)
            .unwrap()
            .encode()
            .unwrap(),
    );
    reseal(&mut response);
    response
}

#[test]
fn user_native_local_price_uses_published_source_binding() {
    let (_, installer) = clocked();
    let response = native_response(1, |primary| {
        let mut euro = primary.clone();
        euro.target.currency = "EUR".into();
        euro.actual_offer_ref = None;
        euro.catalog_rules.clear();
        euro.source_override = Some(SourcePriceOverrideV1 {
            target: euro.target.clone(),
            revision: 1,
            setting: SourcePriceSettingV1::Set {
                rates: TokenRatesV1::from_legacy(300_000, 900_000),
            },
        });
        Some(euro)
    });
    installer.apply_verified_response(&response).unwrap();
    let request = GatewayRequestAuthority::new(installer.clone())
        .begin(
            IngressProtocol::Responses,
            Some("Bearer enterprise-client-v1"),
        )
        .unwrap();
    let alias = request
        .authorize_alias("enterprise-smoke", Instant::now())
        .unwrap();
    let binding = alias
        .pricing_bindings()
        .iter()
        .find(|binding| binding.stable_binding_id.as_ref() == "execution/pinned-plan/primary")
        .unwrap();
    // V2 uses the direct binding and a different rate. V1 must retain its price mapping.
    installer
        .apply_verified_response(&fixture::full_response(2, 1_000_000, 120_000, None))
        .unwrap();
    let prices = alias
        .request_snapshot()
        .unwrap()
        .capture_prices(alias.pricing_bindings(), 1_000_000);
    let evidence = prices.freeze_attempt(
        &binding.stable_binding_id,
        &binding.model_configuration_id,
        &binding.profile_digest,
        1_000_000,
    );
    evidence.validate().unwrap();
    let quote = evidence.quote.unwrap();
    assert_eq!(
        quote
            .generation_ref
            .as_ref()
            .unwrap()
            .configuration_revision,
        1
    );
    assert_eq!(quote.rates.input_uncached, TokenRateV1::known(1_000_000));
    assert_eq!(
        quote.exact_target.model_identity,
        PriceModelIdentityV1::CatalogModel("model/source-local/compiled-identity".into())
    );
    assert_eq!(quote.actual_offer_ref.as_deref(), Some("offer-primary-v1"));
    let euro = prices
        .freeze_spending_attempt(
            &binding.stable_binding_id,
            &binding.model_configuration_id,
            &binding.profile_digest,
            1_000_000,
            "EUR",
        )
        .unwrap();
    euro.validate().unwrap();
    let euro = euro.quote.unwrap();
    assert_eq!(euro.origin, PriceOriginV1::Manual);
    assert_eq!(euro.rates.input_uncached, TokenRateV1::known(300_000));
    assert_eq!(euro.exact_target.currency, "EUR");
    assert_eq!(
        euro.exact_target.model_identity,
        quote.exact_target.model_identity
    );
    assert_eq!(euro.generation_ref, quote.generation_ref);

    for (execution, model, profile) in [
        (
            "binding-primary",
            binding.model_configuration_id.as_ref(),
            binding.profile_digest.as_ref(),
        ),
        (
            binding.stable_binding_id.as_ref(),
            "user-provider-model",
            binding.profile_digest.as_ref(),
        ),
        (
            binding.stable_binding_id.as_ref(),
            binding.model_configuration_id.as_ref(),
            "another-profile",
        ),
    ] {
        assert!(
            prices
                .freeze_attempt(execution, model, profile, 1_000_000)
                .quote
                .is_none()
        );
    }
}

#[test]
fn uncollected_native_price_can_install_without_a_catalog_offer() {
    let (_, installer) = clocked();
    let response = native_response(1, |primary| {
        primary.catalog_rules.clear();
        primary.actual_offer_ref = None;
        None
    });
    installer.apply_verified_response(&response).unwrap();
}

#[test]
fn exact_catalog_identity_still_accepts_entries_without_an_execution_binding() {
    let (_, installer) = clocked();
    let response = native_response(1, |primary| {
        primary.target.model_identity =
            PriceModelIdentityV1::CatalogModel("model/source-local/compiled-identity".into());
        primary.execution_binding_id = None;
        None
    });
    installer.apply_verified_response(&response).unwrap();
}

#[test]
fn invalid_native_price_references_retain_the_active_bundle() {
    let (_, installer) = clocked();
    installer
        .apply_verified_response(&native_response(1, |_| None))
        .unwrap();
    let active = installer.pin().unwrap();
    for fault in [
        "missing binding",
        "execution key",
        "source",
        "digest",
        "offer",
        "ambiguous binding",
    ] {
        let response = native_response(2, |entry| {
            match fault {
                "missing binding" => entry.execution_binding_id = None,
                "execution key" => {
                    entry.execution_binding_id = Some("execution/pinned-plan/primary".into())
                }
                "source" => entry.target.source_id = "another-source".into(),
                "digest" => {
                    entry.target.source_identity_digest =
                        CanonicalDigest::of_bytes(b"other source revision")
                }
                "offer" => entry.actual_offer_ref = Some("another-offer".into()),
                "ambiguous binding" => {
                    let mut other = entry.clone();
                    other.target.model_identity =
                        PriceModelIdentityV1::LocalModel("another-model".into());
                    return Some(other);
                }
                _ => unreachable!(),
            }
            None
        });
        assert_eq!(
            installer.apply_verified_response(&response).err(),
            Some(BundleError::Dependencies),
            "{fault}"
        );
        assert!(Arc::ptr_eq(&active, &installer.pin().unwrap()), "{fault}");
    }
}
