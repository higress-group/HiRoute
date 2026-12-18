//! Prepared real PostgreSQL checks for the production gate; not a connection-count proxy.
#[allow(dead_code)]
#[path = "repository/common.rs"]
mod common;
use hiroute_domain::ControlRepositoryPort;

#[test]
#[ignore = "requires an exclusive owned native PostgreSQL 16.16 fixture"]
fn real_management_freeze_blocks_new_writes_and_requires_explicit_boot_drain() {
    let fixture = common::Fixture::load_native();
    fixture.bootstrap();
    let workspace = common::workspace();
    let repository = fixture.repository(workspace);
    let mut participant = repository.backup_participant().unwrap();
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
