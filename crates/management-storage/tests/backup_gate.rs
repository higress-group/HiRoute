//! Prepared real PostgreSQL checks for the production gate; not a connection-count proxy.
#[allow(dead_code)]
#[path = "repository/common.rs"]
mod common;
use hiroute_domain::ControlRepositoryPort;
use hiroute_management_storage::PgPool;
use std::time::{Duration, Instant};

fn registration_waits_for_operator_freeze(fixture: &common::Fixture) {
    // Same one-bigint lock the production Python operator takes before the
    // preflight. Holding it lets the test observe a genuinely racing boot.
    const REGISTRATION_LOCK: i64 = 0x48_69_52_6f_75_74_66;
    fixture.runtime().block_on(async {
        let pool = PgPool::open(fixture.config("migrate")).await.unwrap();
        let session = pool.get().await.unwrap();
        session
            .query_one("SELECT pg_advisory_lock($1)", &[&REGISTRATION_LOCK])
            .await
            .unwrap();
        let repository = fixture.repository(common::workspace());
        let registration = std::thread::spawn(move || repository.backup_participant().is_err());
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            let pending: bool = session.query_one(
                "SELECT EXISTS(SELECT FROM pg_locks WHERE locktype='advisory' AND objsubid=1
                 AND classid=($1::bigint >> 32)::oid AND objid=($1::bigint & 4294967295)::oid
                 AND database=(SELECT oid FROM pg_database WHERE datname=current_database())
                 AND mode='ShareLock' AND NOT granted)",
                &[&REGISTRATION_LOCK],
            ).await.unwrap().get(0);
            if pending {
                break;
            }
            assert!(!registration.is_finished(), "registration bypassed the operator lock");
            assert!(Instant::now() < until, "registration never reached the operator lock");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        session.batch_execute("UPDATE hiroute.management_backup_gate SET freeze_id='prepared-racing-freeze',previous_connection_limit=-1 WHERE singleton;")
            .await.unwrap();
        session
            .query_one("SELECT pg_advisory_unlock($1)", &[&REGISTRATION_LOCK])
            .await
            .unwrap();
        assert!(registration.join().unwrap());
    });
    fixture.operator_sql("DO $$BEGIN IF EXISTS(SELECT FROM hiroute.management_backup_participant) THEN RAISE EXCEPTION 'a racing boot registered across freeze'; END IF; END$$;");
    fixture.operator_sql("UPDATE hiroute.management_backup_gate SET freeze_id=NULL,previous_connection_limit=NULL WHERE singleton;");
}

#[test]
#[ignore = "requires an exclusive owned native PostgreSQL 16.16 fixture"]
fn real_management_freeze_blocks_new_writes_and_requires_explicit_boot_drain() {
    let fixture = common::Fixture::load_native();
    fixture.bootstrap();
    registration_waits_for_operator_freeze(&fixture);
    let workspace = common::workspace();
    let repository = fixture.repository(workspace);
    let mut participant = repository.backup_participant().unwrap();
    let pool = repository.usage_pool().unwrap();
    repository
        .current_revisions(repository.workspace())
        .unwrap();
    fixture.operator_sql("UPDATE hiroute.management_backup_gate SET freeze_id='prepared-freeze-test',previous_connection_limit=-1 WHERE singleton;");
    assert!(
        repository
            .current_revisions(repository.workspace())
            .is_err()
    );
    let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !participant.freeze_requested() {
        assert!(std::time::Instant::now() < until);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(matches!(
        fixture.runtime().block_on(pool.get_fast()),
        Err(hiroute_management_storage::PgError::Permission)
    ));
    let last = repository.pool_metrics().last_failure.unwrap();
    assert_eq!(last.phase, "backup_frozen");
    assert_eq!(last.error, hiroute_management_storage::PgError::Permission);
    // A direct test owns no network listeners. Actual native qualification must
    // first join RPC/Console/Control and their admitted transport responses.
    repository
        .close_and_drain(std::time::Duration::from_secs(5))
        .unwrap();
    participant
        .finish_drained(std::time::Duration::from_secs(5))
        .unwrap();
    fixture.operator_sql("DO $$BEGIN IF EXISTS(SELECT FROM hiroute.management_backup_participant WHERE NOT drained) THEN RAISE EXCEPTION 'unconfirmed boot';END IF;END$$;");
    // A fresh process cannot silently bypass a retained freeze.
    assert!(
        fixture
            .repository(common::workspace())
            .backup_participant()
            .is_err()
    );
    fixture.operator_sql("UPDATE hiroute.management_backup_gate SET freeze_id=NULL,previous_connection_limit=NULL WHERE singleton;");
    let reopened = fixture.repository(common::workspace());
    let mut boot = reopened.backup_participant().unwrap();
    reopened
        .close_and_drain(std::time::Duration::from_secs(5))
        .unwrap();
    boot.finish_drained(std::time::Duration::from_secs(5))
        .unwrap();

    let mut disconnected = fixture
        .repository(common::workspace())
        .backup_participant()
        .unwrap();
    fixture.operator_sql("SELECT pg_terminate_backend(backend_pid) FROM hiroute.management_backup_participant WHERE NOT drained;");
    let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !disconnected.freeze_requested() {
        assert!(std::time::Instant::now() < until);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(
        disconnected.finish_drained(std::time::Duration::from_secs(5)),
        Err(hiroute_management_storage::PgError::Connection)
    );
    fixture.operator_sql("DO $$BEGIN IF NOT EXISTS(SELECT FROM hiroute.management_backup_participant WHERE NOT drained) THEN RAISE EXCEPTION 'disconnected boot was drained';END IF;END$$;");
}
