//! Actual migration processes against an explicitly owned PostgreSQL fixture.
//! Run this ignored target with --test-threads=1 on its exclusive fixture.
#![cfg(unix)]

#[path = "migration/common.rs"]
mod common;
#[path = "migration/join_grants.rs"]
mod join_grants;
#[path = "migration/legacy_registration.rs"]
mod legacy_registration;

use common::*;
use hiroute_domain::WorkspaceId;
use hiroute_management_storage::{PgPool, repository::PgControlRepository};
use serde_json::json;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an exclusive owned PostgreSQL 16.16 TLS fixture"]
async fn real_pg_migration_process_exclusion_disconnect_rollback_and_admission() {
    let fixture = Fixture::load();
    let operator = fixture.operator().await;
    let prefix = format!("t16_{}", std::process::id());
    let schema = format!("{prefix}_control");
    let failed_schema = format!("{prefix}_failed");
    let helpers = format!("{prefix}_ops");
    let trigger = format!("{prefix}_ddl");
    operator
        .batch_execute(&format!(
            "CREATE SCHEMA {schema} AUTHORIZATION hiroute_migrate; \
             CREATE SCHEMA {failed_schema} AUTHORIZATION hiroute_migrate; \
             CREATE SCHEMA {helpers};"
        ))
        .await
        .unwrap();
    // The fixture operator injects deterministic interruption points. Production
    // migration SQL remains unchanged and runs under the restricted migration role.
    operator
        .batch_execute(&format!(
            "CREATE FUNCTION {helpers}.intercept_ddl() RETURNS event_trigger \
             LANGUAGE plpgsql SECURITY DEFINER SET search_path=pg_catalog AS $$ \
             DECLARE command record; BEGIN \
             FOR command IN SELECT * FROM pg_event_trigger_ddl_commands() LOOP \
               IF command.object_identity='{schema}.management_bootstrap' THEN \
                 PERFORM pg_advisory_xact_lock({BARRIER_LOCK}); \
               END IF; \
               IF command.object_identity='{failed_schema}.plan_versions' THEN \
                 RAISE EXCEPTION 'owned T16 late DDL failure'; \
               END IF; \
             END LOOP; END $$; \
             CREATE EVENT TRIGGER {trigger} ON ddl_command_end WHEN TAG IN \
             ('CREATE TABLE') EXECUTE FUNCTION {helpers}.intercept_ddl();"
        ))
        .await
        .unwrap();
    operator
        .query_one("SELECT pg_advisory_lock($1)", &[&BARRIER_LOCK])
        .await
        .unwrap();
    let first = fixture.bootstrap(&schema);
    let first_pid = wait_for_lock(&operator, 1, 0).await[0];
    let second = fixture.bootstrap(&schema);
    let holders = wait_for_lock(&operator, 1, 1).await;
    assert_eq!(holders, vec![first_pid]);
    let stalled_pid = wait_for_barrier(&operator).await;
    assert_eq!(
        stalled_pid, first_pid,
        "the DDL connection itself must retain the session migration lock"
    );
    assert!(
        operator
            .query_one("SELECT pg_terminate_backend($1)", &[&first_pid])
            .await
            .unwrap()
            .get::<_, bool>(0)
    );
    output(first, false).await;
    let second_pid = wait_for_lock(&operator, 1, 0).await[0];
    assert_ne!(first_pid, second_pid);
    operator
        .query_one("SELECT pg_advisory_unlock($1)", &[&BARRIER_LOCK])
        .await
        .unwrap();
    output(second, true).await;
    wait_for_lock(&operator, 0, 0).await;
    output(fixture.bootstrap(&schema), true).await;
    wait_for_lock(&operator, 0, 0).await;

    // Keep the pool alive: a cancelled acquisition must close the physical
    // backend before the pool can recycle a session that still wants the lock.
    operator
        .query_one("SELECT pg_advisory_lock($1)", &[&MIGRATION_LOCK])
        .await
        .unwrap();
    let migration = PgPool::open(fixture.pg_config("migrate", &schema))
        .await
        .unwrap();
    let contender = migration.clone();
    let waiting = tokio::spawn(async move {
        contender
            .bootstrap_control_repository("hiroute_runtime")
            .await
    });
    wait_for_lock(&operator, 1, 1).await;
    waiting.abort();
    assert!(waiting.await.unwrap_err().is_cancelled());
    assert_eq!(
        migration.status().size,
        0,
        "cancelled backend must leave the pool"
    );
    operator
        .query_one("SELECT pg_advisory_unlock($1)", &[&MIGRATION_LOCK])
        .await
        .unwrap();
    wait_for_lock(&operator, 0, 0).await;
    migration
        .bootstrap_control_repository("hiroute_runtime")
        .await
        .unwrap();
    wait_for_lock(&operator, 0, 0).await;

    let mut rollback_checks = Vec::new();
    for (target, success) in [
        ("3", true),
        ("0", false),
        ("1", false),
        ("2", false),
        ("4", false),
    ] {
        let receipt = output(
            fixture.command(
                &schema,
                &["check-rollback", "--target-version", target],
                "runtime",
            ),
            success,
        )
        .await;
        if success {
            assert_eq!(
                receipt,
                json!({
                    "rollback": {
                        "installed_version":3,
                        "minimum_version":3,
                        "maximum_version":3
                    },
                    "target_version":3
                })
            );
        } else {
            assert_eq!(receipt, json!({"ready":false,"error":"schema"}));
        }
        rollback_checks.push(json!({"target": target, "result": receipt}));
    }
    let workspace = WorkspaceId::parse("ws-t16-schema-admission").unwrap();
    assert!(
        PgControlRepository::open(fixture.pg_config("runtime", &schema), workspace.clone()).is_ok()
    );
    operator
        .batch_execute(&format!(
            "UPDATE {schema}.control_repository_meta SET version=4"
        ))
        .await
        .unwrap();
    assert!(
        PgControlRepository::open(fixture.pg_config("runtime", &schema), workspace.clone())
            .is_err(),
        "an unsupported schema must stop management readiness"
    );
    assert_eq!(
        output(fixture.command(&schema, &["probe"], "runtime"), false).await,
        json!({"ready":false,"error":"schema"})
    );
    output(fixture.bootstrap(&schema), false).await;
    operator
        .batch_execute(&format!(
            "UPDATE {schema}.control_repository_meta SET version=3"
        ))
        .await
        .unwrap();

    output(fixture.bootstrap(&failed_schema), false).await;
    let table_count: i64 = operator
        .query_one(
            "SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace \
             WHERE n.nspname=$1 AND c.relkind IN ('r','p')",
            &[&failed_schema],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(
        table_count, 0,
        "a late failure must roll back foundation, control tables and version markers together"
    );
    assert!(
        PgControlRepository::open(fixture.pg_config("runtime", &failed_schema), workspace).is_err()
    );
    wait_for_lock(&operator, 0, 0).await;
    operator
        .batch_execute(&format!(
            "DROP EVENT TRIGGER {trigger}; DROP SCHEMA {helpers} CASCADE"
        ))
        .await
        .unwrap();
    output(fixture.bootstrap(&failed_schema), true).await;
    fixture.evidence(json!({
        "verdict":"pass",
        "schema":schema,
        "failure_schema":failed_schema,
        "terminated_backend_pid":first_pid,
        "successor_backend_pid":second_pid,
        "migration_lock_key":MIGRATION_LOCK,
        "rollback_checks":rollback_checks,
        "assertions":[
            "two real bootstrap-control processes have one holder and one waiter",
            "migration DDL and session lock share one dedicated backend with pool_max_size=1",
            "terminating the lock backend allows the competing process to acquire it",
            "successful and failed commands release the migration session lock",
            "a cancelled checkout is detached, its lock is released and the same pool can migrate again",
            "repeat bootstrap-control is idempotent",
            "unsupported schema stops repository readiness and migration",
            "late DDL failure rolls back foundation, control tables and version markers together",
            "a failed migration can be retried after removing the injected fault"
        ]
    }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an exclusive owned PostgreSQL 16.16 TLS fixture"]
async fn real_pg_observation_migration_shares_lock_and_preserves_incompatible_data() {
    let fixture = Fixture::load();
    let operator = fixture.operator().await;
    let schema = format!("t95_{}_observation", std::process::id());
    operator
        .batch_execute(&format!(
            "CREATE SCHEMA {schema} AUTHORIZATION hiroute_migrate"
        ))
        .await
        .unwrap();
    output(fixture.bootstrap(&schema), true).await;
    let migration = PgPool::open(fixture.pg_config("migrate", &schema))
        .await
        .unwrap();
    migration.install_tier1_schema().await.unwrap();
    operator
        .query_one("SELECT pg_advisory_lock($1)", &[&MIGRATION_LOCK])
        .await
        .unwrap();
    let contender = migration.clone();
    let waiting = tokio::spawn(async move { contender.install_observation_query_schema().await });
    wait_for_lock(&operator, 1, 1).await;
    let before: bool = operator.query_one(
        "SELECT EXISTS(SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname=$1 AND c.relname='observation_query_version')",
        &[&schema],
    ).await.unwrap().get(0);
    assert!(
        !before,
        "observation DDL must wait for the T16 migration owner"
    );
    operator
        .query_one("SELECT pg_advisory_unlock($1)", &[&MIGRATION_LOCK])
        .await
        .unwrap();
    waiting.await.unwrap().unwrap();
    wait_for_lock(&operator, 0, 0).await;
    migration.install_observation_query_schema().await.unwrap();
    let workspace = WorkspaceId::parse("ws-t95-migration").unwrap();
    operator.batch_execute(&format!(
        "INSERT INTO {schema}.observation_query_meta(workspace,control_epoch,revision) VALUES('ws-t95-migration','fixture-epoch',17); \
         UPDATE {schema}.control_repository_meta SET version=4"
    )).await.unwrap();
    assert_eq!(
        migration.install_observation_query_schema().await,
        Err(hiroute_management_storage::PgError::Schema)
    );
    wait_for_lock(&operator, 0, 0).await;
    operator
        .batch_execute(&format!(
            "UPDATE {schema}.control_repository_meta SET version=3"
        ))
        .await
        .unwrap();
    migration.install_observation_query_schema().await.unwrap();
    let authority = std::sync::Arc::new(hiroute_observation::DigestAuthority::new([23; 32]));
    let pool = PgPool::open(fixture.pg_config("runtime", &schema))
        .await
        .unwrap();
    pool.probe().await.unwrap();
    let store = hiroute_management_storage::observation_query::PgObservationStore::from_pool(
        pool,
        "fixture-epoch".into(),
        authority.clone(),
    )
    .unwrap();
    store.bind_authority(&workspace).unwrap();
    hiroute_domain::ObservationQueryPort::get_status(&store, &workspace).unwrap();
    let replica = hiroute_management_storage::observation_query::PgObservationStore::open(
        fixture.pg_config("runtime", &schema),
        "fixture-epoch".into(),
        authority.clone(),
    )
    .unwrap();
    replica.bind_authority(&workspace).unwrap();
    drop(replica);
    let reopened = hiroute_management_storage::observation_query::PgObservationStore::open(
        fixture.pg_config("runtime", &schema),
        "fixture-epoch".into(),
        authority.clone(),
    )
    .unwrap();
    reopened.bind_authority(&workspace).unwrap();
    let wrong = hiroute_management_storage::observation_query::PgObservationStore::open(
        fixture.pg_config("runtime", &schema),
        "fixture-epoch".into(),
        std::sync::Arc::new(hiroute_observation::DigestAuthority::new([24; 32])),
    )
    .unwrap();
    assert_eq!(
        wrong.bind_authority(&workspace),
        Err(hiroute_domain::ObservationQueryError::Unauthorized)
    );
    operator.batch_execute(&format!(
        "ALTER TABLE {schema}.observation_query_content_chunk RENAME TO retained_content_chunk; \
         CREATE VIEW {schema}.observation_query_content_chunk AS SELECT * FROM {schema}.retained_content_chunk; \
         GRANT SELECT ON {schema}.observation_query_content_chunk TO hiroute_migrate,hiroute_runtime"
    )).await.unwrap();
    assert_eq!(
        migration.install_observation_query_schema().await,
        Err(hiroute_management_storage::PgError::Schema)
    );
    assert!(
        hiroute_management_storage::observation_query::PgObservationStore::open(
            fixture.pg_config("runtime", &schema),
            "fixture-epoch".into(),
            authority.clone(),
        )
        .is_err(),
        "a view with matching columns is not an admitted storage table"
    );
    operator
        .batch_execute(&format!(
            "DROP VIEW {schema}.observation_query_content_chunk; \
         ALTER TABLE {schema}.retained_content_chunk RENAME TO observation_query_content_chunk"
        ))
        .await
        .unwrap();
    operator
        .batch_execute(&format!(
            "ALTER TABLE {schema}.observation_query_content_chunk DROP COLUMN folded"
        ))
        .await
        .unwrap();
    assert_eq!(
        migration.install_observation_query_schema().await,
        Err(hiroute_management_storage::PgError::Schema)
    );
    wait_for_lock(&operator, 0, 0).await;
    assert!(
        hiroute_management_storage::observation_query::PgObservationStore::open(
            fixture.pg_config("runtime", &schema),
            "fixture-epoch".into(),
            authority
        )
        .is_err(),
        "runtime must reject the retained incompatible projection"
    );
    let revision: i64 = operator.query_one(
        &format!("SELECT revision FROM {schema}.observation_query_meta WHERE workspace=$1 AND control_epoch='fixture-epoch'"),
        &[&workspace.as_str()],
    ).await.unwrap().get(0);
    assert_eq!(
        revision, 17,
        "incompatible data is preserved, never initialized over"
    );
    let folded: bool = operator.query_one(
        "SELECT EXISTS(SELECT 1 FROM information_schema.columns WHERE table_schema=$1 AND table_name='observation_query_content_chunk' AND column_name='folded')",
        &[&schema],
    ).await.unwrap().get(0);
    assert!(
        !folded,
        "failed admission must not patch an incompatible development schema"
    );
    println!(
        "{}",
        json!({"verdict":"pass","schema":schema,"assertions":["T95 DDL waits for T16 session migration lock","repeat installation preserves current projection","unsupported control schema refuses installation","incompatible query schema remains preserved and rejected","all success and failure paths release migration ownership"]})
    );
}
