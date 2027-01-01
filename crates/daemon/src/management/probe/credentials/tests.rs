use super::*;

fn source_and_binding() -> (ComputeManagementSourceV2, DecisionCredentialBindingV1) {
    let mut source = super::super::tests::common::source("probe-source");
    source.authentication = GatewayAuthenticationSemanticsV1::Bearer;
    let reference = CredentialRefV1::new(
        "probe-key",
        "source/probe-source",
        "hirouted",
        "provider-auth",
        source.native_destinations().unwrap(),
        1,
    )
    .unwrap();
    source.credentials = vec![ComputeManagedCredentialV2 {
        key_id: "probe-key".into(),
        credential: reference,
        fingerprint: CanonicalDigest::of_bytes(b"synthetic-fingerprint"),
        ordinal: 0,
        enabled: true,
    }];
    let service: DecisionServiceRecord = serde_json::from_value(serde_json::json!({
        "schema": "hiroute.decision-service/v2", "id": "saved-probe", "revision": 1,
        "name": "Synthetic saved probe", "connection": {
            "kind": "native", "provider": "openai", "model": "decision-model",
            "wire_protocol": "openai_decisions", "endpoint": "https://provider.example/v1/decisions",
            "timeout_ms": 3000,
            "authentication": { "kind": "shared_source", "source_id": source.source_id,
                "source_lineage_digest": source.lineage_digest }
        }
    })).unwrap();
    let binding = service.credential_binding().unwrap().unwrap();
    let source = register_decision_consumer_record(&source, &service)
        .unwrap()
        .after;
    (source, binding)
}

#[test]
fn admission_uses_only_exact_saved_source_consumer_and_generation() {
    let (source, binding) = source_and_binding();
    let result = admission(&source, &binding).unwrap();
    assert_eq!(result.state, MaterializationState::Ready);
    assert_eq!(
        result.keys,
        vec![DecisionCredentialKeyV1 {
            key_id: "probe-key".into(),
            generation: 2
        }]
    );
    let mut forged = binding.clone();
    forged.model = "caller-model".into();
    assert!(admission(&source, &forged).is_err());
    let forged = DecisionCredentialBindingV1::for_connection(
        &binding.service_id,
        binding.service_revision,
        &DecisionConnectionV2::Native {
            provider: "openai".into(),
            model: "caller-model".into(),
            wire_protocol: binding.wire_protocol,
            endpoint: binding.endpoint.clone(),
            timeout_ms: 3000,
            authentication: DecisionAuthenticationV2::SharedSource {
                source_id: binding.source_id.clone(),
                source_lineage_digest: binding.source_lineage_digest.clone(),
            },
        },
    )
    .unwrap()
    .unwrap();
    assert!(forged.validate().is_ok());
    assert!(
        admission(&source, &forged).is_err(),
        "a valid caller-generated tuple is not saved source membership"
    );
    let mut changed = source.clone();
    changed.source_id = "other-workspace-source".into();
    assert!(admission(&changed, &binding).is_err());
    let mut changed = source.clone();
    changed.decision_targets.clear();
    assert!(admission(&changed, &binding).is_err());
}

#[test]
fn disabled_source_admits_no_key_and_changes_reported_state() {
    let (mut source, binding) = source_and_binding();
    let ready = admission(&source, &binding).unwrap();
    source.state = MaterializationState::Disabled;
    let disabled = admission(&source, &binding).unwrap();
    assert_eq!(disabled.state, MaterializationState::Disabled);
    assert!(disabled.keys.is_empty());
    assert_ne!(
        ready.credential_state_revision,
        disabled.credential_state_revision
    );
}

#[test]
fn generation_rotation_changes_admitted_state_without_changing_the_service() {
    let (mut source, binding) = source_and_binding();
    let before = admission(&source, &binding).unwrap();
    let previous = source.credentials[0].credential.clone();
    source.credentials[0].credential = CredentialRefV1::new(
        previous.credential_id(),
        previous.owner_scope(),
        previous.subject(),
        previous.purpose(),
        previous.allowed_destinations().iter().cloned(),
        previous.generation() + 1,
    )
    .unwrap();
    let after = admission(&source, &binding).unwrap();
    assert_ne!(before.keys, after.keys);
    assert_ne!(
        before.credential_state_revision,
        after.credential_state_revision
    );
}
