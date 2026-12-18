//! Source-owned tests, intentionally not executed in the implementation branch.
use super::*;
use hiroute_domain::ProtectedSecret;
use hiroute_local_storage::LocalStorageSet;
use hiroute_observation::{DigestAuthority, LocalObservationStore};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::test_common as common;

#[test]
#[ignore = "requires explicit owned native PG fixture; run once on integrated main"]
fn interrupted_units_resume_without_duplicate_rows_and_tampering_blocks_replay() {
    let fixture = common::Fixture::load_native();
    let mut config = fixture.config("migrate");
    config.schema = format!(
        "t96_import_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    fixture.operator_sql(&format!(
        "CREATE SCHEMA \"{}\" AUTHORIZATION hiroute_migrate",
        config.schema
    ));
    let runtime = fixture.runtime();
    runtime.block_on(async {
        let pool = PgPool::open(config.clone()).await.unwrap();
        pool.bootstrap_gateway_sync("hiroute_runtime")
            .await
            .unwrap();
        pool.install_tier1_schema().await.unwrap();
        pool.install_observation_query_schema().await.unwrap();
    });
    drop(runtime);
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("source");
    let scratch = temporary.path().join("scratch");
    std::fs::create_dir(&scratch).unwrap();
    drop(LocalStorageSet::open_for_daemon_startup(&root).unwrap());
    hiroute_platform::durable::write_private_new(&root.join("observation-hmac-key"), &[7; 32])
        .unwrap();
    drop(
        LocalObservationStore::open(root.join("observation"), DigestAuthority::new([7; 32]))
            .unwrap(),
    );
    let source =
        OfflineImportSource::open(&root, &scratch, 1_700_000_000_000, &ObservationVerifier)
            .unwrap();
    let key = SnapshotProtectionKey::new(ProtectedSecret::new(vec![9; 32]).unwrap()).unwrap();
    let target = OfflineImportTarget::open(config.clone(), key.clone()).unwrap();
    target.begin(source.manifest()).unwrap();
    let table = &source.manifest().databases[0].tables[0];
    let unit = table_unit(source.manifest().databases[0].role, &table.name);
    // Simulate a visitor delivering a prefix before the table ends in error.
    {
        let mut db = target.runtime.block_on(target.pool.get()).unwrap();
        let tx = target.runtime.block_on(db.transaction()).unwrap();
        target
            .put(
                &tx,
                &source.manifest().source_id,
                &unit,
                0,
                b"uncommitted-prefix",
            )
            .unwrap();
        target.runtime.block_on(tx.rollback()).unwrap();
    }
    let first = target.stage(&source).unwrap();
    assert_eq!(first.state, "staged");
    let second = target.stage(&source).unwrap();
    assert_eq!(first.completed_units, second.completed_units);
    target.map_control(&source).unwrap();
    target.map_content(&source, &[7; 32]).unwrap();
    let reconciled = target.reconcile(&source, false).unwrap();
    assert!(reconciled.ready, "{:?}", reconciled.blockers);
    // A same-count production edit fails comparison; staging itself remains intact.
    let edits=target.runtime.block_on(target.lock.execute(&format!("UPDATE {}.offline_import_mapping SET projection_digest='sha256:damaged' WHERE unit='table:control:plan_heads'",target.quoted_schema()),&[])).unwrap();
    assert_eq!(edits, 1);
    assert!(matches!(
        target.reconcile(&source, true),
        Err(ImportError::Reconciliation)
    ));
    let resumed_id = first.source_id.clone();
    drop(source);
    drop(target);
    let reopened = OfflineImportTarget::open(config.clone(), key.clone()).unwrap();
    let resumed = reopened.resume_source(&root, &scratch).unwrap();
    assert_eq!(resumed.manifest().source_id, resumed_id);
    reopened.stage(&resumed).unwrap();
    let changed=reopened.runtime.block_on(reopened.lock.execute(&format!("UPDATE {}.offline_import_item SET ciphertext=decode('00','hex') WHERE (source_id,unit,ordinal)=(SELECT source_id,unit,ordinal FROM {}.offline_import_item ORDER BY unit,ordinal LIMIT 1)",reopened.quoted_schema(),reopened.quoted_schema()),&[])).unwrap();
    assert_eq!(changed, 1);
    assert!(matches!(
        reopened.stage(&resumed),
        Err(ImportError::Protection)
    ));
    drop(reopened);
    let wrong_key = SnapshotProtectionKey::new(ProtectedSecret::new(vec![8; 32]).unwrap()).unwrap();
    let different = OfflineImportTarget::open(config, wrong_key).unwrap();
    assert!(matches!(
        different.stage(&resumed),
        Err(ImportError::Identity)
    ));
}

#[test]
fn staged_value_mapping_rejects_lossy_text_and_nonfinite_reals() {
    let columns = vec!["value".to_owned()];
    assert!(rows::decode(&columns, br#"[{"type":"text","value":[255]}]"#).is_err());
    let nan = serde_json::to_vec(&vec![
        hiroute_local_storage::offline_import::SqliteValue::RealBits(f64::NAN.to_bits()),
    ])
    .unwrap();
    assert!(rows::decode(&columns, &nan).is_err());
    let blob = rows::decode(&columns, br#"[{"type":"blob","value":[0,255]}]"#).unwrap();
    assert_eq!(blob["value"], "\\x00ff");
}

#[test]
#[ignore = "requires owned native PG fixture; select only on final integrated main"]
fn imports_real_local_pending_reference_and_progress_snapshot_without_replaying_appends() {
    use hiroute_domain::*;
    use hiroute_observation::managed_text::*;
    let fixture = common::Fixture::load_native();
    let mut config = fixture.config("migrate");
    config.schema = format!(
        "t96_pending_progress_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    fixture.operator_sql(&format!(
        "CREATE SCHEMA \"{}\" AUTHORIZATION hiroute_migrate",
        config.schema
    ));
    let runtime = fixture.runtime();
    runtime.block_on(async {
        let pool = PgPool::open(config.clone()).await.unwrap();
        pool.bootstrap_gateway_sync("hiroute_runtime")
            .await
            .unwrap();
        pool.install_tier1_schema().await.unwrap();
        pool.install_observation_query_schema().await.unwrap();
    });
    drop(runtime);
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("source");
    let scratch = temporary.path().join("scratch");
    std::fs::create_dir(&scratch).unwrap();
    let stores = LocalStorageSet::open_for_daemon_startup(&root).unwrap();
    let workspace = WorkspaceId::parse("t96-import-progress").unwrap();
    // Real source admission creates the workspace. The intentionally accepted
    // control Operation remains a separate gate; this test never clears it.
    let desired = common::source("source-native");
    let spec = ChangeSpecV1 {
        schema_version: CHANGE_SPEC_SCHEMA_V1,
        command_id: "compute.connection.apply".into(),
        resource_id: Some(desired.source_id.clone()),
        desired_state: serde_json::json!({"schema":COMPUTE_MANAGEMENT_CHANGE_SCHEMA_V2,"edit":{"action":"rename","display_name":desired.display_name}}),
    };
    let plan =
        TransactionPlanV1::from_compute_management_planner(spec, None, desired, vec![]).unwrap();
    let request = CanonicalDigest::of(plan.spec()).unwrap();
    let accepted = CanonicalDigest::of(plan.control()).unwrap();
    let scope_id = IdempotencyScopeV1::new(
        "interactive-user",
        "ComputeManagementApply",
        "source-admission",
    )
    .unwrap();
    let operation = OperationV1::new(
        OperationId::derive(&workspace, &scope_id, &request),
        workspace.clone(),
        scope_id,
        request,
        accepted,
        RevisionSetV1 {
            target: 0,
            dependencies: Default::default(),
        },
        plan,
    )
    .unwrap();
    stores.control().begin_local_operation(&operation).unwrap();
    let effect = stores
        .control()
        .apply_control(
            &operation.operation_id,
            &workspace,
            0,
            operation.plan.control(),
        )
        .unwrap();
    stores.control().activate_control(&effect).unwrap();
    drop(stores);
    hiroute_platform::durable::write_private_new(&root.join("observation-hmac-key"), &[7; 32])
        .unwrap();
    let local =
        LocalObservationStore::open(root.join("observation"), DigestAuthority::new([7; 32]))
            .unwrap();
    let cutoff = 1_700_000_000_000_i64;
    let scope = ManagedTextScope {
        workspace_id: workspace.clone(),
        task_id: "task".into(),
        run_id: "run".into(),
    };
    let input = ManagedTextInput {
        scope: scope.clone(),
        purpose: ManagedTextPurpose::Result,
        source_event_id: "pending-result".into(),
        source_revision: 1,
        original_created_at_ms: cutoff - 1000,
        import_origin: None,
    };
    let pending = local.managed_text_put(&input, cutoff).unwrap();
    local
        .managed_text_append(&scope, &pending, 0, "published 正文".as_bytes(), cutoff)
        .unwrap();
    let progress = ManagedTextProgressTarget {
        scope: scope.clone(),
        created_at_ms: cutoff - 1000,
    };
    local
        .managed_text_progress_write_batch(&progress, "lost old segment", false, cutoff)
        .unwrap();
    local
        .managed_text_progress_write_batch(&progress, "", true, cutoff)
        .unwrap();
    let block = "x".repeat(PROGRESS_BATCH_BYTES);
    for _ in 0..17 {
        local
            .managed_text_progress_write_batch(&progress, &block, false, cutoff)
            .unwrap();
    }
    let expected = local
        .managed_text_progress_write_batch(&progress, "é🙂tail", false, cutoff)
        .unwrap();
    drop(local);
    let source = OfflineImportSource::open(&root, &scratch, cutoff, &ObservationVerifier).unwrap();
    let target = OfflineImportTarget::open(
        config.clone(),
        SnapshotProtectionKey::new(ProtectedSecret::new(vec![9; 32]).unwrap()).unwrap(),
    )
    .unwrap();
    target.stage(&source).unwrap();
    target.map_control(&source).unwrap();
    target.map_content(&source, &[7; 32]).unwrap();
    let mut db = target.runtime.block_on(target.pool.get()).unwrap();
    let tx = target.runtime.block_on(db.transaction()).unwrap();
    let epoch = target.epoch(&tx, workspace.as_str()).unwrap();
    let key = crate::observation_query::managed_text::scope_key(&scope).unwrap();
    let row=target.runtime.block_on(tx.query_one("SELECT state,deadline_ms,chunk_count FROM observation_managed_text_ref WHERE workspace=$1 AND control_epoch=$2 AND id=$3",&[&workspace.as_str(),&epoch,&pending.opaque_id])).unwrap();
    assert_eq!(row.get::<_, String>(0), "pending");
    assert_eq!(row.get::<_, i64>(1), pending.original_retention_deadline_ms);
    assert_eq!(row.get::<_, i64>(2), 1);
    let bytes:Vec<u8>=target.runtime.block_on(tx.query_one("SELECT body FROM observation_managed_text_chunk WHERE workspace=$1 AND control_epoch=$2 AND ref_id=$3 AND ordinal=0",&[&workspace.as_str(),&epoch,&pending.opaque_id])).unwrap().get(0);
    assert_eq!(bytes, "published 正文".as_bytes());
    let header=target.runtime.block_on(tx.query_one("SELECT segment,head,tail FROM observation_managed_text_progress WHERE workspace=$1 AND control_epoch=$2 AND scope=$3",&[&workspace.as_str(),&epoch,&key])).unwrap();
    let ManagedTextProgressWriteOutcome::Committed {
        segment, head, end, ..
    } = expected
    else {
        panic!("expected committed source progress")
    };
    assert_eq!(header.get::<_, i64>(0) as u64, segment);
    assert_eq!(header.get::<_, i64>(1) as u64, head);
    assert_eq!(header.get::<_, i64>(2) as u64, end);
    assert!(head > 0);
    target
        .reconcile_managed_text(&tx, source.manifest())
        .unwrap();
    target.runtime.block_on(tx.commit()).unwrap();
    drop(source);
    drop(target);
    let target = OfflineImportTarget::open(
        config,
        SnapshotProtectionKey::new(ProtectedSecret::new(vec![9; 32]).unwrap()).unwrap(),
    )
    .unwrap();
    let source = target.resume_source(&root, &scratch).unwrap();
    target.stage(&source).unwrap();
    target.map_control(&source).unwrap();
    target.map_content(&source, &[7; 32]).unwrap();
    let status = target.reconcile(&source, false).unwrap();
    assert!(
        status
            .blockers
            .contains(&"pending_operation_recovery".into())
    );
    assert!(
        !status
            .blockers
            .iter()
            .any(|b| b.contains("managed_text_progress"))
    );
}

#[test]
#[ignore = "requires owned native PG fixture; run only after unified implementation closes"]
fn resumes_an_original_committed_control_activation_without_reapplying_its_effect() {
    exercise_control_recovery(ControlCrash::Committed, false);
}
#[test]
#[ignore = "requires owned native PG fixture; run only after unified implementation closes"]
fn resumes_an_original_accepted_control_from_its_zero_revision_workspace() {
    exercise_control_recovery(ControlCrash::Accepted, false);
}
#[test]
#[ignore = "requires owned native PG fixture; run only after unified implementation closes"]
fn resumes_an_original_staged_control_without_reissuing_its_acceptance() {
    exercise_control_recovery(ControlCrash::Staged, false);
}
#[derive(Clone, Copy, Eq, PartialEq)]
enum ControlCrash {
    Accepted,
    Staged,
    Committed,
    RollbackStaged,
    RollbackCommitted,
    AttentionCommitted,
}
fn exercise_control_recovery(crash: ControlCrash, draft: bool) {
    use hiroute_domain::*;
    let fixture = common::Fixture::load_native();
    let mut config = fixture.config("migrate");
    config.schema = format!(
        "t96_control_recovery_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    fixture.operator_sql(&format!(
        "CREATE SCHEMA \"{}\" AUTHORIZATION hiroute_migrate",
        config.schema
    ));
    let runtime = fixture.runtime();
    runtime.block_on(async {
        let pool = PgPool::open(config.clone()).await.unwrap();
        pool.bootstrap_gateway_sync("hiroute_runtime")
            .await
            .unwrap();
        pool.install_tier1_schema().await.unwrap();
        pool.install_observation_query_schema().await.unwrap();
    });
    drop(runtime);
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("source");
    let scratch = temporary.path().join("scratch");
    std::fs::create_dir(&scratch).unwrap();
    let stores = LocalStorageSet::open_for_daemon_startup(&root).unwrap();
    let workspace = WorkspaceId::parse("t96-control-recovery").unwrap();
    let desired = common::source("native-control-source");
    let spec = ChangeSpecV1 {
        schema_version: CHANGE_SPEC_SCHEMA_V1,
        command_id: "compute.connection.apply".into(),
        resource_id: Some(desired.source_id.clone()),
        desired_state: serde_json::json!({"schema":COMPUTE_MANAGEMENT_CHANGE_SCHEMA_V2,"edit":{"action":"rename","display_name":desired.display_name}}),
    };
    let plan = if draft {
        draft_recovery_plan(&workspace)
    } else {
        TransactionPlanV1::from_compute_management_planner(spec, None, desired.clone(), vec![])
            .unwrap()
    };
    let request = CanonicalDigest::of(plan.spec()).unwrap();
    let accepted = CanonicalDigest::of(plan.control()).unwrap();
    let scope = IdempotencyScopeV1::new(
        "interactive-user",
        "ComputeManagementApply",
        "original-control-acceptance",
    )
    .unwrap();
    let mut original = OperationV1::new(
        OperationId::derive(&workspace, &scope, &request),
        workspace.clone(),
        scope,
        request,
        accepted,
        RevisionSetV1 {
            target: 0,
            dependencies: Default::default(),
        },
        plan,
    )
    .unwrap();
    stores.control().begin_local_operation(&original).unwrap();
    let mut control = None;
    if crash != ControlCrash::Accepted {
        for kind in OperationStepKind::ALL {
            original.transition(kind.state()).unwrap();
            let step = original.step_mut(kind);
            step.status = OperationStepStatus::Started;
            step.attempts += 1;
            stores.control().save_operation(&mut original).unwrap();
            if kind == OperationStepKind::MaterializeSources {
                let effect = stores
                    .control()
                    .apply_control(
                        &original.operation_id,
                        &workspace,
                        0,
                        original.plan.control(),
                    )
                    .unwrap();
                original.step_mut(kind).effects.push(effect.clone());
                stores.control().save_operation(&mut original).unwrap();
                control = Some(effect);
                if matches!(crash, ControlCrash::Staged | ControlCrash::RollbackStaged) {
                    break;
                }
            }
            if kind == OperationStepKind::Activate {
                stores
                    .control()
                    .activate_control(control.as_ref().unwrap())
                    .unwrap();
                break;
            }
            original.step_mut(kind).status = OperationStepStatus::Applied;
            stores.control().save_operation(&mut original).unwrap();
        }
    }
    let rollback = matches!(
        crash,
        ControlCrash::RollbackStaged
            | ControlCrash::RollbackCommitted
            | ControlCrash::AttentionCommitted
    );
    if rollback {
        assert!(draft);
        original.transition(OperationState::RollingBack).unwrap();
        stores.control().save_operation(&mut original).unwrap();
        assert_eq!(
            stores
                .control()
                .compensate_control(control.as_ref().unwrap())
                .unwrap(),
            CompensationOutcome::Compensated
        );
        for step in &mut original.steps {
            step.status = OperationStepStatus::Compensated;
            step.terminal_result = Some("compensated".into());
        }
        stores.control().save_operation(&mut original).unwrap();
        if crash == ControlCrash::AttentionCommitted {
            original.transition(OperationState::NeedsAttention).unwrap();
            stores.control().save_operation(&mut original).unwrap();
        }
    }
    assert_eq!(
        original.state,
        match crash {
            ControlCrash::Accepted => OperationState::Accepted,
            ControlCrash::Staged => OperationState::MaterializingSources,
            ControlCrash::Committed => OperationState::Activating,
            ControlCrash::RollbackStaged | ControlCrash::RollbackCommitted =>
                OperationState::RollingBack,
            ControlCrash::AttentionCommitted => OperationState::NeedsAttention,
        }
    );
    let original_id = original.operation_id.to_string();
    let original_generation = original.generation;
    let source_revisions = stores.control().current_revisions(&workspace).unwrap();
    drop(stores);
    hiroute_platform::durable::write_private_new(&root.join("observation-hmac-key"), &[7; 32])
        .unwrap();
    drop(
        LocalObservationStore::open(root.join("observation"), DigestAuthority::new([7; 32]))
            .unwrap(),
    );
    let source =
        OfflineImportSource::open(&root, &scratch, 1_700_000_000_000, &ObservationVerifier)
            .unwrap();
    let key = SnapshotProtectionKey::new(ProtectedSecret::new(vec![9; 32]).unwrap()).unwrap();
    let target = OfflineImportTarget::open(config.clone(), key.clone()).unwrap();
    target.stage(&source).unwrap();
    target.map_control(&source).unwrap();
    target.map_content(&source, &[7; 32]).unwrap();
    assert!(
        target
            .reconcile(&source, false)
            .unwrap()
            .blockers
            .contains(&"pending_operation_recovery".into())
    );
    if rollback {
        // The durable compensated marker alone cannot close the Operation when
        // the actual restored workspace state disagrees with its before witness.
        let mut db = target.runtime.block_on(target.pool.get()).unwrap();
        let tx = target.runtime.block_on(db.transaction()).unwrap();
        let digest = CanonicalDigest::of(&serde_json::json!({})).unwrap();
        target.runtime.block_on(tx.execute(&format!("INSERT INTO \"{}\".workspace_state(workspace_id,desired_json,target_revision,desired_digest,owner_operation_id) VALUES($1,'{{}}',$2,$3,$4)", config.schema), &[&workspace.as_str(), &(source_revisions.target as i64), &digest.as_str(), &original_id])).unwrap();
        assert!(
            target
                .runtime
                .block_on(crate::repository::import_recovery::resume_original_control(
                    &tx,
                    &config.schema,
                    &original_id
                ))
                .is_err()
        );
        target.runtime.block_on(tx.rollback()).unwrap();
    }
    target
        .resume_original_control(&source, std::slice::from_ref(&original_id))
        .unwrap();
    target
        .resume_original_control(&source, std::slice::from_ref(&original_id))
        .unwrap();
    let mut db = target.runtime.block_on(target.pool.get()).unwrap();
    let tx = target.runtime.block_on(db.transaction()).unwrap();
    let recovered = target
        .runtime
        .block_on(crate::repository::load_imported_operation_in(
            &tx,
            &config.schema,
            &original_id,
        ))
        .unwrap();
    assert_eq!(recovered.operation_id, original.operation_id);
    assert_eq!(recovered.idempotency, original.idempotency);
    assert_eq!(recovered.expected_revisions, original.expected_revisions);
    assert_eq!(recovered.plan.control(), original.plan.control());
    assert_eq!(recovered.generation, original_generation + 1);
    assert_eq!(
        recovered.state,
        if rollback {
            OperationState::RolledBack
        } else {
            OperationState::Succeeded
        }
    );
    assert!(recovered.steps.iter().all(|step| step.status
        == if rollback {
            OperationStepStatus::Compensated
        } else {
            OperationStepStatus::Applied
        }));
    let row=target.runtime.block_on(tx.query_one(&format!("SELECT h.revision,(SELECT count(*) FROM \"{s}\".control_effects WHERE operation_id=$2),(SELECT count(*) FROM \"{s}\".writer_claim WHERE operation_id=$2) FROM \"{s}\".workspace_revision_heads h WHERE workspace_id=$1",s=config.schema),&[&workspace.as_str(),&original_id])).unwrap();
    assert_eq!(
        source_revisions.target,
        match crash {
            ControlCrash::Committed => 1,
            ControlCrash::RollbackCommitted | ControlCrash::AttentionCommitted => 2,
            _ => 0,
        }
    );
    assert_eq!(
        row.get::<_, i64>(0) as u64,
        if rollback {
            source_revisions.target
        } else {
            original.expected_revisions.target + 1
        }
    );
    assert_eq!(row.get::<_, i64>(1), 1);
    assert_eq!(row.get::<_, i64>(2), 0);
    if draft {
        let desired = recovered.plan.plan_draft_change().unwrap().unwrap();
        if rollback {
            assert!(target.runtime.block_on(tx.query_opt(&format!("SELECT 1 FROM \"{}\".plan_drafts WHERE workspace_id=$1 AND draft_id=$2",config.schema), &[&workspace.as_str(), &desired.draft_id])).unwrap().is_none());
        } else {
            let saved=target.runtime.block_on(tx.query_one(&format!("SELECT draft_json FROM \"{}\".plan_drafts WHERE workspace_id=$1 AND draft_id=$2",config.schema),&[&workspace.as_str(),&desired.draft_id])).unwrap().get::<_,String>(0);
            let PlanDraftActionV1::Save { draft } = desired.action else {
                panic!("expected draft save")
            };
            assert_eq!(serde_json::from_str::<PlanDraftV1>(&saved).unwrap(), *draft);
        }
    }
    target.runtime.block_on(tx.commit()).unwrap();
    drop(source);
    drop(target);
    let target = OfflineImportTarget::open(config, key).unwrap();
    let source = target.resume_source(&root, &scratch).unwrap();
    target
        .resume_original_control(&source, &[original_id])
        .unwrap();
    assert!(target.reconcile(&source, false).unwrap().ready);
}

#[test]
#[ignore = "requires owned native PG fixture; run only after unified implementation closes"]
fn resumes_a_pending_current_draft_with_its_original_cas_and_no_publication_authority() {
    exercise_control_recovery(ControlCrash::Accepted, true);
    exercise_control_recovery(ControlCrash::Committed, true);
}

#[test]
#[ignore = "requires owned native PG fixture; run only after unified implementation closes"]
fn closes_only_a_draft_rollback_with_actual_original_compensation() {
    exercise_control_recovery(ControlCrash::RollbackStaged, true);
    exercise_control_recovery(ControlCrash::RollbackCommitted, true);
    exercise_control_recovery(ControlCrash::AttentionCommitted, true);
}
fn draft_recovery_plan(
    workspace: &hiroute_domain::WorkspaceId,
) -> hiroute_domain::TransactionPlanV1 {
    use hiroute_domain::*;
    let draft:PlanDraftV1=serde_json::from_value(serde_json::json!({
        "schema":PLAN_DRAFT_SCHEMA_V1,"workspace_id":workspace,"draft_id":"draft/recovery","revision":1,
        "editor":{"schema":PLAN_EDITOR_SCHEMA_V2,"display_name":"","purpose":"","mode":"fixed_model","candidates":[],"smart":{"economy":[],"primary":[],"judgment":JudgmentSettingsV1::default(),"reselect_on_user_message":false,"classifier":{"kind":"local_rules"},"complex_keywords":[]},"free":{"candidates":[],"primary":[],"primary_fallback":false},"delegation_enabled":false,"requirements":{},"limits":{"maximum_attempts":6,"request_timeout_ms":60000,"attempt_timeout_ms":30000}}
    })).unwrap();
    let change = PlanDraftChangeV1 {
        schema: PLAN_DRAFT_CHANGE_SCHEMA_V1.into(),
        workspace_id: workspace.clone(),
        draft_id: draft.draft_id.clone(),
        expected_revision: None,
        action: PlanDraftActionV1::Save {
            draft: Box::new(draft),
        },
    };
    TransactionPlanV1::from_plan_draft_planner(ChangeSpecV1 {
        schema_version: CHANGE_SPEC_SCHEMA_V1,
        command_id: "routing.apply".into(),
        resource_id: Some(format!("plan-draft/{}", change.draft_id)),
        desired_state: serde_json::to_value(change).unwrap(),
    })
    .unwrap()
}
