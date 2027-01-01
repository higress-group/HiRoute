//! Prepared only; this implementation slice executes no validation.
use super::*;

mod admission;
mod postgres;

fn reference(generation: u64) -> CredentialRefV1 {
    let target = ComputeManagementTargetV2 {
        scheme: "https".into(),
        authority: "provider.example".into(),
        port: 443,
        request_path: "/v1/responses".into(),
        upstream_protocol: UpstreamProtocol::Responses,
        protocol_profile_id: "profile/responses".into(),
        protocol_profile_revision: 1,
    };
    // The production planner stores the target's opaque credential destination,
    // never its request URL, in CredentialRefV1.
    let destination = target.credential_destination().unwrap();
    CredentialRefV1::new(
        "key/p0",
        "source/source/p0",
        "hirouted",
        "provider-auth",
        [destination],
        generation,
    )
    .unwrap()
}

#[test]
fn source_scoped_reference_is_encrypted_in_the_workspace_namespace() {
    let key = SnapshotProtectionKey::new(ProtectedSecret::new(vec![41; 32]).unwrap()).unwrap();
    let value = ProtectedSecret::new(b"source-authentication-material".to_vec()).unwrap();
    let fingerprint = key.fingerprint(&value).unwrap();
    let mutation =
        SecretMutationV1::upsert(reference(0), 0, "protected/p0", Some(fingerprint.clone()))
            .unwrap();
    let after = reference(1);
    let workspace = "enterprise/p0";
    assert_ne!(after.owner_scope(), workspace);
    let aad = crate::snapshot::material_aad(
        workspace,
        after.credential_id(),
        1,
        "provider",
        &encode(&after).unwrap(),
        fingerprint.as_str(),
        None,
    )
    .unwrap();
    let (nonce, ciphertext) = key.seal(&aad, value.expose()).unwrap();
    let mut record = Record {
        workspace: workspace.into(),
        operation: OperationId::parse("op_11111111111111111111111111111111").unwrap(),
        mutation,
        previous: None,
        reference: after,
        fingerprint,
        nonce,
        ciphertext,
        activated: false,
        compensated: false,
    };
    assert_eq!(record.authenticate(&key).unwrap().expose(), value.expose());
    record.workspace = "another-workspace".into();
    assert!(record.authenticate(&key).is_err());
}

#[test]
fn mutation_fingerprint_and_scoped_reference_are_part_of_the_staged_proof() {
    let key = SnapshotProtectionKey::new(ProtectedSecret::new(vec![42; 32]).unwrap()).unwrap();
    let value = ProtectedSecret::new(b"frozen-provider-input".to_vec()).unwrap();
    let fingerprint = key.fingerprint(&value).unwrap();
    let mutation =
        SecretMutationV1::upsert(reference(0), 0, "protected/p0", Some(fingerprint.clone()))
            .unwrap();
    let after = reference(1);
    let aad = crate::snapshot::material_aad(
        "workspace",
        after.credential_id(),
        1,
        "provider",
        &encode(&after).unwrap(),
        fingerprint.as_str(),
        None,
    )
    .unwrap();
    let (nonce, ciphertext) = key.seal(&aad, value.expose()).unwrap();
    let mut record = Record {
        workspace: "workspace".into(),
        operation: OperationId::parse("op_22222222222222222222222222222222").unwrap(),
        mutation,
        previous: None,
        reference: after,
        fingerprint,
        nonce,
        ciphertext,
        activated: false,
        compensated: false,
    };
    record
        .mutation
        .bind_fingerprint(CanonicalDigest::of_bytes(b"other"));
    assert!(record.authenticate(&key).is_err());
}

#[test]
fn mutation_shape_requires_matching_generations_and_room_to_compensate() {
    let fingerprint = CanonicalDigest::of_bytes(b"test");
    let initial =
        SecretMutationV1::upsert(reference(0), 0, "protected/p0", Some(fingerprint.clone()))
            .unwrap();
    assert!(validate_mutation(&initial).is_ok());
    let replacement =
        SecretMutationV1::upsert(reference(1), 1, "protected/p0", Some(fingerprint.clone()))
            .unwrap();
    assert!(validate_mutation(&replacement).is_ok());
    for (reference_generation, expected_generation) in [(0, 1), (u64::MAX - 1, u64::MAX - 1)] {
        let invalid = SecretMutationV1::upsert(
            reference(reference_generation),
            expected_generation,
            "protected/p0",
            Some(fingerprint.clone()),
        )
        .unwrap();
        assert!(validate_mutation(&invalid).is_err());
    }
    assert!(validate_mutation(&SecretMutationV1::delete(reference(0), 0).unwrap()).is_err());
    let rebound = SecretMutationV1::rebind(
        reference(1),
        ["destination/decision".into()].into(),
        CanonicalDigest::of_bytes(b"original"),
    )
    .unwrap();
    assert!(validate_mutation(&rebound).is_ok());
    let overflow = SecretMutationV1::rebind(
        reference(u64::MAX - 1),
        ["destination/decision".into()].into(),
        CanonicalDigest::of_bytes(b"original"),
    )
    .unwrap();
    assert!(
        validate_mutation(&overflow).is_err(),
        "a rollback generation must remain representable"
    );
}

#[test]
fn header_authority_normalizes_only_its_logical_scope_and_repository_workspace() {
    let logical = CredentialRefV1::new(
        "decision/key",
        "personal/default",
        "hirouted",
        "http-header",
        [],
        0,
    )
    .unwrap();
    let mutation = SecretMutationV1::upsert(
        logical.clone(),
        0,
        "input/decision",
        Some(CanonicalDigest::of_bytes(b"header")),
    )
    .unwrap();
    let after = staged_reference(&mutation, "enterprise/one").unwrap();
    assert_eq!(after.owner_scope(), "enterprise/one");
    assert_eq!(after.generation(), 1);
    assert_eq!(
        mutation.credential(),
        &logical,
        "canonical journal authority does not change"
    );
    assert!(storage_reference(&after, "enterprise/two").is_err());
    assert_eq!(storage_reference(&after, "enterprise/one").unwrap(), after);
    let foreign = CredentialRefV1::new(
        "decision/key",
        "attacker/scope",
        "hirouted",
        "http-header",
        [],
        0,
    )
    .unwrap();
    assert!(storage_reference(&foreign, "enterprise/one").is_err());
}

#[test]
fn rebind_proof_keeps_original_bytes_and_restores_original_authority_at_plus_two() {
    let key = SnapshotProtectionKey::new(ProtectedSecret::new(vec![43; 32]).unwrap()).unwrap();
    let value = ProtectedSecret::new(b"unchanged-provider-key".to_vec()).unwrap();
    let fingerprint = key.fingerprint(&value).unwrap();
    let original = reference(7);
    let mutation = SecretMutationV1::rebind(
        original.clone(),
        ["destination/decision".into()].into(),
        fingerprint.clone(),
    )
    .unwrap();
    let after = staged_reference(&mutation, "enterprise/one").unwrap();
    assert_eq!(after.generation(), 8);
    assert_ne!(
        after.allowed_destinations(),
        original.allowed_destinations()
    );
    let (nonce, ciphertext) =
        material::seal("enterprise/one", &after, &fingerprint, &value, &key).unwrap();
    let mut record = Record {
        workspace: "enterprise/one".into(),
        operation: OperationId::parse("op_33333333333333333333333333333333").unwrap(),
        mutation,
        previous: Some(ComputeManagedCredentialV2 {
            key_id: original.credential_id().into(),
            credential: original.clone(),
            fingerprint: fingerprint.clone(),
            ordinal: 0,
            enabled: true,
        }),
        reference: after,
        fingerprint,
        nonce,
        ciphertext,
        activated: true,
        compensated: false,
    };
    assert_eq!(record.authenticate(&key).unwrap().expose(), value.expose());
    let restored = restored_reference(&record).unwrap();
    assert_eq!(restored, after_reference(&original, 9).unwrap());
    let (nonce, ciphertext) = material::seal(
        &record.workspace,
        &restored,
        &record.fingerprint,
        &value,
        &key,
    )
    .unwrap();
    let aad = crate::snapshot::material_aad(
        &record.workspace,
        restored.credential_id(),
        9,
        "provider",
        &encode(&restored).unwrap(),
        record.fingerprint.as_str(),
        None,
    )
    .unwrap();
    assert_eq!(
        key.open(&aad, &nonce, &ciphertext).unwrap().expose(),
        value.expose()
    );
    record.reference = restored;
    assert!(
        record.authenticate(&key).is_err(),
        "a restored reference cannot impersonate the staged proof"
    );
}

#[test]
fn normalized_header_record_cannot_cross_workspace_or_change_generation() {
    let key = SnapshotProtectionKey::new(ProtectedSecret::new(vec![44; 32]).unwrap()).unwrap();
    let value = ProtectedSecret::new(b"synthetic-header-key".to_vec()).unwrap();
    let fingerprint = key.fingerprint(&value).unwrap();
    let reference = CredentialRefV1::new(
        "decision/key",
        "personal/default",
        "hirouted",
        "http-header",
        [],
        0,
    )
    .unwrap();
    let mutation =
        SecretMutationV1::upsert(reference, 0, "input/header", Some(fingerprint.clone())).unwrap();
    let reference = staged_reference(&mutation, "enterprise/one").unwrap();
    let (nonce, ciphertext) =
        material::seal("enterprise/one", &reference, &fingerprint, &value, &key).unwrap();
    let mut record = Record {
        workspace: "enterprise/one".into(),
        operation: OperationId::parse("op_44444444444444444444444444444444").unwrap(),
        mutation,
        previous: None,
        reference,
        fingerprint,
        nonce,
        ciphertext,
        activated: false,
        compensated: false,
    };
    assert_eq!(record.authenticate(&key).unwrap().expose(), value.expose());
    record.workspace = "enterprise/two".into();
    assert!(record.authenticate(&key).is_err());
    record.workspace = "enterprise/one".into();
    record.reference = after_reference(&record.reference, 2).unwrap();
    assert!(record.authenticate(&key).is_err());
}

#[test]
fn effect_readback_uses_the_unique_registered_mutation_and_actual_writer_bytes() {
    let mutation = SecretMutationV1::upsert(
        reference(0),
        0,
        "protected/p0",
        Some(CanonicalDigest::of_bytes(b"frozen")),
    )
    .unwrap();
    let encoded = encode(&mutation).unwrap();
    assert_eq!(
        mutation_from_journal(&encoded, std::slice::from_ref(&mutation), "key/p0").unwrap(),
        mutation
    );
    assert!(mutation_from_journal(&encoded, &[], "key/p0").is_err());
    assert!(
        mutation_from_journal(&encoded, &[mutation.clone(), mutation.clone()], "key/p0").is_err()
    );
    assert!(
        mutation_from_journal(&encoded, std::slice::from_ref(&mutation), "another-key").is_err()
    );
    let mut substituted: serde_json::Value = serde_json::from_str(&encoded).unwrap();
    substituted["input_slot"] = serde_json::json!("protected/another");
    assert!(
        mutation_from_journal(
            &canonicalize_json(substituted).to_string(),
            std::slice::from_ref(&mutation),
            "key/p0"
        )
        .is_err()
    );
    let mut unsupported: serde_json::Value = serde_json::from_str(&encoded).unwrap();
    unsupported["fingerprint_algorithm"] = serde_json::json!("sha256");
    assert!(
        mutation_from_journal(
            &canonicalize_json(unsupported).to_string(),
            std::slice::from_ref(&mutation),
            "key/p0"
        )
        .is_err()
    );
}
