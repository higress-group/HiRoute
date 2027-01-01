use hiroute_control_protocol::{bundles::manifest_sha256, snapshots::*, v1::BundleManifest};
use hiroute_domain::*;
fn budget() -> KeySpendingBudgetV1 {
    KeySpendingBudgetV1 {
        definition: KeyBudgetDefinitionV1 {
            budget_id: "budget/example".into(),
            revision: 1,
            display_name: "Example".into(),
            policy: KeyBudgetPolicyV1 {
                currency: "USD".into(),
                amount_micros: 100,
                renewal: None,
            },
        },
        budget_epoch: 1,
        period_id: "period/one".into(),
        expires_at_unix_ms: 2_000_000,
    }
}
#[test]
fn optional_quota_component_is_strict_and_bound_to_the_manifest_identity() {
    let value = KeySpendingSnapshotV1 {
        schema_version: KEY_SPENDING_SNAPSHOT_SCHEMA_V1.into(),
        budgets: vec![budget()],
        bindings: vec![],
    };
    let encoded = value.encode().unwrap();
    assert_eq!(
        KeySpendingSnapshotV1::decode(&encoded).unwrap().budgets[0]
            .definition
            .budget_id,
        "budget/example"
    );
    let mut manifest = BundleManifest::default();
    let absent = manifest_sha256(&manifest);
    manifest.key_spending = Some(encoded);
    assert_ne!(absent, manifest_sha256(&manifest));
    // A pre-extension decoder discards field 11. Its canonical manifest hash then
    // differs, so it rejects this limited-Key bundle rather than ignoring quota.
    let digest = manifest_sha256(&manifest);
    manifest.key_spending = None;
    assert_ne!(digest, manifest_sha256(&manifest));
    let mut encoded = value.encode().unwrap();
    encoded.payload.push(b' ');
    assert!(KeySpendingSnapshotV1::decode(&encoded).is_err());
}
#[test]
fn management_and_gateway_share_exact_policy_and_period_addressing() {
    let b = budget();
    let address = b.ledger_address("workspace", "epoch");
    assert_ne!(address, b.ledger_address("other", "epoch"));
    assert_ne!(address, b.ledger_address("workspace", "other"));
    let mut next = b.clone();
    next.period_id = "period/two".into();
    assert_ne!(address, next.ledger_address("workspace", "epoch"));
    next = b.clone();
    next.budget_epoch += 1;
    assert_ne!(
        b.ledger_policy_digest().unwrap(),
        next.ledger_policy_digest().unwrap()
    );
}
