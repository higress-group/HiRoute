use super::*;

fn source() -> (crate::TestTempDir, LocalSecretStore) {
    let directory = crate::test_tempdir().unwrap();
    let root = directory.path().join("source");
    let store = LocalSecretStore::open(
        &crate::test_storage_authority(),
        root.join("secrets.db"),
        root.join("master-key"),
        root.join("backups"),
    )
    .unwrap();
    (directory, store)
}

fn seed(store: &LocalSecretStore) {
    let reference = CredentialRefV1::new(
        "credential/import-source",
        "source/import",
        "hirouted",
        "provider-auth",
        ["connection-option/import.v1".to_owned()],
        0,
    )
    .unwrap();
    let secret = ProtectedSecret::new(b"import-secret-sentinel".to_vec()).unwrap();
    let mutation = SecretMutationV1::upsert(
        reference,
        0,
        "import-source",
        Some(store.fingerprint(&secret).unwrap()),
    )
    .unwrap();
    let effect = store
        .apply_secret(
            &OperationId::parse("op_0123456789abcdef0123456789abcdef").unwrap(),
            &mutation,
            Some(&secret),
        )
        .unwrap();
    store.activate_secret(&effect).unwrap();
}

#[test]
fn authenticates_ciphertext_and_borrows_live_material() {
    let (directory, store) = source();
    seed(&store);
    drop(store);
    let root = directory.path().join("source");
    let source =
        OfflineSecretSource::open(&root.join("secrets.db"), &root.join("master-key")).unwrap();
    assert_eq!(source.verify().unwrap().live_entries, 1);
    let mut visited = 0;
    source
        .visit_live_credentials(|reference, secret| {
            assert_eq!(reference.generation(), 1);
            assert_eq!(secret.expose(), b"import-secret-sentinel");
            visited += 1;
            Ok(())
        })
        .unwrap();
    assert_eq!(visited, 1);
}

#[test]
fn empty_source_requires_its_exact_key_binding() {
    let (directory, store) = source();
    drop(store);
    let (other, other_store) = source();
    drop(other_store);
    let database = directory.path().join("source/secrets.db");
    assert!(matches!(
        OfflineSecretSource::open(&database, &other.path().join("source/master-key")),
        Err(LocalStorageError::Locked),
    ));
    assert!(matches!(
        OfflineSecretSource::open(&database, &directory.path().join("missing-key")),
        Err(LocalStorageError::Locked),
    ));
}

#[test]
fn rejects_tampered_ciphertext_and_generation_without_repairing_source() {
    for tamper in [
        "UPDATE secret_entries SET ciphertext=zeroblob(length(ciphertext))",
        "UPDATE secret_generation_heads SET generation=generation+1",
        "UPDATE secret_effects SET staged_ciphertext=zeroblob(length(staged_ciphertext))",
    ] {
        let (directory, store) = source();
        seed(&store);
        store.connection.borrow().execute_batch(tamper).unwrap();
        drop(store);
        let root = directory.path().join("source");
        let before = fs::read(root.join("secrets.db")).unwrap();
        let source =
            OfflineSecretSource::open(&root.join("secrets.db"), &root.join("master-key")).unwrap();
        assert!(source.verify().is_err());
        drop(source);
        assert_eq!(fs::read(root.join("secrets.db")).unwrap(), before);
    }
}

#[test]
fn deleted_credentials_keep_their_generation_barrier_without_exporting_material() {
    let (directory, store) = source();
    seed(&store);
    let reference = CredentialRefV1::new(
        "credential/import-source",
        "source/import",
        "hirouted",
        "provider-auth",
        ["connection-option/import.v1".to_owned()],
        1,
    )
    .unwrap();
    let mutation = SecretMutationV1::delete(reference, 1).unwrap();
    let effect = store
        .apply_secret(
            &OperationId::parse("op_fedcba9876543210fedcba9876543210").unwrap(),
            &mutation,
            None,
        )
        .unwrap();
    store.activate_secret(&effect).unwrap();
    drop(store);
    let root = directory.path().join("source");
    let source =
        OfflineSecretSource::open(&root.join("secrets.db"), &root.join("master-key")).unwrap();
    let integrity = source.verify().unwrap();
    assert_eq!(integrity.live_entries, 0);
    assert_eq!(integrity.absence_markers, 1);
    source
        .visit_live_credentials(|_, _| panic!("deleted material reached export"))
        .unwrap();
    let generation: u64 = source.store.connection.borrow().query_row(
        "SELECT generation FROM secret_absence_markers WHERE credential_id='credential/import-source'",
        [], |row| row.get(0),
    ).unwrap();
    assert_eq!(generation, 2);
}

#[test]
fn retained_completed_effect_can_lack_staged_image_but_pending_effect_cannot() {
    for activated in [true, false] {
        let (directory, store) = source();
        seed(&store);
        store
            .connection
            .borrow()
            .execute(
                "UPDATE secret_effects SET staged_ciphertext=NULL,staged_nonce=NULL,
             staged_aad_schema=NULL,staged_key_version=NULL,activated=?1",
                [activated],
            )
            .unwrap();
        drop(store);
        let root = directory.path().join("source");
        let source =
            OfflineSecretSource::open(&root.join("secrets.db"), &root.join("master-key")).unwrap();
        assert_eq!(source.verify().is_ok(), activated);
    }
}

#[test]
fn recovery_only_legacy_material_stays_authenticated_and_unavailable_for_leases() {
    let (directory, store) = source();
    seed(&store);
    let (ciphertext, nonce) = crate::secrets::tests::legacy_ciphertext(
        &store,
        "credential/import-source",
        "source/import",
        "provider-api-key",
        b"import-secret-sentinel",
    );
    store
        .connection
        .borrow()
        .execute(
            "UPDATE secret_entries SET ciphertext=?1,nonce=?2,aad_schema=?3,
         subject='legacy-locked',purpose='legacy-locked',allowed_destinations_json='[]'",
            params![ciphertext, nonce, LEGACY_AAD_SCHEMA],
        )
        .unwrap();
    drop(store);
    let root = directory.path().join("source");
    let source =
        OfflineSecretSource::open(&root.join("secrets.db"), &root.join("master-key")).unwrap();
    let facts = source.verify().unwrap();
    assert_eq!((facts.live_entries, facts.recovery_only_entries), (0, 1));
    source
        .visit_live_credentials(|_, _| panic!("recovery-only secret was leased"))
        .unwrap();
}
