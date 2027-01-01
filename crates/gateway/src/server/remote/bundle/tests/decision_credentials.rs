use super::*;

pub(super) fn shared_response(
    revision: u64,
) -> (
    v1::SyncConfigResponse,
    hiroute_domain::DecisionCredentialBindingV1,
) {
    use crate::server::publication::{
        AliasComplexityClassifierV1, AliasGroupIdV1, AliasModelGroupV1, AliasRequestOwnedRouteV1,
        AliasRoutingV1, GatewayPublicationSnapshotV3,
    };
    use hiroute_domain::{
        CanonicalDigest, ComplexityClassifierModeV1, DecisionCredentialBindingV1, DecisionServiceV2,
    };
    use sha2::{Digest, Sha256};
    let service: DecisionServiceV2 = serde_json::from_value(serde_json::json!({
        "schema":"hiroute.decision-service/v2", "id":"enterprise-decision", "revision":1, "name":"Enterprise decision",
        "connection":{"kind":"native","provider":"openai","wire_protocol":"openai_decisions","model":"decision-native","endpoint":"https://t08-primary.invalid/v1/decisions","timeout_ms":1000,
            "authentication":{"kind":"shared_source","source_id":"source-primary","source_lineage_digest":CanonicalDigest::of_bytes(b"source-primary")}}
    })).unwrap();
    let binding = DecisionCredentialBindingV1::for_service(&service)
        .unwrap()
        .unwrap();
    let mut full = fixture::full_response(revision, 1_000_000, 120_000, None);
    let manifest = manifest(&mut full);
    let component = manifest.publication.as_mut().unwrap();
    let mut publication: GatewayPublicationSnapshotV3 =
        serde_json::from_slice(&component.payload).unwrap();
    publication.aliases[0].routing = Some(AliasRoutingV1 {
        agent_plan_id: "legacy/enterprise-smoke".into(),
        plan_display_name: None,
        codex_parallel_tool_calls: None,
        request_owned: AliasRequestOwnedRouteV1::Classified {
            native_protocol: None,
            judgment: Some(hiroute_domain::JudgmentSettingsV1::default()),
            reselect_on_user_message: true,
            classifier: AliasComplexityClassifierV1 {
                revision: "enterprise-decision/v1".into(),
                mode: ComplexityClassifierModeV1::DecisionServiceV2 {
                    service: Box::new(service),
                },
                user_keywords: vec![],
            },
            simple_groups: vec![AliasGroupIdV1::Custom],
            complex_groups: vec![AliasGroupIdV1::Custom],
        },
        groups: vec![AliasModelGroupV1 {
            group_id: AliasGroupIdV1::Custom,
            candidate_local_ids: vec![1, 2],
        }],
    });
    publication.payload_digest = publication.canonical_digest().unwrap();
    component.payload = serde_json::to_vec(&publication).unwrap();
    component.sha256 = Sha256::digest(&component.payload).to_vec();
    manifest.decision_source_credentials = vec![v1::DecisionSourceCredentials {
        source_id: binding.source_id.clone(),
        source_lineage_digest: binding.source_lineage_digest.to_string(),
        credential_refs: vec!["credential/primary-a".into(), "credential/primary-b".into()],
    }];
    reseal(&mut full);
    (full, binding)
}

#[tokio::test]
async fn shared_decision_keys_are_bound_to_the_published_source_and_lineage() {
    use hiroute_domain::CanonicalDigest;
    let (_, installer) = clocked();
    let (mut full, binding) = shared_response(1);
    installer.apply_verified_response(&full).unwrap();
    let context = installer
        .pin()
        .unwrap()
        .request_snapshot
        .as_ref()
        .unwrap()
        .clone();
    let admission = context
        .credentials
        .admit_decision_credentials(&binding)
        .unwrap();
    assert_eq!(
        admission
            .keys
            .iter()
            .map(|key| key.key_id.as_str())
            .collect::<Vec<_>>(),
        ["key-primary-a", "key-primary-b"]
    );
    let request = hiroute_domain::DecisionCredentialLeaseRequestV1 {
        binding,
        admitted_keys: admission.keys,
        excluded_key_ids: vec![],
        key_id: "key-primary-a".into(),
    };
    let scope = crate::ports::ExecutionScope::new(
        Instant::now() + Duration::from_secs(1),
        tokio_util::sync::CancellationToken::new(),
    );
    let lease = context
        .credentials
        .lease_decision_credential(&request, &scope)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(lease.credential_ref(), "key-primary-a");
    assert_eq!(lease.generation(), 1);
    let mut headers = http::HeaderMap::new();
    lease.apply_authorization(&mut headers).unwrap();
    assert_eq!(
        headers[http::header::AUTHORIZATION],
        "Bearer enterprise-primary-a-v1"
    );
    let (_, cold) = clocked();
    if let Some(sync_config_response::Configuration::FullBundle(manifest)) =
        full.configuration.as_mut()
    {
        manifest.decision_source_credentials[0].source_lineage_digest =
            CanonicalDigest::of_bytes(b"unrelated-source").to_string();
    }
    reseal(&mut full);
    assert!(matches!(
        cold.apply_verified_response(&full),
        Err(BundleError::Dependencies)
    ));
}

#[tokio::test]
async fn configured_decision_key_order_is_pinned_across_bundle_replacement() {
    let (_, installer) = clocked();
    let (mut first, binding) = shared_response(1);
    manifest(&mut first).decision_source_credentials[0]
        .credential_refs
        .reverse();
    reseal(&mut first);
    installer.apply_verified_response(&first).unwrap();
    let old = installer
        .pin()
        .unwrap()
        .request_snapshot
        .as_ref()
        .unwrap()
        .clone();
    let admitted = old
        .credentials
        .admit_decision_credentials(&binding)
        .unwrap();
    assert_eq!(
        admitted
            .keys
            .iter()
            .map(|key| key.key_id.as_str())
            .collect::<Vec<_>>(),
        ["key-primary-b", "key-primary-a"]
    );
    let request = hiroute_domain::DecisionCredentialLeaseRequestV1 {
        binding: binding.clone(),
        admitted_keys: admitted.keys.clone(),
        excluded_key_ids: vec![],
        key_id: admitted.keys[0].key_id.clone(),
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
    let mut headers = http::HeaderMap::new();
    lease.apply_authorization(&mut headers).unwrap();
    assert_eq!(
        headers[http::header::AUTHORIZATION],
        "Bearer enterprise-primary-b-v1"
    );

    let (mut second, _) = shared_response(2);
    // Isolate an order-only edit: the material identities and lifetimes stay fixed.
    manifest(&mut second).credentials = manifest(&mut first).credentials.clone();
    reseal(&mut second);
    installer.apply_verified_response(&second).unwrap();
    let current = installer
        .pin()
        .unwrap()
        .request_snapshot
        .as_ref()
        .unwrap()
        .clone();
    let reordered = current
        .credentials
        .admit_decision_credentials(&binding)
        .unwrap();
    assert_eq!(
        reordered
            .keys
            .iter()
            .map(|key| key.key_id.as_str())
            .collect::<Vec<_>>(),
        ["key-primary-a", "key-primary-b"]
    );
    let mut reversed = admitted.keys.clone();
    reversed.reverse();
    assert_eq!(reordered.keys, reversed);
    assert_ne!(
        admitted.credential_state_revision,
        reordered.credential_state_revision
    );
    assert_eq!(
        old.credentials
            .admit_decision_credentials(&binding)
            .unwrap()
            .keys,
        admitted.keys
    );
    assert!(
        old.credentials
            .lease_decision_credential(&request, &scope)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        current
            .credentials
            .lease_decision_credential(&request, &scope)
            .await
            .is_err(),
        "a new generation cannot accept another admitted order"
    );

    let (mut duplicate, _) = shared_response(3);
    let refs = &mut manifest(&mut duplicate).decision_source_credentials[0].credential_refs;
    refs.push(refs[0].clone());
    reseal(&mut duplicate);
    assert!(matches!(
        installer.apply_verified_response(&duplicate),
        Err(BundleError::Dependencies)
    ));
    assert_eq!(
        installer
            .pin()
            .unwrap()
            .request_snapshot
            .as_ref()
            .unwrap()
            .credentials
            .admit_decision_credentials(&binding)
            .unwrap()
            .keys,
        reordered.keys
    );
}
