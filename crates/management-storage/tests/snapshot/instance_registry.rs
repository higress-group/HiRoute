//! Exercise the registry through the real T07 transaction, not a supplied session write.
use super::*;

fn visible(
    repository: &hiroute_management_storage::repository::PgControlRepository,
) -> serde_json::Value {
    serde_json::to_value(repository.list_sync_instances(60_000).unwrap()).unwrap()
}

#[test]
#[ignore = "requires an exclusive owned PostgreSQL 16.16 TLS fixture"]
fn real_pg_sync_reply_commits_instance_fence_confirmation_and_server_contact_together() {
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
    let workspace = common::workspace();
    let repository = fixture.repository(workspace.clone());
    commit_initial_configuration(
        &repository,
        "instance-registry-configuration",
        "instance-registry-source",
    );
    let protection =
        SnapshotProtectionKey::new(ProtectedSecret::new(vec![71; 32]).unwrap()).unwrap();
    let store = PgGatewaySnapshots::open(repository.clone(), protection.clone()).unwrap();
    let epoch = store.initialize_workspace().unwrap();
    let first = publication(&workspace, 1);
    repository.prepare_publication(&first, None).unwrap();
    repository
        .mark_publication_active(&workspace, first.publication_revision, &first.digest)
        .unwrap();
    let first_version = publish(&store, 1000);
    assert_eq!(visible(&repository), json!([]));

    let mut original = request(&workspace, "original-process");
    let reply = store
        .sync_reply(&original, "pod-uid", 1500, 500, 2)
        .unwrap();
    let Some(Configuration::FullBundle(bundle)) = reply.configuration else {
        panic!("the first process must receive a full bundle");
    };
    // PG contact time must not replace the separate manifest/material clock.
    assert_eq!(bundle.validity.unwrap().issued_at_unix_ms, 1500);
    let rows = visible(&repository);
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["status"], "unconfirmed");
    assert_eq!(rows[0]["confirmed_revision"], serde_json::Value::Null);
    assert!(rows[0]["last_contact_at_ms"].as_u64().unwrap() > 1500);

    original.confirmed_version = Some(first_version.clone());
    let reply = store
        .sync_reply(&original, "pod-uid", 1550, 500, 2)
        .unwrap();
    assert!(matches!(
        reply.configuration,
        Some(Configuration::Unchanged(_))
    ));
    let confirmed = visible(&repository);
    assert_eq!(confirmed[0]["status"], "contacted");
    assert_eq!(confirmed[0]["confirmed_revision"], 1);
    let mut delayed = original.clone();
    delayed.confirmed_version = None;
    assert_eq!(
        store
            .sync_reply(&delayed, "pod-uid", 1600, 500, 2)
            .err()
            .expect("expected sync rejection")
            .code,
        PortErrorCode::Conflict
    );
    assert_eq!(visible(&repository), confirmed);

    let mut replacement = request(&workspace, "replacement-process");
    replacement.instance.as_mut().unwrap().pod_uid = "replacement-uid".into();
    // The fence retires the old row before T07 rejects the unproven recovery.
    // Both effects must roll back, including any candidate contact timestamp.
    replacement.confirmed_version = Some(v1::BundleVersion {
        control_epoch: "unproven-control-epoch".into(),
        ..first_version.clone()
    });
    assert_eq!(
        store
            .sync_reply(&replacement, "replacement-uid", 1650, 500, 2)
            .err()
            .expect("expected sync rejection")
            .code,
        PortErrorCode::Conflict
    );
    assert_eq!(visible(&repository), confirmed);

    replacement.confirmed_version = None;
    let reply = store
        .sync_reply(&replacement, "replacement-uid", 1700, 500, 2)
        .unwrap();
    assert!(matches!(
        reply.configuration,
        Some(Configuration::FullBundle(_))
    ));
    let replaced = visible(&repository);
    assert_eq!(replaced.as_array().unwrap().len(), 1);
    assert_eq!(replaced[0]["pod_uid"], "replacement-uid");
    assert_eq!(replaced[0]["status"], "unconfirmed");
    let mut retired_uid = request(&workspace, "never-seen-old-process");
    assert_eq!(
        store
            .sync_reply(&retired_uid, "pod-uid", 1750, 500, 2)
            .err()
            .expect("expected sync rejection")
            .code,
        PortErrorCode::Conflict
    );
    assert_eq!(visible(&repository), replaced);

    let mut restarted = replacement.clone();
    restarted.instance.as_mut().unwrap().process_epoch = "restarted-process".into();
    let reply = store
        .sync_reply(&restarted, "replacement-uid", 1800, 500, 2)
        .unwrap();
    assert!(matches!(
        reply.configuration,
        Some(Configuration::FullBundle(_))
    ));
    restarted.confirmed_version = Some(first_version.clone());
    store
        .sync_reply(&restarted, "replacement-uid", 1850, 500, 2)
        .unwrap();

    let second = publication(&workspace, 2);
    repository
        .prepare_publication(&second, Some(first.publication_revision))
        .unwrap();
    repository
        .mark_publication_active(&workspace, second.publication_revision, &second.digest)
        .unwrap();
    let second_version = publish(&store, 1900);
    store
        .sync_reply(&restarted, "replacement-uid", 1950, 500, 2)
        .unwrap();
    assert_eq!(visible(&repository)[0]["confirmed_revision"], 1);
    restarted.confirmed_version = Some(second_version);
    store
        .sync_reply(&restarted, "replacement-uid", 2000, 500, 2)
        .unwrap();
    let current = visible(&repository);
    assert_eq!(current[0]["confirmed_revision"], 2);
    delayed = restarted.clone();
    delayed.confirmed_version = Some(first_version);
    assert_eq!(
        store
            .sync_reply(&delayed, "replacement-uid", 2050, 500, 2)
            .err()
            .expect("expected sync rejection")
            .code,
        PortErrorCode::Conflict
    );
    assert_eq!(visible(&repository), current);

    fixture.control("restart");
    let reopened =
        PgGatewaySnapshots::open(fixture.repository(workspace.clone()), protection).unwrap();
    retired_uid.confirmed_version = original.confirmed_version;
    assert!(
        reopened
            .sync_reply(&retired_uid, "pod-uid", 2100, 500, 2)
            .is_err()
    );
    assert!(
        reopened
            .sync_reply(&restarted, "replacement-uid", 2150, 500, 2)
            .is_ok()
    );
    assert_eq!(reopened.initialize_workspace().unwrap(), epoch);
    fixture.evidence("snapshot-instance-registry.json", &json!({
        "status":"passed", "scope":"actual T07 sync_reply transaction; authenticated native product qualification remains separate",
        "server_contact":true, "lease_clock_preserved":true, "late_confirmation_rejected":true,
        "failed_replacement_rolled_back":true, "same_uid_restart_is_full":true,
        "retired_uid_stays_fenced_after_pg_restart":true
    }));
}

#[test]
#[ignore = "requires an exclusive owned PostgreSQL 16.16 TLS fixture"]
fn real_pg_loss_evidence_admission_tracks_current_management_epoch_without_usage_ack() {
    use hiroute_management_storage::tier1::loss::{
        EvidenceScope, StorageLossError, registration_identities,
    };
    let fixture = Fixture::load_native();
    fixture.bootstrap();
    fixture.runtime().block_on(async {
        let migration = PgPool::open(fixture.config("migrate")).await.unwrap();
        migration
            .bootstrap_gateway_sync("hiroute_runtime")
            .await
            .unwrap();
        migration.install_tier1_schema().await.unwrap();
    });
    let workspace = common::workspace();
    let repository = fixture.repository(workspace.clone());
    let key = SnapshotProtectionKey::new(ProtectedSecret::new(vec![73; 32]).unwrap()).unwrap();
    let snapshots = PgGatewaySnapshots::open(repository.clone(), key).unwrap();
    let epoch = snapshots.initialize_workspace().unwrap();
    let capture = include_str!("../fixtures/tier1-loss/registration-only.jsonl");
    let registrations: serde_json::Value =
        serde_json::from_str(capture.lines().next().unwrap()).unwrap();
    let registration = serde_json::to_vec(&registrations[0]).unwrap();
    let mut scope = EvidenceScope {
        workspace: workspace.to_string(),
        control_epoch: epoch.clone(),
        claim_uid: "trusted-loss-volume".into(),
        identities: registration_identities(&registration).unwrap().into(),
    };
    let mut original = request(&workspace, "loss-process");
    let instance = original.instance.clone().unwrap();
    let runtime = fixture
        .runtime()
        .block_on(PgPool::open(fixture.config("runtime")))
        .unwrap();
    let live_commit = |instance: &v1::InstanceIdentity| {
        fixture
            .runtime()
            .block_on(runtime.commit_session_bound_tier1_loss(&scope, &registration, &[], instance))
    };
    assert!(matches!(
        live_commit(&instance),
        Err(StorageLossError::WrongScope)
    ));

    commit_initial_configuration(
        &repository,
        "wal-session-configuration",
        "wal-session-source",
    );
    let plan = publication(&workspace, 1);
    repository.prepare_publication(&plan, None).unwrap();
    repository
        .mark_publication_active(&workspace, plan.publication_revision, &plan.digest)
        .unwrap();
    let version = publish(&snapshots, 1000);
    snapshots
        .sync_reply(&original, "pod-uid", 1500, 500, 2)
        .unwrap();
    assert!(matches!(
        live_commit(&instance),
        Err(StorageLossError::WrongScope)
    ));
    original.confirmed_version = Some(version.clone());
    snapshots
        .sync_reply(&original, "pod-uid", 1550, 500, 2)
        .unwrap();
    live_commit(&instance).unwrap();

    let mut restarted = request(&workspace, "restarted-loss-process");
    let current = restarted.instance.clone().unwrap();
    snapshots
        .sync_reply(&restarted, "pod-uid", 1600, 500, 2)
        .unwrap();
    assert!(matches!(
        live_commit(&instance),
        Err(StorageLossError::WrongScope)
    ));
    assert!(matches!(
        live_commit(&current),
        Err(StorageLossError::WrongScope)
    ));
    restarted.confirmed_version = Some(version);
    snapshots
        .sync_reply(&restarted, "pod-uid", 1650, 500, 2)
        .unwrap();
    live_commit(&current).unwrap();
    fixture.runtime().block_on(async {
        runtime
            .commit_managed_tier1_loss(&scope, &registration, &[], &instance)
            .await
            .unwrap();
        let alerts = runtime
            .tier1_loss_alerts(workspace.as_str(), &epoch, None, 100)
            .await
            .unwrap();
        assert_eq!(alerts.len(), 1);
        assert!(
            alerts[0]
                .streams
                .iter()
                .all(|stream| stream.through_sequence.is_none())
        );
        scope.control_epoch = "unverified-loss-generation".into();
        assert!(matches!(
            runtime
                .commit_managed_tier1_loss(&scope, &registration, &[], &instance)
                .await,
            Err(StorageLossError::WrongScope)
        ));
    });
}
