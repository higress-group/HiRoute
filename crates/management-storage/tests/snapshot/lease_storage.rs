use super::*;
use hiroute_control_protocol::upstream_capture::UpstreamCaptureLimits;

#[test]
#[ignore = "requires an exclusive owned PostgreSQL 16.16 fixture"]
fn lease_refresh_shares_one_full_payload_and_preserves_historical_authority() {
    let pg = Fixture::load_native();
    pg.bootstrap();
    pg.runtime().block_on(async {
        PgPool::open(pg.config("migrate"))
            .await
            .unwrap()
            .bootstrap_gateway_sync("hiroute_runtime")
            .await
            .unwrap();
    });
    let workspace = WorkspaceId::parse("leases/storage").unwrap();
    let repository = pg.repository(workspace.clone());
    let key = SnapshotProtectionKey::new(ProtectedSecret::new(vec![77; 32]).unwrap()).unwrap();
    let store = PgGatewaySnapshots::open(repository.clone(), key.clone()).unwrap();
    store.initialize_workspace().unwrap();
    commit_initial_configuration(&repository, "leases-configuration", "leases-source");
    let active = publication(&workspace, 1);
    repository.prepare_publication(&active, None).unwrap();
    repository
        .mark_publication_active(&workspace, active.publication_revision, &active.digest)
        .unwrap();
    let reference = CredentialRefV1::new(
        "key-one",
        "source/leases-source",
        "hirouted",
        "provider-auth",
        ["target/one".into()],
        1,
    )
    .unwrap();
    let secret = ProtectedSecret::new(b"controlled-lease-credential".to_vec()).unwrap();
    store
        .put_credential(&reference, &secret, None, None)
        .unwrap();
    let renew = |now: u64| {
        let credential = v1::CredentialLease {
            key_id: reference.credential_id().into(),
            generation: reference.generation(),
            authorization_value: secret.expose().to_vec(),
            validity: Some(v1::Validity {
                issued_at_unix_ms: now,
                expires_at_unix_ms: now + 90_000,
            }),
            ..Default::default()
        };
        publish_with_credentials(&store, now, vec![credential]).unwrap()
    };
    let initial = renew(1000);
    let mut versions = vec![initial];
    for n in 1..=12 {
        let now = 1000 + 100_000 * n;
        let version = renew(now);
        let restored = store.active_bundle().unwrap().unwrap().manifest;
        assert!(restored.version.as_ref() == Some(&version));
        assert_eq!(restored.validity.as_ref().unwrap().issued_at_unix_ms, now);
        assert_eq!(
            restored
                .write_hmac_key
                .unwrap()
                .validity
                .unwrap()
                .issued_at_unix_ms,
            now
        );
        assert_eq!(
            restored.credentials[0].validity.unwrap().expires_at_unix_ms,
            now + 90_000
        );
        assert!(restored.credentials[0].authorization_value.as_slice() == secret.expose());
        versions.push(version);
    }
    let limits = UpstreamCaptureLimits::new(512, 1024).unwrap();
    repository
        .set_upstream_capture_policy_with_limits(0, true, Some(limits))
        .unwrap();
    let changed = renew(1_400_000);
    let latest = renew(1_500_000);
    let reopened = PgGatewaySnapshots::open(pg.repository(workspace.clone()), key).unwrap();
    for v in versions.iter().chain([&changed, &latest]) {
        assert!(reopened.tier2_content_authority(v).unwrap().version() == v);
    }
    let current = reopened.active_bundle().unwrap().unwrap().manifest;
    assert!(current.upstream_capture_limits == limits.to_wire());
    assert!(current.version.as_ref() == Some(&latest));
    let sizes = pg.runtime().block_on(async {
        let pool = PgPool::open(pg.config("runtime")).await.unwrap();
        let client = pool.get().await.unwrap();
        let rows = client
            .query(
                "SELECT octet_length(ciphertext) FROM gateway_bundle_versions
             WHERE workspace_id=$1 ORDER BY bundle_revision",
                &[&workspace.as_str()],
            )
            .await
            .unwrap();
        rows.iter().map(|r| r.get::<_, i32>(0)).collect::<Vec<_>>()
    });
    println!("Ciphertext bytes per revision: {sizes:?}");
    assert_eq!(sizes.len(), 15);
    assert!(sizes[1..13].iter().all(|size| *size < sizes[0] / 2));
    assert!(sizes[13] > sizes[0] / 2 && sizes[14] < sizes[13] / 2);
    // A broken intermediate lease must not invalidate later leases.
    let damage = |n: u64| {
        pg.operator_sql(&format!("UPDATE hiroute.gateway_bundle_versions SET ciphertext=set_byte(ciphertext,0,get_byte(ciphertext,0)#1) WHERE workspace_id='leases/storage' AND bundle_revision={n}"))
    };
    damage(2);
    assert!(reopened.tier2_content_authority(&versions[1]).is_err());
    assert!(reopened.tier2_content_authority(&versions[12]).is_ok());
    damage(1);
    assert!(reopened.tier2_content_authority(&versions[12]).is_err());
    assert!(reopened.active_bundle().unwrap().is_some());
    damage(changed.bundle_revision);
    assert!(reopened.active_bundle().is_err());
    assert!(reopened.tier2_content_authority(&latest).is_err());
}
