use super::{ManagementStartOptions, start_management};
use hiroute_diagnostics::{
    event::ProcessRole,
    record::Component,
    runtime::{DiagnosticRuntime, RuntimeConfig},
};
use hiroute_management_storage::test_support as common;
use std::{sync::Arc, time::Duration};

#[test]
#[ignore = "requires a fresh, exclusive native PostgreSQL fixture and isolated management home"]
fn failed_management_startups_and_normal_shutdown_leave_drained_boots() {
    const NAME: &str = "management::backup_lifecycle_tests::failed_management_startups_and_normal_shutdown_leave_drained_boots";
    if crate::test_support::isolated_ignored_agent_home(NAME) {
        return;
    }
    let fixture = common::Fixture::load_native();
    fixture.bootstrap();
    let directory = crate::test_support::private_tempdir();
    let root = directory.path().canonicalize().unwrap();
    let assets = root.join("assets");
    let storage = root.join("storage");
    let runtime = root.join("run");
    let workspace = common::workspace();
    let diagnostics = Arc::new(DiagnosticRuntime::start(RuntimeConfig {
        root: root.join("diagnostics"),
        role: ProcessRole::Daemon,
        component: Component::Daemon,
        parent_session_id: None,
        level_override: None,
    }));
    let start = || {
        start_management(
            fixture.config("runtime"),
            workspace.clone(),
            &storage,
            &runtime,
            assets.clone(),
            diagnostics.clone(),
            ManagementStartOptions::default(),
        )
    };
    let assert_drained_boots = |expected| {
        fixture.operator_sql(&format!(
            "DO $$ BEGIN IF (SELECT count(*) FROM hiroute.management_backup_participant) <> {expected}
             OR EXISTS (SELECT FROM hiroute.management_backup_participant
                        WHERE NOT drained OR drained_at IS NULL OR drained_freeze_id IS NOT NULL)
             THEN RAISE EXCEPTION 'startup or shutdown left unconfirmed boots'; END IF; END $$;"
        ));
    };

    assert_drained_boots(0);
    std::fs::write(&storage, b"not a directory").unwrap();
    assert!(start().err().unwrap().contains("ownership directory"));
    assert_drained_boots(1);
    std::fs::remove_file(&storage).unwrap();

    // No console assets. Control has already opened its actual listener.
    let error = start()
        .err()
        .expect("missing console assets must fail startup");
    assert!(!error.contains("drain unconfirmed"), "{error}");
    assert_drained_boots(2);

    std::fs::create_dir(&assets).unwrap();
    std::fs::write(assets.join("index.html"), "H03 management lifecycle").unwrap();
    let mut management = start().unwrap();
    assert_eq!(
        management.join(Duration::ZERO),
        Err("management shutdown must be requested before join".into())
    );
    management.shutdown();
    management.join(Duration::from_secs(10)).unwrap();
    management.join(Duration::from_secs(10)).unwrap();
    assert_drained_boots(3);
    drop(management);
    // The budget worker must not require Redis on the startup path or wait
    // for its one-minute timer before the backup owner can drain.
    let mut with_timer = start_management(
        fixture.config("runtime"),
        workspace,
        &storage,
        &runtime,
        assets,
        diagnostics.clone(),
        ManagementStartOptions {
            budget_read: Some(super::ManagementBudgetRedisDeployment {
                url: "rediss://localhost:1/0".into(),
                username: "fixture".into(),
                password_file: root.join("unused-password"),
                ca_file: root.join("unused-ca"),
                prefix: "fixture:".into(),
                connection_timeout_ms: 1000,
                operation_timeout_ms: 1000,
                max_in_flight: 1,
            }),
            ..ManagementStartOptions::default()
        },
    )
    .unwrap();
    let started = std::time::Instant::now();
    with_timer.shutdown();
    with_timer.join(Duration::from_secs(10)).unwrap();
    assert!(started.elapsed() < Duration::from_secs(30));
    assert_drained_boots(4);
    diagnostics.shutdown();
}
