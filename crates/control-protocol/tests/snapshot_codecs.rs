mod support;

use hiroute_control_protocol::snapshots::{
    NativeNetworkComponentV1, PricingSnapshotV1, SnapshotCodecError,
};
use hiroute_control_protocol::v1::SnapshotComponent;
use hiroute_domain::PriceSnapshotHandle;
use hiroute_domain::*;
use prost::Message;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::sync::Arc;

fn environment() -> Result<NativeProxyEnvironmentV1, NativeNetworkErrorV1> {
    NativeProxyEnvironmentV1::from_variables(
        "sample-gateway-process".into(),
        [("HTTPS_PROXY".into(), "http://inherited.example:9090".into())],
    )
}

fn pricing_sample() -> SnapshotComponent {
    let component = support::pricing().encode().unwrap();
    SnapshotComponent::decode(component.encode_to_vec().as_slice()).unwrap()
}

fn network_sample() -> SnapshotComponent {
    let component = support::native_network().encode().unwrap();
    SnapshotComponent::decode(component.encode_to_vec().as_slice()).unwrap()
}

fn edit_payload(component: &mut SnapshotComponent, edit: impl FnOnce(&mut serde_json::Value)) {
    let mut payload: serde_json::Value = serde_json::from_slice(&component.payload).unwrap();
    edit(&mut payload);
    component.payload = serde_json::to_vec(&payload).unwrap();
    component.sha256 = Sha256::digest(&component.payload).to_vec();
}

#[test]
fn pricing_sample_rebuilds_exact_generation_and_production_quote() {
    let expected = support::pricing();
    let component = pricing_sample();
    let snapshot = PricingSnapshotV1::decode(&component, &WorkspaceId::default()).unwrap();
    assert_eq!(snapshot.generation_ref(), &expected.generation);
    assert_eq!(
        PricingSnapshotV1::from_snapshot(WorkspaceId::default(), &snapshot)
            .unwrap()
            .encode()
            .unwrap()
            .encode_to_vec(),
        component.encode_to_vec()
    );
    let target = expected.entries[0].target.clone();
    let quote = PriceSnapshotHandle::Available(Arc::new(snapshot))
        .freeze_execution_price(
            &target,
            "binding-a",
            100,
            PriceBillingContextV1::StandardTokens,
        )
        .unwrap();
    assert_eq!(quote.rates.input_uncached, TokenRateV1::known(1_200_000));
    assert_eq!(quote.rates.output, TokenRateV1::known(4_800_000));
    assert_eq!(quote.actual_offer_ref.as_deref(), Some("sample-offer"));
    assert_eq!(quote.origin, PriceOriginV1::Catalog);
    assert_eq!(
        quote.rates.cache_read,
        TokenRateV1::unknown(PriceUnknownReasonV1::CacheRateNotCollected)
    );
}

#[test]
fn network_sample_uses_bound_policies_and_explicit_frozen_environment() {
    let component = network_sample();
    let registry =
        NativeNetworkComponentV1::decode(&component, &WorkspaceId::default(), environment())
            .unwrap();
    let snapshot = registry.pin().unwrap();
    let destination = NativeNetworkDestinationV1::from_url("https://api.example/v1").unwrap();
    assert!(
        snapshot
            .resolve_binding("binding-a", &destination)
            .unwrap()
            .1
            .proxy
            .is_none()
    );
    assert_eq!(
        snapshot
            .resolve_binding("binding-b", &destination)
            .unwrap()
            .1
            .proxy
            .unwrap()
            .host,
        "proxy.example"
    );
    assert_eq!(
        snapshot
            .resolve_binding("binding-c", &destination)
            .unwrap()
            .1
            .proxy
            .unwrap()
            .host,
        "inherited.example"
    );
    let bypass = NativeNetworkDestinationV1::from_url("https://api.bypass.example/v1").unwrap();
    assert!(
        snapshot
            .resolve_binding("binding-b", &bypass)
            .unwrap()
            .1
            .proxy
            .is_none()
    );
    assert!(
        snapshot
            .resolve_binding("unpublished-binding", &destination)
            .is_err()
    );
    let exported = NativeNetworkComponentV1::from_snapshot(WorkspaceId::default(), &snapshot)
        .unwrap()
        .encode()
        .unwrap();
    assert_eq!(exported.encode_to_vec(), component.encode_to_vec());
}

#[test]
fn component_hash_schema_workspace_and_unknown_fields_are_checked() {
    let mut bad = pricing_sample();
    bad.payload.push(b' ');
    assert!(matches!(
        PricingSnapshotV1::decode(&bad, &WorkspaceId::default()),
        Err(SnapshotCodecError::Integrity)
    ));
    bad = pricing_sample();
    bad.schema_version = "unknown/v1".into();
    assert!(matches!(
        PricingSnapshotV1::decode(&bad, &WorkspaceId::default()),
        Err(SnapshotCodecError::UnsupportedSchema)
    ));
    bad = pricing_sample();
    edit_payload(&mut bad, |v| v["future_field"] = json!(true));
    assert!(matches!(
        PricingSnapshotV1::decode(&bad, &WorkspaceId::default()),
        Err(SnapshotCodecError::InvalidJson)
    ));
    bad = pricing_sample();
    edit_payload(&mut bad, |v| v["workspace_id"] = json!("other-workspace"));
    assert!(matches!(
        PricingSnapshotV1::decode(&bad, &WorkspaceId::default()),
        Err(SnapshotCodecError::Workspace)
    ));
    let mut network = network_sample();
    edit_payload(&mut network, |v| v["schema_version"] = json!("unknown/v1"));
    assert!(matches!(
        NativeNetworkComponentV1::decode(&network, &WorkspaceId::default(), environment()),
        Err(SnapshotCodecError::UnsupportedSchema)
    ));
}

#[test]
fn pricing_rejects_edited_rates_generation_and_duplicate_targets() {
    let edits: [fn(&mut serde_json::Value); 4] = [
        |v| {
            v["entries"][0]["catalog_rules"][0]["rates"]["output"]["micros_per_million_tokens"] =
                json!(1)
        },
        |v| v["generation"]["configuration_revision"] = json!(0),
        |v| v["generation"]["digest"] = json!("not-a-digest"),
        |v| {
            let duplicate = v["entries"][0].clone();
            v["entries"].as_array_mut().unwrap().push(duplicate);
        },
    ];
    for edit in edits {
        let mut component = pricing_sample();
        edit_payload(&mut component, edit);
        assert!(matches!(
            PricingSnapshotV1::decode(&component, &WorkspaceId::default()),
            Err(SnapshotCodecError::Pricing)
        ));
    }
}

#[test]
fn network_rejects_duplicate_membership_bad_lineage_and_invalid_policy() {
    let edits: [fn(&mut serde_json::Value); 5] = [
        |v| v["sources"][1]["binding_ids"][0] = v["sources"][0]["binding_ids"][0].clone(),
        |v| v["sources"][0]["binding_ids"] = json!(["binding-a", "binding-a"]),
        |v| v["sources"][0]["network"]["lineage_digest"] = json!("not-a-digest"),
        |v| v["sources"][0]["network"]["network_revision"] = json!(0),
        |v| v["sources"][1]["network"]["policy"] = json!({"mode":"manual","proxy_url":"http://user:secret@proxy.example:8080/","no_proxy":""}),
    ];
    for edit in edits {
        let mut component = network_sample();
        edit_payload(&mut component, edit);
        assert!(matches!(
            NativeNetworkComponentV1::decode(&component, &WorkspaceId::default(), environment()),
            Err(SnapshotCodecError::NativeNetwork)
        ));
    }
}

#[test]
fn failed_source_activation_cannot_export_a_healthy_network_projection() {
    let registry =
        NativeNetworkComponentV1::decode(&network_sample(), &WorkspaceId::default(), environment())
            .unwrap();
    let update = registry.prepare("source-a", None).unwrap();
    let failure = registry.activate(update, || {
        Err::<(), _>(PortError::new(
            PortErrorCode::Unavailable,
            "sample.commit_failed",
        ))
    });
    assert!(failure.is_err());
    assert!(matches!(
        NativeNetworkComponentV1::from_snapshot(WorkspaceId::default(), &registry.pin().unwrap()),
        Err(SnapshotCodecError::NativeNetwork)
    ));
}
