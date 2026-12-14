use hiroute_application::prices::{CatalogPriceRuleV2, PriceIndexEntryV1, PriceSnapshot};
use hiroute_control_protocol::snapshots::{
    NATIVE_NETWORK_SNAPSHOT_SCHEMA_V1, NativeNetworkComponentV1, NativeNetworkSourceV1,
    PricingSnapshotV1,
};
use hiroute_domain::*;

pub fn pricing() -> PricingSnapshotV1 {
    let rule = PriceFactRefV1 {
        id: "sample-base".into(),
        revision: 1,
        digest: CanonicalDigest::of_bytes(b"sample-base"),
    };
    let entry = PriceIndexEntryV1 {
        target: PriceTargetV1 {
            workspace_id: WorkspaceId::default(),
            source_id: "source-a".into(),
            source_identity_digest: CanonicalDigest::of_bytes(b"source-a"),
            model_identity: PriceModelIdentityV1::CatalogModel("sample-model".into()),
            currency: "USD".into(),
            valuation_kind: PriceValuationKindV1::UsageEstimate,
        },
        execution_binding_id: Some("binding-a".into()),
        actual_offer_ref: Some("sample-offer".into()),
        reference_model_offer_ref: None,
        catalog_rules: vec![CatalogPriceRuleV2 {
            rule_ref: rule.clone(),
            rates: TokenRatesV1::from_legacy(1_200_000, 4_800_000),
            schedule: None,
        }],
        legacy_overrides: vec![],
        source_override: None,
    };
    let snapshot = PriceSnapshot::build(1, vec![rule], vec![entry]).unwrap();
    PricingSnapshotV1::from_snapshot(WorkspaceId::default(), &snapshot).unwrap()
}

pub fn native_network() -> NativeNetworkComponentV1 {
    let policies = [
        (
            "source-b",
            NativeNetworkPolicyV1::Manual {
                proxy_url: "http://proxy.example:8080".into(),
                no_proxy: ".bypass.example".into(),
            },
        ),
        ("source-a", NativeNetworkPolicyV1::Direct),
        ("source-c", NativeNetworkPolicyV1::Inherit),
    ];
    NativeNetworkComponentV1 {
        schema_version: NATIVE_NETWORK_SNAPSHOT_SCHEMA_V1.into(),
        workspace_id: WorkspaceId::default(),
        sources: policies
            .into_iter()
            .enumerate()
            .map(|(index, (id, policy))| NativeNetworkSourceV1 {
                network: NativeSourceNetworkRecordV1 {
                    schema: NATIVE_SOURCE_NETWORK_SCHEMA_V1.into(),
                    source_id: id.into(),
                    lineage_digest: CanonicalDigest::of_bytes(id.as_bytes()),
                    network_revision: 1,
                    policy: policy.normalized().unwrap(),
                },
                binding_ids: vec![format!("binding-{}", ['b', 'a', 'c'][index])],
            })
            .collect(),
    }
}
