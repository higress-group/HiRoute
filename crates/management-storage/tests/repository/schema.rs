use super::*;

#[test]
#[ignore = "requires an exclusive owned PostgreSQL fixture"]
fn real_pg_schema_admission_and_runtime_cannot_repair_it() {
    let fixture = Fixture::load_native();
    fixture.bootstrap();
    let workspace = common::workspace();
    let repository = fixture.repository(workspace.clone());
    let runtime = fixture.runtime();
    runtime.block_on(async {
        let runtime_pool = PgPool::open(fixture.config("runtime")).await.unwrap();
        let client = runtime_pool.get().await.unwrap();
        assert_eq!(
            client
                .batch_execute("UPDATE hiroute.control_repository_meta SET version=4")
                .await
                .unwrap_err()
                .code()
                .unwrap()
                .code(),
            "42501"
        );
        drop(client);
        let migration = PgPool::open(fixture.config("migrate")).await.unwrap();
        let client = migration.get().await.unwrap();
        client
            .batch_execute("ALTER TABLE hiroute.control_effects RENAME TO control_effects_hidden")
            .await
            .unwrap();
        assert!(PgControlRepository::open(fixture.config("runtime"), workspace.clone()).is_err());
        assert!(
            migration
                .bootstrap_control_repository("hiroute_runtime")
                .await
                .is_err(),
            "existing corrupt schema must not be recreated over its journal"
        );
        client
            .batch_execute("ALTER TABLE hiroute.control_effects_hidden RENAME TO control_effects")
            .await
            .unwrap();
        repository.current_revisions(&workspace).unwrap();
        client
            .batch_execute("UPDATE hiroute.control_repository_meta SET version=4")
            .await
            .unwrap();
        assert!(PgControlRepository::open(fixture.config("runtime"), workspace.clone()).is_err());
        assert!(
            migration
                .bootstrap_control_repository("hiroute_runtime")
                .await
                .is_err()
        );
        client
            .batch_execute("UPDATE hiroute.control_repository_meta SET version=3")
            .await
            .unwrap();
        migration
            .bootstrap_control_repository("hiroute_runtime")
            .await
            .unwrap();

        // Removing both publication tables from v2 must remain a corruption
        // error. Only an intact v1 layout may receive the additive migration.
        client
            .execute(
                "INSERT INTO hiroute.workspace_revision_heads(workspace_id,revision) VALUES($1,17)",
                &[&workspace.as_str()],
            )
            .await
            .unwrap();
        let before_upgrade = repository.current_revisions(&workspace).unwrap();
        assert_eq!(before_upgrade.target, 17);
        client
            .batch_execute(
                "ALTER TABLE hiroute.publication_heads RENAME TO publication_heads_saved;
             ALTER TABLE hiroute.gateway_publications RENAME TO gateway_publications_saved",
            )
            .await
            .unwrap();
        assert!(PgControlRepository::open(fixture.config("runtime"), workspace.clone()).is_err());
        assert!(
            migration
                .bootstrap_control_repository("hiroute_runtime")
                .await
                .is_err()
        );
        client
            .batch_execute(
                "ALTER TABLE hiroute.decision_services RENAME TO decision_services_saved;
             ALTER TABLE hiroute.decision_service_heads RENAME TO decision_service_heads_saved;
             ALTER TABLE hiroute.decision_source_effects RENAME TO decision_source_effects_saved;
             UPDATE hiroute.control_repository_meta SET version=1",
            )
            .await
            .unwrap();
        migration
            .bootstrap_control_repository("hiroute_runtime")
            .await
            .unwrap();
        // The detached migration connection task must finish on this current-thread
        // runtime before its session lock is released. Do not block that runtime
        // while the synchronous repository admission waits for the same lock.
        let config = fixture.config("runtime");
        let migrated_workspace = workspace.clone();
        let migrated = tokio::task::spawn_blocking(move || {
            PgControlRepository::open(config, migrated_workspace)
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            migrated.current_revisions(&workspace).unwrap(),
            before_upgrade
        );
        let row = client
            .query_one(
                "SELECT version FROM hiroute.control_repository_meta WHERE singleton=true",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(row.get::<_, i32>(0), 3);
        client
            .batch_execute(
                "DROP TABLE hiroute.decision_source_effects;
             DROP TABLE hiroute.decision_service_heads;
             DROP TABLE hiroute.decision_services;
             ALTER TABLE hiroute.decision_services_saved RENAME TO decision_services;
             ALTER TABLE hiroute.decision_service_heads_saved RENAME TO decision_service_heads;
             ALTER TABLE hiroute.decision_source_effects_saved RENAME TO decision_source_effects;
             DROP TABLE hiroute.publication_heads;
             DROP TABLE hiroute.gateway_publications;
             ALTER TABLE hiroute.gateway_publications_saved RENAME TO gateway_publications;
             ALTER TABLE hiroute.publication_heads_saved RENAME TO publication_heads",
            )
            .await
            .unwrap();
        migration
            .bootstrap_control_repository("hiroute_runtime")
            .await
            .unwrap();
    });
}
