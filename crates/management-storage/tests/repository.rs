//! Management ports against a named real PostgreSQL fixture, never ambient DSNs.
#[path = "repository/common.rs"]
mod common;
use common::*;
use hiroute_domain::*;
use hiroute_management_storage::{PgPool, repository::PgControlRepository};
use serde_json::json;
use std::sync::{Arc, Barrier};

#[test]
#[ignore = "requires an exclusive owned PostgreSQL fixture"]
fn real_pg_operation_cas_workspace_effect_rollback_restart_and_outage() {
    let fixture = Fixture::load();
    fixture.bootstrap();
    let workspace = common::workspace();
    let repository = fixture.repository(workspace.clone());
    let second = fixture.repository(workspace.clone());
    let initial = source("source-primary");
    initial.validate().unwrap();
    let mut first = operation(&workspace, "first", 0, None, initial.clone());
    let permission = authorize(&repository, &first, "first");
    assert!(matches!(
        repository.begin_operation(&first, &permission).unwrap(),
        BeginOperationOutcome::Created
    ));
    assert!(repository.writer_recovery_required().unwrap());
    assert_eq!(repository.recoverable_operations().unwrap().len(), 1);
    assert!(
        matches!(
            repository.begin_operation(&first, &permission).unwrap(),
            BeginOperationOutcome::ExistingSame(_)
        ),
        "identical replay must precede one-shot capability re-consumption"
    );
    assert!(repository.operation_is_current(&first).unwrap());
    let loaded = second.load_operation(&first.operation_id).unwrap().unwrap();
    assert_eq!(loaded, first);
    let other_workspace = common::workspace();
    let foreign = repository.for_workspace(other_workspace.clone());
    assert!(
        foreign
            .load_operation(&first.operation_id)
            .unwrap()
            .is_none()
    );
    assert!(foreign.current_revisions(&workspace).is_err());
    let competitor = operation(&workspace, "competitor", 0, None, source("source-other"));
    let competitor_permission = authorize(&repository, &competitor, "competitor");
    assert_eq!(
        second
            .begin_operation(&competitor, &competitor_permission)
            .unwrap_err()
            .code,
        PortErrorCode::Conflict
    );
    let mut stale_journal = first.clone();
    first.transition(OperationState::Preparing).unwrap();
    repository.save_operation(&mut first).unwrap();
    stale_journal.transition(OperationState::Preparing).unwrap();
    assert_eq!(
        second.save_operation(&mut stale_journal).unwrap_err().code,
        PortErrorCode::Conflict
    );
    let effect = repository
        .apply_control(&first.operation_id, &workspace, 0, first.plan.control())
        .unwrap();
    assert!(matches!(
        repository
            .observe_control(&first.operation_id, &workspace)
            .unwrap(),
        EffectReconciliation::Staged(_)
    ));
    assert!(
        repository
            .compute_management_source(&initial.source_id)
            .unwrap()
            .is_none()
    );
    let mut tampered = effect.clone();
    tampered.target = other_workspace.to_string();
    assert!(repository.activate_control(&tampered).is_err());
    fixture.operator_sql("CREATE FUNCTION hiroute.t92_abort_source() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'owned transaction abort'; END $$; CREATE TRIGGER t92_abort_source BEFORE INSERT OR UPDATE ON hiroute.compute_management_sources FOR EACH ROW EXECUTE FUNCTION hiroute.t92_abort_source();");
    assert_eq!(
        repository.activate_control(&effect).unwrap_err().code,
        PortErrorCode::Unavailable
    );
    assert!(
        repository
            .compute_management_source(&initial.source_id)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        repository.current_revisions(&workspace).unwrap().target,
        0,
        "failed activation cannot commit only its new head"
    );
    assert!(matches!(
        repository
            .observe_control(&first.operation_id, &workspace)
            .unwrap(),
        EffectReconciliation::Staged(_)
    ));
    fixture.operator_sql("DROP TRIGGER t92_abort_source ON hiroute.compute_management_sources; DROP FUNCTION hiroute.t92_abort_source();");
    repository.activate_control(&effect).unwrap();
    assert_eq!(
        second
            .compute_management_source(&initial.source_id)
            .unwrap(),
        Some(initial.clone())
    );
    assert_eq!(repository.current_revisions(&workspace).unwrap().target, 1);
    assert_eq!(
        repository
            .native_source_network(&initial.source_id)
            .unwrap(),
        Some(NativeSourceNetworkRecordV1::initial(&initial).unwrap())
    );
    assert_eq!(
        repository.compensate_control(&effect).unwrap(),
        CompensationOutcome::Compensated
    );
    assert_eq!(
        repository.compensate_control(&effect).unwrap(),
        CompensationOutcome::AlreadyCompensated
    );
    assert!(
        repository
            .compute_management_source(&initial.source_id)
            .unwrap()
            .is_none()
    );
    assert_eq!(repository.current_revisions(&workspace).unwrap().target, 2);
    terminal(&repository, &mut first, OperationState::RolledBack);
    assert!(!repository.writer_recovery_required().unwrap());
    assert!(matches!(
        repository.begin_operation(&first, &permission).unwrap(),
        BeginOperationOutcome::ExistingSame(_)
    ));
    let stale = operation(&workspace, "stale-after-rollback", 0, None, initial.clone());
    let stale_permission = authorize(&repository, &stale, "stale-after-rollback");
    assert!(matches!(
        repository
            .begin_operation(&stale, &stale_permission)
            .unwrap(),
        BeginOperationOutcome::RevisionChanged(RevisionMismatch::Target)
    ));
    let create = operation(&workspace, "create-again", 2, None, initial.clone());
    let auth = authorize(&repository, &create, "create-again");
    assert!(matches!(
        repository.begin_operation(&create, &auth).unwrap(),
        BeginOperationOutcome::Created
    ));
    let effect = repository
        .apply_control(&create.operation_id, &workspace, 2, create.plan.control())
        .unwrap();
    repository.activate_control(&effect).unwrap();
    let mut create = create;
    terminal(&repository, &mut create, OperationState::Succeeded);
    let mut updated = initial.clone();
    updated.revision = 2;
    updated.display_name = "Changed once".into();
    let left = operation(&workspace, "race-left", 3, Some(&initial), updated.clone());
    let mut right_source = updated.clone();
    right_source.display_name = "Other change".into();
    let right = operation(&workspace, "race-right", 3, Some(&initial), right_source);
    let left_auth = authorize(&repository, &left, "race-left");
    let right_auth = authorize(&second, &right, "race-right");
    let barrier = Arc::new(Barrier::new(2));
    let outcomes = std::thread::scope(|scope| {
        let a = Arc::clone(&barrier);
        let left_repo = &repository;
        let left_value = &left;
        let left_permission = &left_auth;
        let a = scope.spawn(move || {
            a.wait();
            left_repo.begin_operation(left_value, left_permission)
        });
        let b = scope.spawn(|| {
            barrier.wait();
            second.begin_operation(&right, &right_auth)
        });
        [a.join().unwrap(), b.join().unwrap()]
    });
    assert_eq!(
        outcomes
            .iter()
            .filter(|value| matches!(value, Ok(BeginOperationOutcome::Created)))
            .count(),
        1
    );
    assert_eq!(
        outcomes
            .iter()
            .filter(|value| value
                .as_ref()
                .is_err_and(|error| error.code == PortErrorCode::Conflict))
            .count(),
        1
    );
    let mut winner = if matches!(outcomes[0], Ok(BeginOperationOutcome::Created)) {
        left
    } else {
        right
    };
    let effect = repository
        .apply_control(&winner.operation_id, &workspace, 3, winner.plan.control())
        .unwrap();
    repository.activate_control(&effect).unwrap();
    terminal(&repository, &mut winner, OperationState::Succeeded);
    let expected = repository
        .compute_management_source(&initial.source_id)
        .unwrap()
        .unwrap();
    let persisted = repository.compute_management_snapshot(&workspace).unwrap();
    assert_eq!(persisted.revisions.target, 4);
    assert_eq!(persisted.sources, vec![expected.clone()]);
    drop(repository);
    drop(second);
    fixture.control("restart");
    let restarted = fixture.repository(workspace.clone());
    assert_eq!(
        restarted
            .compute_management_snapshot(&workspace)
            .unwrap()
            .sources,
        vec![expected]
    );
    assert_eq!(
        restarted
            .load_operation(&winner.operation_id)
            .unwrap()
            .unwrap(),
        winner
    );
    // Synchronous ports are safe to call from a single-thread management runtime:
    // the driver work is owned by the dedicated bounded bridge, not nested block_on.
    fixture.runtime().block_on(async {
        assert_eq!(restarted.current_revisions(&workspace).unwrap().target, 4);
    });
    fixture.control("stop");
    assert_eq!(
        restarted.current_revisions(&workspace).unwrap_err().code,
        PortErrorCode::Unavailable
    );
    fixture.control("start");
    let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while restarted.current_revisions(&workspace).is_err() {
        assert!(std::time::Instant::now() < until);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(restarted.current_revisions(&workspace).unwrap().target, 4);
    fixture.evidence("operations-receipt.json",&json!({"workspace":workspace.as_str(),"target_revision":4,"operation_ids":[first.operation_id,create.operation_id,winner.operation_id],"assertions":["protected capability consumed once with idempotent replay","one workspace writer survives competing actor connections","stale journal generation and revision rejected","staged source invisible until activation","rollback restores state while advancing revision","cross-workspace reads cannot borrow an ID","two concurrent admitted writes only one wins","restart reads same committed source/journal without SQLite","sync port works in single-thread management async runtime","PG outage returns unavailable without empty success; reconnect reads durable state"],"verdict":"pass"}));
}

#[path = "repository/schema.rs"]
mod schema;

#[path = "repository/projection.rs"]
mod projection;

#[path = "repository/budgets.rs"]
mod budgets;

#[path = "repository/compute_compensation.rs"]
mod compute_compensation;

#[path = "repository/decisions.rs"]
mod decisions;

#[path = "repository/workspace_directory.rs"]
mod workspace_directory;
