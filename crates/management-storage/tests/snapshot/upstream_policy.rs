use super::*;
use hiroute_control_protocol::upstream_capture::UpstreamCaptureLimits;

#[test]
#[ignore = "requires an exclusive owned PostgreSQL fixture"]
fn upstream_capture_policy_is_independent_cas_and_invalidates_bundles() {
    let fixture = Fixture::load_native();
    fixture.bootstrap();
    fixture.runtime().block_on(async {
        PgPool::open(fixture.config("migrate"))
            .await
            .unwrap()
            .bootstrap_gateway_sync("hiroute_runtime")
            .await
            .unwrap();
    });
    let workspace = WorkspaceId::parse("upstream/capture-policy").unwrap();
    let repository = fixture.repository(workspace.clone());
    let store = PgGatewaySnapshots::open(
        repository.clone(),
        SnapshotProtectionKey::new(ProtectedSecret::new(vec![23; 32]).unwrap()).unwrap(),
    )
    .unwrap();
    let default = repository.upstream_capture_policy().unwrap();
    assert!(!default.enabled);
    assert_eq!(default.revision, 0);
    assert_eq!(default.limits, UpstreamCaptureLimits::default());
    assert!(
        repository
            .set_upstream_capture_policy_with_limits(0, true, None)
            .is_err()
    );
    let epoch = store.initialize_workspace().unwrap();
    commit_initial_configuration(&repository, "upstream-configuration", "upstream-source");
    let active = publication(&workspace, 1);
    repository.prepare_publication(&active, None).unwrap();
    repository
        .mark_publication_active(&workspace, active.publication_revision, &active.digest)
        .unwrap();
    assert_eq!(
        repository
            .set_upstream_capture_policy_with_limits(0, false, None)
            .unwrap(),
        default
    );
    let old = publish(&store, 1_000);
    let mut req = request(&workspace, "upstream-policy");
    store.sync_reply(&req, "pod-uid", 1_100, 2_000, 2).unwrap();
    req.confirmed_version = Some(old);

    let enabled = repository
        .set_upstream_capture_policy_with_limits(0, true, None)
        .unwrap();
    assert!(enabled.enabled);
    assert_eq!(enabled.revision, 1);
    assert_eq!(
        repository
            .set_upstream_capture_policy_with_limits(0, true, None)
            .unwrap(),
        enabled
    );
    assert_eq!(
        repository
            .set_upstream_capture_policy_with_limits(0, false, None)
            .unwrap_err()
            .code,
        PortErrorCode::Conflict
    );
    assert!(!repository.content_capture_policy().unwrap().enabled);
    assert!(store.sync_reply(&req, "pod-uid", 1_200, 2_000, 2).is_err());
    // A newly stamped publication cannot reuse the old bundle's disabled policy.
    let current = store.current_context().unwrap();
    let mut stale = store.active_bundle().unwrap().unwrap().manifest;
    stale.version.as_mut().unwrap().bundle_revision += 1;
    stale.version.as_mut().unwrap().bundle_sha256 = manifest_sha256(&stale).to_vec();
    assert!(matches!(
        store.publish_bundle(&current.stamp, &stale),
        Err(error) if error.code == PortErrorCode::Conflict
    ));
    let version = publish(&store, 1_300);
    let on = store.sync_reply(&req, "pod-uid", 1_400, 2_000, 2).unwrap();
    let Some(Configuration::FullBundle(manifest)) = on.configuration else {
        panic!("upstream policy change must produce a full manifest");
    };
    assert_eq!(manifest.managed_upstream_capture_enabled, Some(true));
    assert_eq!(manifest.managed_content_capture_enabled, None);
    assert!(manifest.upstream_capture_limits.is_none());
    req.confirmed_version = Some(version);

    let limits = UpstreamCaptureLimits::new(512, 1024).unwrap();
    let widened = repository
        .set_upstream_capture_policy_with_limits(1, true, Some(limits))
        .unwrap();
    assert_eq!(widened.revision, 2);
    assert_eq!(widened.limits, limits);
    assert_eq!(
        fixture
            .repository(workspace.clone())
            .upstream_capture_policy()
            .unwrap(),
        widened
    );
    assert_eq!(
        repository
            .set_upstream_capture_policy_with_limits(1, true, Some(limits))
            .unwrap(),
        widened
    );
    assert_eq!(
        repository
            .set_upstream_capture_policy_with_limits(1, true, Some(default.limits))
            .unwrap_err()
            .code,
        PortErrorCode::Conflict
    );
    assert!(store.sync_reply(&req, "pod-uid", 1_500, 2_000, 2).is_err());
    let version = publish(&store, 1_600);
    let on = store.sync_reply(&req, "pod-uid", 1_700, 2_000, 2).unwrap();
    let Some(Configuration::FullBundle(manifest)) = on.configuration else {
        panic!("limit-only policy change must produce a full manifest");
    };
    assert_eq!(
        UpstreamCaptureLimits::from_wire(manifest.upstream_capture_limits.as_ref()),
        Some(limits)
    );
    req.confirmed_version = Some(version);
    assert!(matches!(
        store
            .sync_reply(&req, "pod-uid", 1_800, 2_000, 2)
            .unwrap()
            .configuration,
        Some(Configuration::Unchanged(_))
    ));

    let disabled = repository
        .set_upstream_capture_policy_with_limits(2, false, None)
        .unwrap();
    assert!(!disabled.enabled);
    assert_eq!(disabled.revision, 3);
    assert_eq!(
        disabled.limits, limits,
        "legacy toggle must preserve configured limits"
    );
    assert!(store.sync_reply(&req, "pod-uid", 1_900, 2_000, 2).is_err());
    repository.set_content_capture_policy(0, true).unwrap();
    assert_eq!(repository.upstream_capture_policy().unwrap(), disabled);
    publish(&store, 2_000);
    let off = store.sync_reply(&req, "pod-uid", 2_100, 2_000, 2).unwrap();
    let Some(Configuration::FullBundle(manifest)) = off.configuration else {
        panic!("upstream policy change must produce a full manifest");
    };
    assert_eq!(manifest.managed_upstream_capture_enabled, None);
    assert_eq!(manifest.managed_content_capture_enabled, Some(true));

    // An operator's previous-epoch enable cannot authorize a restored epoch.
    repository
        .set_upstream_capture_policy_with_limits(3, true, None)
        .unwrap();
    fixture.operator_sql(&format!(
        "BEGIN; INSERT INTO hiroute.gateway_control_epochs \
         (workspace_id,control_epoch,previous_control_epoch,recovery_id) \
         VALUES('{workspace}','upstream-restored','{epoch}','upstream-restore'); \
         UPDATE hiroute.gateway_sync_workspaces \
         SET control_epoch='upstream-restored',active_bundle_revision=NULL \
         WHERE workspace_id='{workspace}'; COMMIT;"
    ));
    assert!(!repository.upstream_capture_policy().unwrap().enabled);
    assert!(
        repository
            .set_upstream_capture_policy_with_limits(4, true, None)
            .is_err()
    );
    fixture.operator_sql(&format!(
        "UPDATE hiroute.gateway_control_epochs SET recovery_ready=true \
         WHERE workspace_id='{workspace}' AND control_epoch='upstream-restored';"
    ));
    assert!(
        !store
            .current_context()
            .unwrap()
            .stamp
            .upstream_capture_enabled
    );
    let reenabled = repository
        .set_upstream_capture_policy_with_limits(4, true, None)
        .unwrap();
    assert!(reenabled.enabled);
    assert_eq!(reenabled.revision, 5);
}
