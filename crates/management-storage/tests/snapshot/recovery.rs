use super::*;

#[test]
#[ignore = "requires an exclusive owned PostgreSQL 16.16 fixture"]
fn restored_generation_resets_warm_and_unrecorded_processes_before_new_deletions() {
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
    let workspace = WorkspaceId::parse("t18/snapshot-recovery").unwrap();
    let repository = pg.repository(workspace.clone());
    commit_initial_configuration(
        &repository,
        "snapshot-recovery-configuration",
        "snapshot-recovery-source",
    );
    let key = SnapshotProtectionKey::new(ProtectedSecret::new(vec![71; 32]).unwrap()).unwrap();
    let store = PgGatewaySnapshots::open(repository.clone(), key).unwrap();
    let previous = store.initialize_workspace().unwrap();
    let active = publication(&workspace, 1);
    repository.prepare_publication(&active, None).unwrap();
    repository
        .mark_publication_active(&workspace, active.publication_revision, &active.digest)
        .unwrap();
    let old_version = publish(&store, 1000);
    let old_cursor = store
        .append_deletion(&previous, "checkpoint-session", 1, "checkpoint-delete")
        .unwrap();
    let mut warm = request(&workspace, "warm-process");
    warm.confirmed_version = Some(old_version.clone());
    assert!(matches!(
        store
            .sync_reply(&warm, "pod-uid", 1100, 2000, 2)
            .unwrap()
            .configuration,
        Some(Configuration::FullBundle(_))
    ));
    warm.deletion_cursor = Some(old_cursor.clone());
    warm.cleared_through = Some(old_cursor.clone());
    assert!(matches!(
        store
            .sync_reply(&warm, "pod-uid", 1200, 2000, 2)
            .unwrap()
            .configuration,
        Some(Configuration::Unchanged(_))
    ));
    let mut unrecorded = request(&workspace, "unrecorded-process");
    let identity = unrecorded.instance.as_mut().unwrap();
    identity.pod_name = "gateway-1".into();
    identity.pod_uid = "pod-uid-1".into();
    unrecorded.confirmed_version = Some(old_version);
    unrecorded.deletion_cursor = Some(old_cursor.clone());
    unrecorded.cleared_through = Some(old_cursor.clone());

    let next = "t18-restored-epoch";
    // Stage only coordinator-owned rows. Publication, bundle assembly and both
    // process handshakes below use the existing production entry points.
    pg.operator_sql(&format!(
        "BEGIN; \
         INSERT INTO hiroute.gateway_control_epochs \
         (workspace_id,control_epoch,previous_control_epoch,recovery_id) \
         VALUES('{workspace}','{next}','{previous}','t18-restore'); \
         UPDATE hiroute.gateway_sync_workspaces SET control_epoch='{next}',active_bundle_revision=NULL \
         WHERE workspace_id='{workspace}'; \
         INSERT INTO hiroute.gateway_deletion_barriers \
         (workspace_id,control_epoch,sequence,session_id,session_generation,operation_id) \
         SELECT workspace_id,'{next}',sequence,session_id,session_generation,operation_id \
         FROM hiroute.gateway_deletion_barriers \
         WHERE workspace_id='{workspace}' AND control_epoch='{previous}'; COMMIT;"
    ));
    assert!(store.current_context().is_err());
    pg.runtime().block_on(async {
        let pool = PgPool::open(pg.config("runtime")).await.unwrap();
        let status = pool.gateway_epoch(workspace.as_str()).await.unwrap();
        assert_eq!(status.control_epoch.as_deref(), Some(next));
        assert!(!status.recovery_ready);
    });
    assert!(store.sync_reply(&warm, "pod-uid", 1300, 2000, 2).is_err());
    assert!(
        store
            .append_deletion(next, "blocked", 1, "blocked-delete")
            .is_err()
    );
    pg.operator_sql(&format!(
        "UPDATE hiroute.gateway_control_epochs SET recovery_ready=true \
         WHERE workspace_id='{workspace}' AND control_epoch='{next}';"
    ));
    let version = publish(&store, 1400);
    assert_eq!(version.control_epoch, next);
    assert_eq!(version.bundle_revision, 1);
    pg.runtime().block_on(async {
        let pool = PgPool::open(pg.config("runtime")).await.unwrap();
        let status = pool.gateway_epoch(workspace.as_str()).await.unwrap();
        assert_eq!(status.control_epoch.as_deref(), Some(next));
        assert!(status.recovery_ready);
    });

    for process in [&mut warm, &mut unrecorded] {
        let uid = process.instance.as_ref().unwrap().pod_uid.clone();
        let offered = store.sync_reply(process, &uid, 1500, 2000, 2).unwrap();
        assert!(offered.target_version.as_ref() == Some(&version));
        assert!(matches!(
            offered.configuration,
            Some(Configuration::FullBundle(_))
        ));
        let transition = offered.recovery.unwrap();
        assert_eq!(transition.previous_control_epoch, previous);
        assert_eq!(transition.next_control_epoch, next);
        assert_eq!(transition.recovery_id, "t18-restore");
        let reset = offered.deletions.unwrap();
        assert!(reset.reset_required);
        assert!(reset.barriers.is_empty());
        let reset_cursor = reset.next.unwrap();
        assert_eq!(reset_cursor.control_epoch, next);
        assert_eq!(reset_cursor.sequence, old_cursor.sequence);

        let mut unoffered = process.clone();
        unoffered.confirmed_version = Some(version.clone());
        unoffered.deletion_cursor = Some(reset_cursor.clone());
        unoffered.cleared_through = Some(v1::DeletionCursor {
            control_epoch: next.into(),
            sequence: reset_cursor.sequence + 1,
        });
        assert!(store.sync_reply(&unoffered, &uid, 1600, 2000, 2).is_err());

        // The first full response may have been lost. Repeating the last old
        // confirmation must keep the same transition and whole-mirror reset.
        let retry = store.sync_reply(process, &uid, 1700, 2000, 2).unwrap();
        assert!(retry.recovery.as_ref() == Some(&transition));
        assert!(matches!(
            retry.configuration,
            Some(Configuration::FullBundle(_))
        ));
        assert!(retry.deletions.unwrap().reset_required);
        process.confirmed_version = Some(version.clone());
        process.deletion_cursor = Some(reset_cursor.clone());
        process.cleared_through = Some(v1::DeletionCursor {
            control_epoch: previous.clone(),
            sequence: 500,
        });
        assert!(
            store
                .sync_reply(process, &uid, 1800, 2000, 2)
                .unwrap()
                .deletions
                .unwrap()
                .reset_required
        );
        process.cleared_through = Some(reset_cursor);
        let confirmed = store.sync_reply(process, &uid, 1900, 2000, 2).unwrap();
        assert!(confirmed.recovery.is_none());
        assert!(matches!(
            confirmed.configuration,
            Some(Configuration::Unchanged(_))
        ));
        assert!(!confirmed.deletions.unwrap().reset_required);
    }

    assert!(
        store
            .append_deletion(&previous, "late-old", 1, "late-old-delete")
            .is_err()
    );
    assert!(store.compact_deletions_through(&old_cursor).is_err());
    let appended = store
        .append_deletion(next, "new-session", 2, "new-delete")
        .unwrap();
    assert_eq!(appended.control_epoch, next);
    assert_eq!(appended.sequence, old_cursor.sequence + 1);
    let page = store
        .sync_reply(&warm, "pod-uid", 2000, 2000, 2)
        .unwrap()
        .deletions
        .unwrap();
    assert!(!page.reset_required);
    assert_eq!(page.barriers.len(), 1);
    assert_eq!(page.barriers[0].operation_id, "new-delete");
    warm.deletion_cursor = Some(old_cursor);
    warm.cleared_through = Some(v1::DeletionCursor {
        control_epoch: previous,
        sequence: 500,
    });
    let reset = store
        .sync_reply(&warm, "pod-uid", 2100, 2000, 2)
        .unwrap()
        .deletions
        .unwrap();
    assert!(reset.reset_required);
    assert!(reset.next.as_ref() == Some(&appended));
    warm.deletion_cursor = reset.next;
    assert!(
        store
            .sync_reply(&warm, "pod-uid", 2200, 2000, 2)
            .unwrap()
            .deletions
            .unwrap()
            .reset_required
    );
    warm.cleared_through = Some(appended);
    assert!(
        !store
            .sync_reply(&warm, "pod-uid", 2300, 2000, 2)
            .unwrap()
            .deletions
            .unwrap()
            .reset_required
    );
}
