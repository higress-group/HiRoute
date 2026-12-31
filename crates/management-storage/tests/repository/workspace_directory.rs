use super::*;
use hiroute_management_storage::workspace_directory::PgWorkspaceDirectory;

fn directory_fixture() -> Fixture {
    let fixture = Fixture::load();
    fixture.control("start");
    fixture.runtime().block_on(async {
        let pool = PgPool::open(fixture.config("migrate")).await.unwrap();
        pool.bootstrap_gateway_sync("hiroute_runtime")
            .await
            .unwrap();
    });
    fixture
}

#[test]
#[ignore = "requires an exclusive owned PostgreSQL fixture"]
fn real_pg_workspace_create_and_initial_binding_commit_or_rollback_together() {
    let fixture = directory_fixture();
    let directory = PgWorkspaceDirectory::new(fixture.repository(common::workspace()));
    let first = common::workspace();
    let second = common::workspace();
    let ns = format!("create-{}", first.as_str());
    let (_, bound) = directory
        .create_workspace_with_workload(&first, "First", Some((&ns, "gateway")), 10)
        .unwrap();
    let bound = bound.unwrap();
    assert_eq!(bound.workspace_id, first.as_str());
    assert_eq!(bound.binding_generation, 1);
    assert_eq!(
        directory
            .create_workspace_with_workload(&second, "Second", Some((&ns, "gateway")), 20)
            .unwrap_err()
            .code,
        PortErrorCode::Conflict
    );
    assert!(directory.get_workspace(&second).unwrap().is_none());
    assert_eq!(
        directory.list_active_workloads(Some(&first)).unwrap(),
        vec![bound.clone()]
    );
    assert!(
        directory
            .list_active_workloads(Some(&second))
            .unwrap()
            .is_empty()
    );

    // A rejected identifier must also leave the requested ID available to retry.
    assert_eq!(
        directory
            .create_workspace_with_workload(&second, "Second", Some((&ns, "Bad Account")), 21)
            .unwrap_err()
            .code,
        PortErrorCode::InvalidData
    );
    assert!(directory.get_workspace(&second).unwrap().is_none());
    directory
        .unbind_workload(&ns, "gateway", Some(&first), None, 30)
        .unwrap();
    let (created, replacement) = directory
        .create_workspace_with_workload(&second, "Second", Some((&ns, "gateway")), 40)
        .unwrap();
    assert_eq!(created.workspace_id, second.as_str());
    let replacement = replacement.unwrap();
    assert_eq!(
        replacement.binding_generation, 2,
        "failed creation must not advance binding history"
    );
    assert_eq!(
        directory
            .bind_workload(&second, &ns, "gateway", 50)
            .unwrap(),
        replacement
    );
    assert_eq!(
        directory
            .create_workspace_with_workload(&second, "Duplicate", Some((&ns, "unused")), 60)
            .unwrap_err()
            .code,
        PortErrorCode::Conflict
    );
    assert_eq!(directory.get_workspace(&second).unwrap(), Some(created));
    assert_eq!(
        directory.list_active_workloads(Some(&second)).unwrap(),
        vec![replacement]
    );

    // An old confirmation must not unbind a newer grant to the same workspace.
    directory
        .unbind_workload(&ns, "gateway", Some(&second), Some(2), 61)
        .unwrap();
    let rebound = directory
        .bind_workload(&second, &ns, "gateway", 62)
        .unwrap();
    assert_eq!(rebound.binding_generation, 3);
    assert_eq!(
        directory
            .unbind_workload(&ns, "gateway", Some(&second), Some(2), 63)
            .unwrap_err()
            .code,
        PortErrorCode::Conflict
    );
    assert_eq!(
        directory.list_active_workloads(Some(&second)).unwrap(),
        vec![rebound]
    );

    let blank = common::workspace();
    let (created, binding) = directory
        .create_workspace_with_workload(&blank, "Without workload", None, 70)
        .unwrap();
    assert_eq!(created.workspace_id, blank.as_str());
    assert!(binding.is_none());
}

#[test]
#[ignore = "requires an exclusive owned PostgreSQL fixture"]
fn real_pg_workspace_create_competing_initial_bindings_only_commit_one_workspace() {
    let fixture = directory_fixture();
    let first = common::workspace();
    let second = common::workspace();
    let ns = format!("race-{}", first.as_str());
    let barrier = Arc::new(Barrier::new(2));
    let handles = [first.clone(), second.clone()].map(|workspace| {
        let directory = PgWorkspaceDirectory::new(fixture.repository(workspace.clone()));
        let barrier = Arc::clone(&barrier);
        let ns = ns.clone();
        std::thread::spawn(move || {
            barrier.wait();
            (
                workspace.clone(),
                directory.create_workspace_with_workload(
                    &workspace,
                    "Concurrent",
                    Some((&ns, "gateway")),
                    100,
                ),
            )
        })
    });
    let results = handles.map(|handle| handle.join().unwrap());
    assert_eq!(
        results.iter().filter(|(_, result)| result.is_ok()).count(),
        1
    );
    let directory = PgWorkspaceDirectory::new(fixture.repository(first));
    for (workspace, result) in results {
        match result {
            Ok((record, binding)) => {
                assert_eq!(directory.get_workspace(&workspace).unwrap(), Some(record));
                assert_eq!(binding.unwrap().binding_generation, 1);
            }
            Err(error) => {
                assert_eq!(error.code, PortErrorCode::Conflict);
                assert!(directory.get_workspace(&workspace).unwrap().is_none());
                assert!(
                    directory
                        .list_active_workloads(Some(&workspace))
                        .unwrap()
                        .is_empty()
                );
            }
        }
    }
}
