//! Source admission and replay through the explicit offline entry point.
use super::*;
use crate::LocalStorageSet;
use hiroute_observation::{DigestAuthority, LocalObservationStore};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

const CUTOFF_MS: i64 = 1_700_000_000_000;
const OBSERVATION_KEY: [u8; 32] = [7; 32];

fn stopped_source(root: &Path) {
    let stores = LocalStorageSet::open_for_daemon_startup(root).unwrap();
    hiroute_platform::durable::write_private_new(
        &root.join("observation-hmac-key"),
        &OBSERVATION_KEY,
    )
    .unwrap();
    let observations = LocalObservationStore::open(
        root.join("observation"),
        DigestAuthority::new(OBSERVATION_KEY),
    )
    .unwrap();
    drop(observations);
    drop(stores);
}

fn source_bytes(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn visit(root: &Path, current: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(current).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                visit(root, &entry.path(), files);
            } else {
                assert!(entry.file_type().unwrap().is_file());
                files.insert(
                    entry.path().strip_prefix(root).unwrap().to_owned(),
                    fs::read(entry.path()).unwrap(),
                );
            }
        }
    }
    let mut files = BTreeMap::new();
    visit(root, root, &mut files);
    files
}

#[test]
fn observation_owner_rejection_aborts_source_admission_without_mutating_source() {
    struct RejectSnapshot;
    impl ObservationImportVerifier for RejectSnapshot {
        fn validate_snapshot(
            &self,
            _: &ObservationImportConnection,
        ) -> Result<(), LocalStorageError> {
            Err(LocalStorageError::UpgradeSourceUnsupported)
        }
        fn content_accumulator(&self, _: [u8; 32], _: &str) -> Box<dyn ObservationImportDigest> {
            panic!("rejected snapshots must not expose body inventory")
        }
        fn chunk_bytes(&self) -> usize {
            panic!("rejected snapshots must not expose body inventory")
        }
    }
    let temporary = crate::test_tempdir().unwrap();
    let root = temporary.path().join("storage");
    let scratch = temporary.path().join("scratch");
    crate::test_create_dir_all(&scratch).unwrap();
    stopped_source(&root);
    let before = source_bytes(&root);
    assert!(matches!(
        OfflineImportSource::open(&root, &scratch, CUTOFF_MS, &RejectSnapshot),
        Err(LocalStorageError::UpgradeSourceUnsupported)
    ));
    assert_eq!(source_bytes(&root), before);
    assert_eq!(fs::read_dir(&scratch).unwrap().count(), 0);
}

#[test]
fn offline_import_rejects_a_live_store_owner_and_preserves_source() {
    let temporary = crate::test_tempdir().unwrap();
    let root = temporary.path().join("storage");
    let scratch = temporary.path().join("scratch");
    crate::test_create_dir_all(&scratch).unwrap();
    stopped_source(&root);
    let owner = LocalStorageSet::open_for_daemon_startup(&root).unwrap();
    let before = source_bytes(&root);

    assert!(
        OfflineImportSource::open(
            &root,
            &scratch,
            CUTOFF_MS,
            &verification::ObservationVerifier
        )
        .is_err()
    );
    assert_eq!(source_bytes(&root), before);

    drop(owner);
    assert!(
        OfflineImportSource::open(
            &root,
            &scratch,
            CUTOFF_MS,
            &verification::ObservationVerifier
        )
        .is_ok()
    );
}

#[test]
fn delegation_inventory_uses_its_real_runtime_database_without_opening_a_writer() {
    let temporary = crate::test_tempdir().unwrap();
    let root = temporary.path().join("storage");
    let scratch = temporary.path().join("scratch");
    crate::test_create_dir_all(&scratch).unwrap();
    stopped_source(&root);
    let source = OfflineImportSource::open(
        &root,
        &scratch,
        CUTOFF_MS,
        &verification::ObservationVerifier,
    )
    .unwrap();
    for table in ["delegation_tasks", "delegation_runs"] {
        assert!(
            source
                .manifest()
                .evidence
                .pending_work
                .iter()
                .any(|entry| entry.database == "runtime"
                    && entry.table == table
                    && entry.row_count == 0)
        );
        assert!(
            !source
                .manifest()
                .evidence
                .pending_work
                .iter()
                .any(|entry| entry.database == "control" && entry.table == table)
        );
        let mut rows = 0;
        source
            .read_table(DatabaseRole::Runtime, table, |_, _, _| {
                rows += 1;
                Ok(())
            })
            .unwrap();
        assert_eq!(rows, 0);
    }
}

#[test]
fn offline_import_replays_after_an_interrupted_consumer_with_the_same_identity() {
    let temporary = crate::test_tempdir().unwrap();
    let root = temporary.path().join("storage");
    let scratch = temporary.path().join("scratch");
    crate::test_create_dir_all(&scratch).unwrap();
    stopped_source(&root);
    let before = source_bytes(&root);
    let source = OfflineImportSource::open(
        &root,
        &scratch,
        CUTOFF_MS,
        &verification::ObservationVerifier,
    )
    .unwrap();
    let source_id = source.manifest().source_id.clone();
    assert!(crate::migrations::acquire_startup_lock(&root).is_err());
    let mut delivered = 0;

    let interrupted = source.read_table(DatabaseRole::Control, "storage_meta", |_, _, _| {
        delivered += 1;
        Err(LocalStorageError::InvalidData)
    });
    assert!(interrupted.is_err());
    assert_eq!(delivered, 1);

    let mut first_rows = Vec::new();
    source
        .read_table(
            DatabaseRole::Control,
            "storage_meta",
            |columns, index, row| {
                first_rows.push((columns.to_vec(), index, row.to_vec()));
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(first_rows.len(), 1);
    drop(source);

    assert!(
        OfflineImportSource::resume(
            &root,
            &scratch,
            CUTOFF_MS,
            "stale-source-id",
            &verification::ObservationVerifier
        )
        .is_err()
    );
    let retried = OfflineImportSource::resume(
        &root,
        &scratch,
        CUTOFF_MS,
        &source_id,
        &verification::ObservationVerifier,
    )
    .unwrap();
    assert_eq!(retried.manifest().source_id, source_id);
    let mut retried_rows = Vec::new();
    retried
        .read_table(
            DatabaseRole::Control,
            "storage_meta",
            |columns, index, row| {
                retried_rows.push((columns.to_vec(), index, row.to_vec()));
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(retried_rows, first_rows);
    drop(retried);
    assert_eq!(source_bytes(&root), before);
}

#[test]
fn offline_import_includes_committed_wal_rows_without_touching_source_sidecars() {
    let temporary = crate::test_tempdir().unwrap();
    let root = temporary.path().join("storage");
    let scratch = temporary.path().join("scratch");
    crate::test_create_dir_all(&scratch).unwrap();
    stopped_source(&root);
    let previous_source = OfflineImportSource::open(
        &root,
        &scratch,
        CUTOFF_MS,
        &verification::ObservationVerifier,
    )
    .unwrap();
    let previous_id = previous_source.manifest().source_id.clone();
    drop(previous_source);
    // Keep this idle connection open solely to retain committed WAL bytes. The
    // product writer is stopped before the importer acquires startup.lock.
    let observation = root.join("observation/activity.db");
    let retained_wal = rusqlite::Connection::open(&observation).unwrap();
    retained_wal
        .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    retained_wal
        .execute(
            "INSERT INTO observation_meta(key,value) VALUES('offline_wal_probe','committed')",
            [],
        )
        .unwrap();
    assert!(
        fs::metadata(root.join("observation/activity.db-wal"))
            .unwrap()
            .len()
            > 0
    );
    let before = source_bytes(&root);
    let source = OfflineImportSource::open(
        &root,
        &scratch,
        CUTOFF_MS,
        &verification::ObservationVerifier,
    )
    .unwrap();
    assert_ne!(source.manifest().source_id, previous_id);
    let mut found = false;
    source
        .read_table(
            DatabaseRole::Observation,
            "observation_meta",
            |columns, _, row| {
                let key = columns.iter().position(|name| name == "key").unwrap();
                let value = columns.iter().position(|name| name == "value").unwrap();
                if row[key] == SqliteValue::Text(b"offline_wal_probe".to_vec()) {
                    assert_eq!(row[value], SqliteValue::Text(b"committed".to_vec()));
                    found = true;
                }
                Ok(())
            },
        )
        .unwrap();
    assert!(found);
    drop(source);
    assert_eq!(source_bytes(&root), before);
    drop(retained_wal);
}

#[test]
fn offline_import_rejects_missing_or_corrupt_stores_without_initializing_them() {
    for missing in [false, true] {
        let temporary = crate::test_tempdir().unwrap();
        let root = temporary.path().join("storage");
        let scratch = temporary.path().join("scratch");
        crate::test_create_dir_all(&scratch).unwrap();
        stopped_source(&root);
        if missing {
            fs::rename(root.join("live/runtime.db"), root.join("runtime-kept.db")).unwrap();
        } else {
            fs::write(root.join("live/control.db"), b"retained corrupt database").unwrap();
        }
        let before = source_bytes(&root);

        assert!(
            OfflineImportSource::open(
                &root,
                &scratch,
                CUTOFF_MS,
                &verification::ObservationVerifier
            )
            .is_err()
        );
        assert_eq!(source_bytes(&root), before);
    }
}

#[test]
fn offline_import_rejects_unsupported_schema_and_unavailable_authority() {
    for invalid_key in [false, true] {
        let temporary = crate::test_tempdir().unwrap();
        let root = temporary.path().join("storage");
        let scratch = temporary.path().join("scratch");
        crate::test_create_dir_all(&scratch).unwrap();
        stopped_source(&root);
        if invalid_key {
            fs::write(root.join("observation-hmac-key"), b"incomplete key").unwrap();
        } else {
            rusqlite::Connection::open(root.join("live/control.db"))
                .unwrap()
                .pragma_update(
                    None,
                    "user_version",
                    crate::migrations::LATEST_SCHEMA_VERSION + 1,
                )
                .unwrap();
        }
        let before = source_bytes(&root);

        assert!(
            OfflineImportSource::open(
                &root,
                &scratch,
                CUTOFF_MS,
                &verification::ObservationVerifier
            )
            .is_err()
        );
        assert_eq!(source_bytes(&root), before);
    }
}

#[test]
fn refuses_scratch_under_source_and_never_creates_a_missing_writer_lock() {
    let temporary = crate::test_tempdir().unwrap();
    let root = temporary.path().join("storage");
    stopped_source(&root);
    let before = source_bytes(&root);
    assert!(
        OfflineImportSource::open(
            &root,
            &root.join("live"),
            CUTOFF_MS,
            &verification::ObservationVerifier
        )
        .is_err()
    );
    assert_eq!(source_bytes(&root), before);
    fs::remove_file(root.join("startup.lock")).unwrap();
    assert!(
        OfflineImportSource::open(
            &root,
            temporary.path(),
            CUTOFF_MS,
            &verification::ObservationVerifier
        )
        .is_err()
    );
    assert!(!root.join("startup.lock").exists());
}

#[test]
fn refuses_unrecovered_rollback_journal_without_mutating_it() {
    let temporary = crate::test_tempdir().unwrap();
    let root = temporary.path().join("storage");
    stopped_source(&root);
    hiroute_platform::durable::write_private_new(
        &root.join("live/control.db-journal"),
        b"retained",
    )
    .unwrap();
    let before = source_bytes(&root);
    assert!(
        OfflineImportSource::open(
            &root,
            temporary.path(),
            CUTOFF_MS,
            &verification::ObservationVerifier
        )
        .is_err()
    );
    assert_eq!(source_bytes(&root), before);
}

#[test]
fn offline_import_preserves_publication_heads_live_body_and_prior_deletion_on_resume() {
    use hiroute_domain::{
        AliasRegistryV1, GatewayPublicationRevision, GatewayPublicationV1, PublicationRecordV1,
        PublicationRepositoryPort, WorkspaceId,
    };
    use hiroute_observation::managed_text::{
        ManagedTextInput, ManagedTextPurpose, ManagedTextScope,
    };
    use sha2::{Digest, Sha256};

    let temporary = crate::test_tempdir().unwrap();
    let root = temporary.path().join("storage");
    let scratch = temporary.path().join("scratch");
    crate::test_create_dir_all(&scratch).unwrap();
    stopped_source(&root);
    let stores = LocalStorageSet::open_for_daemon_startup(&root).unwrap();
    let workspace = WorkspaceId::default();
    let definition = hiroute_domain::KeyBudgetDefinitionV1 {
        budget_id: "budget/import".into(),
        revision: 1,
        display_name: "Retained account".into(),
        policy: hiroute_domain::KeyBudgetPolicyV1 {
            currency: "USD".into(),
            amount_micros: 100,
            renewal: None,
        },
    };
    stores.control().with_connection(|db| {
        db.execute(
            "INSERT INTO compute_key_budgets(workspace_id,budget_id,revision,definition_json,
                balance_micros,spent_micros,lifetime_spent_micros,budget_epoch)
             VALUES(?1,?2,1,?3,58,42,42,1)",
            rusqlite::params![
                workspace.as_str(),
                definition.budget_id,
                serde_json::to_string(&definition).unwrap()
            ],
        )
        .unwrap();
    });
    let mut records = Vec::new();
    for revision in 1..=2 {
        let publication = GatewayPublicationV1::new(
            workspace.clone(),
            GatewayPublicationRevision::new(revision).unwrap(),
            AliasRegistryV1::default(),
            Vec::new(),
        )
        .unwrap();
        let record =
            PublicationRecordV1::from_publication(workspace.clone(), &publication).unwrap();
        stores
            .control()
            .prepare_publication(
                &record,
                records
                    .last()
                    .map(|prior: &PublicationRecordV1| prior.publication_revision),
            )
            .unwrap();
        stores
            .control()
            .mark_publication_active(&workspace, record.publication_revision, &record.digest)
            .unwrap();
        records.push(record);
    }
    let observation = LocalObservationStore::open(
        root.join("observation"),
        DigestAuthority::new(OBSERVATION_KEY),
    )
    .unwrap();
    let scope = ManagedTextScope {
        workspace_id: workspace,
        task_id: "offline-task".into(),
        run_id: "offline-run".into(),
    };
    let mut references = Vec::new();
    for (event, created, body) in [
        (
            "old-result",
            CUTOFF_MS - 1_000,
            b"superseded result".as_slice(),
        ),
        (
            "live-result",
            CUTOFF_MS - 100,
            b"retained live result".as_slice(),
        ),
    ] {
        let input = ManagedTextInput {
            scope: scope.clone(),
            purpose: ManagedTextPurpose::Result,
            source_event_id: event.into(),
            source_revision: 1,
            original_created_at_ms: created,
            import_origin: None,
        };
        let reference = observation.managed_text_put(&input, CUTOFF_MS).unwrap();
        observation
            .managed_text_append(&scope, &reference, 0, body, CUTOFF_MS)
            .unwrap();
        references.push(
            observation
                .managed_text_finish(&scope, &reference, 1, CUTOFF_MS)
                .unwrap(),
        );
    }
    let through_ms = CUTOFF_MS - 500;
    let deletion = observation
        .managed_text_delete_preview(&scope, through_ms, CUTOFF_MS)
        .unwrap();
    assert_eq!(deletion.reference_count, 1);
    let deletion = observation.managed_text_delete_apply(&deletion).unwrap();
    drop(observation);
    drop(stores);

    let before = source_bytes(&root);
    let source = OfflineImportSource::open(
        &root,
        &scratch,
        CUTOFF_MS,
        &verification::ObservationVerifier,
    )
    .unwrap();
    let source_id = source.manifest().source_id.clone();
    let head = &source.manifest().evidence.publication_heads[0];
    let balance = &source.manifest().evidence.budget_balances[0];
    assert_eq!(balance.currency, "USD");
    assert_eq!(
        (
            balance.balance_micros,
            balance.spent_micros,
            balance.budget_epoch
        ),
        (58, 42, 1)
    );
    assert_eq!(source.manifest().evidence.publication_count, 2);
    assert_eq!(
        head.active_digest.as_deref(),
        Some(records[1].digest.as_str())
    );
    assert_eq!(head.lkg_digest.as_deref(), Some(records[0].digest.as_str()));
    assert!(
        source
            .manifest()
            .evidence
            .pending_work
            .iter()
            .any(|table| table.table == "managed_text_delete_jobs" && table.row_count == 1)
    );
    let mut scope_rows = 0;
    source
        .read_table(
            DatabaseRole::Observation,
            "managed_text_scopes",
            |columns, _, row| {
                scope_rows += 1;
                let generation = columns
                    .iter()
                    .position(|name| name == "generation")
                    .unwrap();
                let cutoff = columns
                    .iter()
                    .position(|name| name == "deleted_through_ms")
                    .unwrap();
                assert_eq!(
                    row[generation],
                    SqliteValue::Integer(deletion.visibility_generation as i64)
                );
                assert_eq!(row[cutoff], SqliteValue::Integer(through_ms));
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(scope_rows, 1);
    let mut states = BTreeMap::new();
    source
        .read_table(
            DatabaseRole::Observation,
            "managed_text_refs",
            |columns, _, row| {
                let id = columns.iter().position(|name| name == "id").unwrap();
                let state = columns.iter().position(|name| name == "state").unwrap();
                if let SqliteValue::Text(id) = &row[id] {
                    states.insert(id.clone(), row[state].clone());
                }
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(
        states[references[0].opaque_id.as_bytes()],
        SqliteValue::Text(b"deleted".to_vec())
    );
    assert_eq!(
        states[references[1].opaque_id.as_bytes()],
        SqliteValue::Text(b"complete".to_vec())
    );
    let body_path = format!(
        "observation/conversation-content/blobs/managed-{:x}-0",
        Sha256::digest(references[1].opaque_id.as_bytes()),
    );
    let mut payload = Vec::new();
    source.read_asset(&body_path, &mut payload).unwrap();
    assert_eq!(payload, b"retained live result");
    drop(source);
    assert_eq!(source_bytes(&root), before);

    fs::write(root.join(&body_path), b"tampered live result").unwrap();
    let broken = source_bytes(&root);
    assert!(
        OfflineImportSource::open(
            &root,
            &scratch,
            CUTOFF_MS,
            &verification::ObservationVerifier
        )
        .is_err()
    );
    assert_eq!(source_bytes(&root), broken);
    fs::write(root.join(&body_path), b"retained live result").unwrap();
    let resumed = OfflineImportSource::open(
        &root,
        &scratch,
        CUTOFF_MS,
        &verification::ObservationVerifier,
    )
    .unwrap();
    assert_eq!(resumed.manifest().source_id, source_id);
    assert_eq!(source_bytes(&root), before);
}
