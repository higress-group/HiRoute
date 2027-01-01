use super::*;
use hiroute_control_protocol::snapshots::PricingSnapshotV1;
use hiroute_domain::*;

fn priced_response(
    revision: u64,
    currencies: &[&str],
    rate: u64,
) -> (v1::SyncConfigResponse, DecisionCredentialBindingV1) {
    let (mut response, binding) = super::decision_credentials::shared_response(revision);
    let manifest = manifest(&mut response);
    let original =
        PricingSnapshotV1::decode(manifest.pricing.as_ref().unwrap(), &WorkspaceId::default())
            .unwrap();
    let mut entries = original.entries().cloned().collect::<Vec<_>>();
    let prototype = entries
        .iter()
        .find(|entry| entry.target.source_id == binding.source_id)
        .unwrap()
        .clone();
    let model =
        CanonicalDigest::of(&(&binding.endpoint, binding.wire_protocol, &binding.model)).unwrap();
    for currency in currencies {
        let mut entry = prototype.clone();
        // The business-model fixture uses a revision-scoped pricing identity.
        // Decision credentials bind the source lineage, which owns this quote.
        entry.target.source_identity_digest = binding.source_lineage_digest.clone();
        entry.target.model_identity =
            PriceModelIdentityV1::LocalModel(format!("decision/{}", &model.as_str()[7..]));
        entry.target.currency = (*currency).into();
        entry.execution_binding_id = None;
        entry.actual_offer_ref = None;
        entry.reference_model_offer_ref = None;
        entry.catalog_rules.clear();
        entry.legacy_overrides.clear();
        entry.source_override = Some(SourcePriceOverrideV1 {
            target: entry.target.clone(),
            revision,
            setting: SourcePriceSettingV1::Set {
                rates: TokenRatesV1::from_legacy(rate, rate * 2),
            },
        });
        entries.push(entry);
    }
    let prices = PriceSnapshot::build(
        revision,
        original.generation_ref().catalog_refs.clone(),
        entries,
    )
    .unwrap();
    manifest.pricing = Some(
        PricingSnapshotV1::from_snapshot(WorkspaceId::default(), &prices)
            .unwrap()
            .encode()
            .unwrap(),
    );
    reseal(&mut response);
    (response, binding)
}

fn snapshot(installer: &Arc<BundleInstaller>) -> Arc<super::super::context::RequestSnapshot> {
    installer
        .pin()
        .unwrap()
        .request_snapshot
        .as_ref()
        .unwrap()
        .clone()
}

#[tokio::test]
async fn unlimited_classifier_billing_uses_exact_pinned_price_without_enabling_quota() {
    let (_, installer) = clocked();
    let (first, binding) = priced_response(1, &["USD"], 300_000);
    installer.apply_verified_response(&first).unwrap();
    let old = snapshot(&installer);
    assert!(
        old.credentials
            .decision_spend_estimates(&binding, 100)
            .is_empty()
    );
    let admission = old
        .credentials
        .admit_decision_credentials(&binding)
        .unwrap();
    let request = DecisionCredentialLeaseRequestV1 {
        binding: binding.clone(),
        admitted_keys: admission.keys,
        excluded_key_ids: vec![],
        key_id: "key-primary-a".into(),
    };
    let scope = crate::ports::ExecutionScope::new(
        Instant::now() + Duration::from_secs(1),
        tokio_util::sync::CancellationToken::new(),
    );
    let lease = old
        .credentials
        .lease_decision_credential(&request, &scope)
        .await
        .unwrap()
        .unwrap();
    assert!(lease.spending_currency().unwrap().is_none());
    let price = old.credentials.decision_billing_price(&binding).unwrap();
    price.validate().unwrap();
    assert_eq!(
        price
            .quote
            .as_ref()
            .unwrap()
            .exact_target
            .source_identity_digest,
        binding.source_lineage_digest
    );
    assert_eq!(
        price.quote.as_ref().unwrap().rates.input_uncached,
        TokenRateV1::known(300_000)
    );
    let (second, _) = priced_response(2, &["USD"], 900_000);
    installer.apply_verified_response(&second).unwrap();
    let new = snapshot(&installer);
    assert_eq!(
        new.credentials
            .decision_billing_price(&binding)
            .unwrap()
            .quote
            .unwrap()
            .rates
            .input_uncached,
        TokenRateV1::known(900_000)
    );
    assert_eq!(
        old.credentials.decision_billing_price(&binding).unwrap(),
        price
    );
    let mut unrelated = binding;
    unrelated.source_lineage_digest = CanonicalDigest::of_bytes(b"other-source-lineage");
    assert!(old.credentials.decision_billing_price(&unrelated).is_none());
}

#[test]
fn missing_or_multiple_classifier_currency_targets_stay_unknown() {
    for currencies in [&[][..], &["USD", "EUR"][..]] {
        let (_, installer) = clocked();
        let (response, binding) = priced_response(1, currencies, 300_000);
        installer.apply_verified_response(&response).unwrap();
        let snapshot = snapshot(&installer);
        assert!(
            snapshot
                .credentials
                .decision_billing_price(&binding)
                .is_none()
        );
        assert!(
            snapshot
                .credentials
                .decision_spend_estimates(&binding, 100)
                .is_empty()
        );
    }
}

#[test]
fn published_price_from_another_source_lineage_cannot_price_a_decision() {
    let (_, installer) = clocked();
    let (mut response, binding) = priced_response(1, &["USD"], 300_000);
    let manifest = manifest(&mut response);
    let original =
        PricingSnapshotV1::decode(manifest.pricing.as_ref().unwrap(), &WorkspaceId::default())
            .unwrap();
    let mut entries = original.entries().cloned().collect::<Vec<_>>();
    let decision = entries.iter_mut().find(|entry|
        matches!(&entry.target.model_identity, PriceModelIdentityV1::LocalModel(id) if id.starts_with("decision/"))).unwrap();
    decision.target.source_identity_digest = CanonicalDigest::of_bytes(b"other-source-lineage");
    decision.source_override.as_mut().unwrap().target = decision.target.clone();
    let prices =
        PriceSnapshot::build(1, original.generation_ref().catalog_refs.clone(), entries).unwrap();
    manifest.pricing = Some(
        PricingSnapshotV1::from_snapshot(WorkspaceId::default(), &prices)
            .unwrap()
            .encode()
            .unwrap(),
    );
    reseal(&mut response);
    installer.apply_verified_response(&response).unwrap();
    assert!(
        snapshot(&installer)
            .credentials
            .decision_billing_price(&binding)
            .is_none()
    );
}
