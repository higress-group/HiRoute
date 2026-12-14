//! These cases execute only when selected on the final integrated main fixture.
use super::*;
use crate::test_common as common;
use crate::{
    repository::PgControlRepository,
    snapshot::{PgGatewaySnapshots, SnapshotProtectionKey},
};
use hiroute_domain::{ProtectedSecret, WorkspaceId};

fn target(workspace: &WorkspaceId, run: &str, created: i64) -> ManagedTextProgressTarget {
    ManagedTextProgressTarget {
        scope: ManagedTextScope {
            workspace_id: workspace.clone(),
            task_id: format!("task-{run}"),
            run_id: run.into(),
        },
        created_at_ms: created,
    }
}
fn available(read: ManagedTextProgressRead) -> ManagedTextProgressPage {
    match read {
        ManagedTextProgressRead::Available(page) => page,
        other => panic!("expected progress page: {other:?}"),
    }
}

#[test]
#[ignore = "requires owned native PG fixture; do not execute in implementation worktrees"]
fn postgres_progress_matches_local_windows_reopen_gap_eviction_and_privacy() {
    let fixture = common::Fixture::load_native();
    let mut migration = fixture.config("migrate");
    migration.schema = format!(
        "t96_progress_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    fixture.operator_sql(&format!(
        "CREATE SCHEMA \"{}\" AUTHORIZATION hiroute_migrate",
        migration.schema
    ));
    let runtime = fixture.runtime();
    runtime.block_on(async {
        let pool = PgPool::open(migration.clone()).await.unwrap();
        pool.bootstrap_gateway_sync("hiroute_runtime")
            .await
            .unwrap();
        pool.install_tier1_schema().await.unwrap();
        pool.install_observation_query_schema().await.unwrap();
    });
    drop(runtime);
    let workspace = WorkspaceId::parse("t96-progress").unwrap();
    let mut serving = migration.clone();
    serving.username = "hiroute_runtime".into();
    serving.password_file = fixture.config("runtime").password_file;
    let repository = PgControlRepository::open(serving, workspace.clone()).unwrap();
    let key = SnapshotProtectionKey::new(ProtectedSecret::new(vec![9; 32]).unwrap()).unwrap();
    let epoch = PgGatewaySnapshots::open(repository.clone(), key)
        .unwrap()
        .initialize_workspace()
        .unwrap();
    let open = || {
        PgObservationStore::from_pool(
            repository.usage_pool().unwrap(),
            epoch.clone(),
            std::sync::Arc::new(hiroute_observation::DigestAuthority::new([7; 32])),
        )
        .unwrap()
    };
    let temporary = tempfile::tempdir().unwrap();
    let local = hiroute_observation::LocalObservationStore::open(
        temporary.path().join("local"),
        hiroute_observation::DigestAuthority::new([7; 32]),
    )
    .unwrap();
    let now = system_now().unwrap();
    let scope = target(&workspace, "main", now);
    let pg = open();
    assert_eq!(
        pg.managed_text_progress_write_batch(&scope, "", false, now),
        local.managed_text_progress_write_batch(&scope, "", false, now)
    );
    assert_eq!(
        pg.managed_text_progress_read(&scope, None, 32),
        local.managed_text_progress_read(&scope, None, 32)
    );
    for text in ["é", "🙂x"] {
        assert_eq!(
            pg.managed_text_progress_write_batch(&scope, text, false, now),
            local.managed_text_progress_write_batch(&scope, text, false, now)
        );
    }
    let first = pg.managed_text_progress_read(&scope, None, 2).unwrap();
    assert_eq!(
        first,
        local.managed_text_progress_read(&scope, None, 2).unwrap()
    );
    let page = available(first);
    assert_eq!((page.text.as_str(), page.next_position), ("é", 2));
    let cursor = ManagedTextProgressCursor {
        visibility_generation: 0,
        segment: 0,
        position: 2,
    };
    assert_eq!(
        pg.managed_text_progress_read(&scope, Some(cursor), 4),
        local.managed_text_progress_read(&scope, Some(cursor), 4)
    );
    let invalid = ManagedTextProgressCursor {
        position: 3,
        ..cursor
    };
    assert_eq!(
        pg.managed_text_progress_read(&scope, Some(invalid), 4),
        Err(ManagedTextProgressReadError::InvalidCursor)
    );
    drop(pg);
    let pg = open();
    assert_eq!(
        pg.managed_text_progress_read(&scope, None, 32),
        local.managed_text_progress_read(&scope, None, 32)
    );
    assert_eq!(
        pg.managed_text_progress_write_batch(&scope, "new", true, now),
        local.managed_text_progress_write_batch(&scope, "new", true, now)
    );
    assert_eq!(
        pg.managed_text_progress_read(&scope, Some(cursor), 32),
        local.managed_text_progress_read(&scope, Some(cursor), 32)
    );
    assert_eq!(
        pg.managed_text_progress_read(&scope, Some(cursor), 32),
        Err(ManagedTextProgressReadError::Gap(
            ManagedTextProgressRecovery {
                visibility_generation: 0,
                segment: 1,
                position: 0
            }
        ))
    );
    let filled = target(&workspace, "filled", now);
    let body = "x".repeat(PROGRESS_BATCH_BYTES);
    for _ in 0..17 {
        assert_eq!(
            pg.managed_text_progress_write_batch(&filled, &body, false, now),
            local.managed_text_progress_write_batch(&filled, &body, false, now)
        );
    }
    let oldest = ManagedTextProgressCursor {
        visibility_generation: 0,
        segment: 0,
        position: 0,
    };
    assert_eq!(
        pg.managed_text_progress_read(&filled, Some(oldest), 32),
        local.managed_text_progress_read(&filled, Some(oldest), 32)
    );
    assert_eq!(
        pg.managed_text_progress_read(&filled, Some(oldest), 32),
        Err(ManagedTextProgressReadError::Evicted(
            ManagedTextProgressRecovery {
                visibility_generation: 0,
                segment: 0,
                position: PROGRESS_BATCH_BYTES as u64
            }
        ))
    );
    assert_eq!(
        pg.managed_text_progress_read(&filled, None, 32),
        local.managed_text_progress_read(&filled, None, 32)
    );
    let preview = pg
        .managed_text_delete_preview(&scope.scope, now, now)
        .unwrap();
    pg.managed_text_delete_apply(&preview).unwrap();
    let preview = local
        .managed_text_delete_preview(&scope.scope, now, now)
        .unwrap();
    local.managed_text_delete_apply(&preview).unwrap();
    assert_eq!(
        pg.managed_text_progress_read(&scope, None, 32),
        local.managed_text_progress_read(&scope, None, 32)
    );
    let current = ManagedTextProgressCursor {
        visibility_generation: 0,
        segment: 1,
        position: 0,
    };
    assert_eq!(
        pg.managed_text_progress_read(&scope, Some(current), 32),
        Err(ManagedTextProgressReadError::Stale)
    );
    assert_eq!(
        pg.managed_text_progress_write_batch(&scope, "late", false, now),
        Ok(ManagedTextProgressWriteOutcome::Hidden)
    );
    assert_eq!(
        pg.managed_text_progress_gc(now, 200).unwrap(),
        local.managed_text_progress_gc(now, 200).unwrap()
    );
    assert_eq!(
        pg.managed_text_progress_read(&scope, None, 32),
        Ok(ManagedTextProgressRead::Deleted)
    );
    let changed = ManagedTextProgressTarget {
        created_at_ms: now + 1,
        ..filled.clone()
    };
    assert_eq!(
        pg.managed_text_progress_write_batch(&changed, "changed", false, now + 1),
        Err(ManagedTextError::Conflict)
    );
    fixture.operator_sql(&format!("UPDATE \"{}\".observation_managed_text_progress_block SET digest='corrupt' WHERE scope={} AND control_epoch={}",migration.schema,sql_text(&scope_key(&filled.scope).unwrap()),sql_text(&epoch)));
    assert_eq!(
        pg.managed_text_progress_read(&filled, None, 32),
        Err(ManagedTextProgressReadError::Storage)
    );
}
fn sql_text(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

#[test]
fn a_progress_snapshot_never_releases_after_expiry_or_deletion_wins() {
    let workspace = WorkspaceId::parse("progress-privacy").unwrap();
    let scope = target(&workspace, "privacy", 100);
    let snapshot = || {
        Snapshot::Read(ManagedTextProgressRead::Available(
            ManagedTextProgressPage {
                visibility_generation: 0,
                segment: 0,
                window_start: 0,
                window_end: 4,
                text: "body".into(),
                next_position: 4,
                has_more: false,
                truncated: false,
            },
        ))
    };
    assert_eq!(
        finish_snapshot(&scope, None, snapshot(), 0, 1, 100 + RETENTION_MS, 100, 101),
        Ok(ManagedTextProgressRead::Deleted)
    );
    assert_eq!(
        finish_snapshot(
            &scope,
            Some(ManagedTextProgressCursor {
                visibility_generation: 0,
                segment: 0,
                position: 0
            }),
            snapshot(),
            0,
            1,
            100 + RETENTION_MS,
            100,
            101
        ),
        Err(ManagedTextProgressReadError::Stale)
    );
    assert_eq!(
        finish_snapshot(
            &scope,
            None,
            snapshot(),
            0,
            0,
            100 + RETENTION_MS,
            -1,
            100 + RETENTION_MS
        ),
        Ok(ManagedTextProgressRead::Expired)
    );
}
