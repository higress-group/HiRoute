use hiroute_control_protocol::bundles::manifest_sha256;
use hiroute_control_protocol::snapshots::{
    HMAC_KEY_BYTES, SnapshotMaterialError, decision_source_credentials, validate_hmac_key_material,
};
use hiroute_control_protocol::v1::{
    BundleManifest, CredentialLease, DecisionSourceCredentials, HmacKey,
};
use hiroute_domain::{
    CanonicalDigest, DecisionAuthenticationV2, DecisionConnectionV2, DecisionCredentialBindingV1,
    DecisionWireProtocolV2,
};

fn binding() -> DecisionCredentialBindingV1 {
    DecisionCredentialBindingV1::for_connection(
        "sample-decision",
        1,
        &DecisionConnectionV2::Native {
            provider: "openai".into(),
            wire_protocol: DecisionWireProtocolV2::OpenaiDecisions,
            model: "sample-model".into(),
            endpoint: "https://decision.example/v1/decisions".into(),
            timeout_ms: 1000,
            authentication: DecisionAuthenticationV2::SharedSource {
                source_id: "source-expected".into(),
                source_lineage_digest: CanonicalDigest::of_bytes(b"source-expected"),
            },
        },
    )
    .unwrap()
    .unwrap()
}

fn source() -> DecisionSourceCredentials {
    let binding = binding();
    DecisionSourceCredentials {
        source_id: binding.source_id,
        source_lineage_digest: binding.source_lineage_digest.to_string(),
        credential_refs: vec!["credential/opaque-a".into(), "credential/opaque-b".into()],
    }
}

fn material() -> Vec<CredentialLease> {
    ["a", "b", "unrelated"]
        .into_iter()
        .map(|id| CredentialLease {
            credential_ref: format!("credential/opaque-{id}"),
            key_id: format!("key-{id}"),
            generation: 1,
            authorization_header: "Authorization".into(),
            authorization_value: b"Bearer SYNTHETIC-NO-ACCESS".to_vec(),
            validity: None,
        })
        .collect()
}

#[test]
fn explicit_source_pool_selects_only_its_material_without_name_inference() {
    let credentials = material();
    let resolved = decision_source_credentials(&binding(), &[source()], &credentials).unwrap();
    assert_eq!(
        resolved
            .iter()
            .map(|value| value.key_id.as_str())
            .collect::<Vec<_>>(),
        ["key-a", "key-b"]
    );
    assert!(matches!(
        decision_source_credentials(&binding(), &[], &credentials),
        Err(SnapshotMaterialError::DecisionCredentials)
    ));
}

#[test]
fn configured_decision_order_survives_resolution_and_changes_manifest_identity() {
    let credentials = material();
    let mut ordered = source();
    ordered.credential_refs.reverse();
    let resolved =
        decision_source_credentials(&binding(), &[ordered.clone()], &credentials).unwrap();
    assert_eq!(
        resolved
            .iter()
            .map(|value| value.key_id.as_str())
            .collect::<Vec<_>>(),
        ["key-b", "key-a"]
    );
    let legacy = BundleManifest {
        decision_source_credentials: vec![source()],
        ..Default::default()
    };
    let reordered = BundleManifest {
        decision_source_credentials: vec![ordered],
        ..legacy.clone()
    };
    assert_ne!(manifest_sha256(&legacy), manifest_sha256(&reordered));
    let legacy_pool = decision_source_credentials(
        &binding(),
        &legacy.decision_source_credentials,
        &credentials,
    )
    .unwrap();
    assert_eq!(
        legacy_pool[0].key_id, "key-a",
        "existing sorted snapshots retain their order"
    );
}

#[test]
fn source_lineage_and_duplicate_membership_are_fail_closed() {
    let mut cases = Vec::new();
    let mut wrong = source();
    wrong.source_id = "other-source".into();
    cases.push(vec![wrong]);
    let mut wrong = source();
    wrong.source_lineage_digest = CanonicalDigest::of_bytes(b"other-lineage").to_string();
    cases.push(vec![wrong]);
    let mut wrong = source();
    wrong.source_lineage_digest = "not-a-digest".into();
    cases.push(vec![wrong]);
    cases.push(vec![source(), source()]);
    let mut wrong = source();
    wrong.credential_refs = vec!["credential/opaque-a".into(); 2];
    cases.push(vec![wrong]);
    let mut wrong = source();
    wrong.credential_refs.push(wrong.credential_refs[0].clone());
    cases.push(vec![wrong]);
    let mut wrong = source();
    wrong.credential_refs.clear();
    cases.push(vec![wrong]);
    let mut wrong = source();
    wrong
        .credential_refs
        .push("credential/opaque-z-missing".into());
    cases.push(vec![wrong]);
    for sources in cases {
        assert!(matches!(
            decision_source_credentials(&binding(), &sources, &material()),
            Err(SnapshotMaterialError::DecisionCredentials)
        ));
    }
}

#[test]
fn duplicate_key_ids_across_references_and_generations_are_rejected() {
    let mut across_refs = material();
    across_refs[1].key_id = across_refs[0].key_id.clone();
    assert!(decision_source_credentials(&binding(), &[source()], &across_refs).is_err());
    let mut across_generations = material();
    let mut duplicate = across_generations[0].clone();
    duplicate.generation += 1;
    across_generations.push(duplicate);
    assert!(decision_source_credentials(&binding(), &[source()], &across_generations).is_err());
}

#[test]
fn shared_decision_pool_requires_supplied_bearer_material() {
    let mut header = material();
    header[0].authorization_header = "x-api-key".into();
    assert!(decision_source_credentials(&binding(), &[source()], &header).is_err());
    for value in [
        b"Basic private".as_slice(),
        b"Bearer ",
        b"Bearer secret\r\nInjected: value",
    ] {
        let mut credentials = material();
        credentials[0].authorization_value = value.to_vec();
        let error = decision_source_credentials(&binding(), &[source()], &credentials)
            .err()
            .unwrap();
        assert_eq!(
            error.to_string(),
            "invalid decision source credential membership"
        );
    }
    let mut generation = material();
    generation[0].generation = 0;
    assert!(decision_source_credentials(&binding(), &[source()], &generation).is_err());
    let mut uppercase = material();
    uppercase[0].authorization_value = b"bEaReR SYNTHETIC".to_vec();
    assert!(decision_source_credentials(&binding(), &[source()], &uppercase).is_ok());
}

#[test]
fn source_credentials_are_part_of_the_manifest_content_digest() {
    let manifest = BundleManifest {
        key_spending: None,
        decision_source_credentials: vec![source()],
        ..Default::default()
    };
    let expected = manifest_sha256(&manifest);
    let mut changed = manifest.clone();
    changed.decision_source_credentials[0]
        .source_id
        .push_str("-other");
    assert_ne!(expected, manifest_sha256(&changed));
    let mut changed = manifest.clone();
    changed.decision_source_credentials[0].source_lineage_digest =
        CanonicalDigest::of_bytes(b"other").to_string();
    assert_ne!(expected, manifest_sha256(&changed));
    let mut changed = manifest;
    changed.decision_source_credentials[0].credential_refs.pop();
    assert_ne!(expected, manifest_sha256(&changed));
}

#[test]
fn existing_workspace_hmac_contract_requires_32_bytes_and_rejects_the_all_zero_key() {
    assert_eq!(HMAC_KEY_BYTES, 32);
    let valid = HmacKey {
        key_epoch: 1,
        key: vec![7; HMAC_KEY_BYTES],
        validity: None,
    };
    validate_hmac_key_material(&valid).unwrap();
    for size in [0, 31, 33, 64] {
        let key = HmacKey {
            key: vec![7; size],
            ..valid.clone()
        };
        assert_eq!(
            validate_hmac_key_material(&key),
            Err(SnapshotMaterialError::Hmac)
        );
    }
    let zero = HmacKey {
        key: vec![0; HMAC_KEY_BYTES],
        ..valid.clone()
    };
    assert_eq!(
        validate_hmac_key_material(&zero),
        Err(SnapshotMaterialError::Hmac)
    );
    let epoch = HmacKey {
        key_epoch: 0,
        ..valid
    };
    assert_eq!(
        validate_hmac_key_material(&epoch),
        Err(SnapshotMaterialError::Hmac)
    );
}
