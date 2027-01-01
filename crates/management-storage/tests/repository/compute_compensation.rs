use super::*;
use hiroute_management_storage::{
    provider_secrets::PgProviderSecrets,
    snapshot::{PgGatewaySnapshots, SnapshotProtectionKey},
};
use std::collections::BTreeMap;

fn plan(
    before: Option<&ComputeManagementSourceV2>,
    desired: ComputeManagementSourceV2,
    effects: Vec<SecretMutationV1>,
) -> TransactionPlanV1 {
    let spec = ChangeSpecV1 {
        schema_version: CHANGE_SPEC_SCHEMA_V1,
        command_id: "compute.connection.apply".into(),
        resource_id: Some(desired.source_id.clone()),
        desired_state: json!({"schema": COMPUTE_MANAGEMENT_CHANGE_SCHEMA_V2}),
    };
    TransactionPlanV1::from_compute_management_planner(spec, before, desired, effects).unwrap()
}

fn reference(source: &ComputeManagementSourceV2, key: &str, generation: u64) -> CredentialRefV1 {
    CredentialRefV1::new(
        key,
        format!("source/{}", source.source_id),
        "hirouted",
        "provider-auth",
        source.native_destinations().unwrap(),
        generation,
    )
    .unwrap()
}

fn enter(repository: &PgControlRepository, operation: &mut OperationV1, kind: OperationStepKind) {
    operation.transition(kind.state()).unwrap();
    operation.step_mut(kind).status = OperationStepStatus::Started;
    operation.step_mut(kind).attempts += 1;
    repository.save_operation(operation).unwrap();
}

fn record(
    repository: &PgControlRepository,
    operation: &mut OperationV1,
    kind: OperationStepKind,
    effect: Option<OwnedEffectV1>,
) {
    let step = operation.step_mut(kind);
    step.effects.extend(effect);
    step.status = OperationStepStatus::Applied;
    repository.save_operation(operation).unwrap();
}

fn open_secret_step(repository: &PgControlRepository, operation: &mut OperationV1) {
    let authorization = authorize(repository, operation, operation.operation_id.as_str());
    assert!(matches!(
        repository
            .begin_operation(operation, &authorization)
            .unwrap(),
        BeginOperationOutcome::Created
    ));
    enter(repository, operation, OperationStepKind::Prepare);
    record(repository, operation, OperationStepKind::Prepare, None);
    enter(repository, operation, OperationStepKind::ApplySecrets);
}

fn stage_control(repository: &PgControlRepository, operation: &mut OperationV1) -> OwnedEffectV1 {
    enter(repository, operation, OperationStepKind::MaterializeSources);
    let effect = repository
        .apply_control(
            &operation.operation_id,
            &operation.workspace_id,
            operation.expected_revisions.target,
            operation.plan.control(),
        )
        .unwrap();
    record(
        repository,
        operation,
        OperationStepKind::MaterializeSources,
        Some(effect.clone()),
    );
    effect
}

fn enter_activation(repository: &PgControlRepository, operation: &mut OperationV1) {
    for kind in [
        OperationStepKind::CompilePublication,
        OperationStepKind::ApplyAgentArtifacts,
    ] {
        enter(repository, operation, kind);
        record(repository, operation, kind, None);
    }
    enter(repository, operation, OperationStepKind::Activate);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cut {
    BeforeSecretStage,
    BeforeControlStage,
    AfterControlStage,
    AfterSecretActivation,
    AfterControlActivation,
}

#[test]
#[ignore = "requires an exclusive owned PostgreSQL fixture"]
fn real_pg_native_rotation_compensation_converges_source_and_preserves_budget() {
    let fixture = Fixture::load();
    fixture.bootstrap();
    fixture.runtime().block_on(async {
        PgPool::open(fixture.config("migrate"))
            .await
            .unwrap()
            .bootstrap_gateway_sync("hiroute_runtime")
            .await
            .unwrap();
    });
    for cut in [
        Cut::BeforeSecretStage,
        Cut::BeforeControlStage,
        Cut::AfterControlStage,
        Cut::AfterSecretActivation,
        Cut::AfterControlActivation,
    ] {
        exercise_rollback(&fixture, cut);
    }
}

fn exercise_rollback(fixture: &Fixture, cut: Cut) {
    let workspace = common::workspace();
    let repository = fixture.repository(workspace.clone());
    let protection =
        SnapshotProtectionKey::new(ProtectedSecret::new(vec![48; 32]).unwrap()).unwrap();
    let secrets = PgProviderSecrets::open(repository.clone(), protection.clone()).unwrap();
    let original = ProtectedSecret::new(b"synthetic-original-provider-key".to_vec()).unwrap();
    let replacement = ProtectedSecret::new(b"synthetic-replacement-provider-key".to_vec()).unwrap();
    let fingerprint = secrets.fingerprint(&original).unwrap();
    let replacement_fingerprint = secrets.fingerprint(&replacement).unwrap();
    let mut saved = source("saved-native-rollback");
    let key = managed_key_id(&saved.source_id, &saved.last_candidate_ref).unwrap();
    saved.authentication = GatewayAuthenticationSemanticsV1::Bearer;
    saved.credentials = vec![ComputeManagedCredentialV2 {
        key_id: key.clone(),
        credential: reference(&saved, &key, 1),
        fingerprint: fingerprint.clone(),
        ordinal: 0,
        enabled: true,
    }];
    let initial = SecretMutationV1::upsert(
        reference(&saved, &key, 0),
        0,
        "slot/initial",
        Some(fingerprint.clone()),
    )
    .unwrap();
    let create = plan(None, saved.clone(), vec![initial.clone()]);
    let suffix = CanonicalDigest::of(&(
        "hiroute.key-budget/v1",
        &saved.source_id,
        &key,
        &create.spec().desired_state,
    ))
    .unwrap();
    let budget = KeyBudgetDefinitionV1 {
        budget_id: format!("budget/{}", &suffix.as_str()[7..39]),
        revision: 1,
        display_name: "Saved budget".into(),
        policy: KeyBudgetPolicyV1 {
            currency: "USD".into(),
            amount_micros: 100,
            renewal: None,
        },
    };
    let bindings = BTreeMap::from([(key.clone(), budget.budget_id.clone())]);
    let create = create
        .with_key_budgets(
            vec![KeyBudgetEditV1 {
                key: KeyBudgetSelectorV1::Input {
                    candidate_ref: saved.last_candidate_ref.clone(),
                },
                assignment: KeyBudgetAssignmentV1::Configure {
                    budget_id: None,
                    expected_revision: 0,
                    display_name: budget.display_name.clone(),
                    policy: budget.policy.clone(),
                    initial_remaining_micros: None,
                },
            }],
            KeyBudgetMutationV1 {
                bindings_before: BTreeMap::new(),
                bindings_after: bindings.clone(),
                definitions_before: vec![],
                definitions_after: vec![budget.clone()],
                initial_remaining: BTreeMap::from([(budget.budget_id.clone(), 100)]),
            },
        )
        .unwrap();
    let mut create = operation_from_plan(&workspace, "rollback-create", 0, create);
    open_secret_step(&repository, &mut create);
    let effect = secrets
        .apply_secret(&create.operation_id, &initial, Some(&original))
        .unwrap();
    record(
        &repository,
        &mut create,
        OperationStepKind::ApplySecrets,
        Some(effect.clone()),
    );
    let control = stage_control(&repository, &mut create);
    enter_activation(&repository, &mut create);
    secrets.activate_secret(&effect).unwrap();
    repository.activate_control(&control).unwrap();
    record(&repository, &mut create, OperationStepKind::Activate, None);
    terminal(&repository, &mut create, OperationState::Succeeded);

    let mut desired = saved.clone();
    desired.revision = 2;
    desired.target.authority = "replacement.example".into();
    desired.credentials[0].credential = reference(&desired, &key, 2);
    desired.credentials[0].fingerprint = replacement_fingerprint.clone();
    let rotation = SecretMutationV1::upsert(
        reference(&desired, &key, 1),
        1,
        "slot/rotation",
        Some(replacement_fingerprint),
    )
    .unwrap();
    let update = plan(Some(&saved), desired.clone(), vec![rotation.clone()])
        .with_key_budgets(
            vec![KeyBudgetEditV1 {
                key: KeyBudgetSelectorV1::Saved {
                    key_id: key.clone(),
                },
                assignment: KeyBudgetAssignmentV1::Unlimited,
            }],
            KeyBudgetMutationV1 {
                bindings_before: bindings.clone(),
                bindings_after: BTreeMap::new(),
                definitions_before: vec![],
                definitions_after: vec![],
                initial_remaining: BTreeMap::new(),
            },
        )
        .unwrap();
    let mut update = operation_from_plan(&workspace, "rollback-rotate", 1, update);
    open_secret_step(&repository, &mut update);
    let stale = update.clone();
    let effect = (cut != Cut::BeforeSecretStage).then(|| {
        let effect = secrets
            .apply_secret(&update.operation_id, &rotation, Some(&replacement))
            .unwrap();
        record(
            &repository,
            &mut update,
            OperationStepKind::ApplySecrets,
            Some(effect.clone()),
        );
        effect
    });
    let activated = matches!(
        cut,
        Cut::AfterSecretActivation | Cut::AfterControlActivation
    );
    let control = (activated || cut == Cut::AfterControlStage).then(|| {
        let control = stage_control(&repository, &mut update);
        if activated {
            enter_activation(&repository, &mut update);
            secrets.activate_secret(effect.as_ref().unwrap()).unwrap();
        }
        if cut == Cut::AfterControlActivation {
            repository.activate_control(&control).unwrap();
            assert_eq!(
                repository
                    .compute_management_source(&saved.source_id)
                    .unwrap(),
                Some(desired.clone())
            );
            assert!(
                repository
                    .key_budget_bindings(&saved.source_id)
                    .unwrap()
                    .is_empty()
            );
        }
        control
    });
    update.transition(OperationState::RollingBack).unwrap();
    update.step_mut(OperationStepKind::ApplySecrets).status = OperationStepStatus::Compensating;
    repository.save_operation(&mut update).unwrap();
    if let Some(control) = &control {
        assert_eq!(
            repository.compensate_control(control).unwrap(),
            CompensationOutcome::Compensated
        );
    }
    if let Some(effect) = &effect {
        assert_eq!(
            secrets.compensate_secret(effect).unwrap(),
            CompensationOutcome::Compensated
        );
    }
    update.step_mut(OperationStepKind::ApplySecrets).status = OperationStepStatus::Compensated;
    repository.save_operation(&mut update).unwrap();
    let restored = secrets
        .compensated_secret_reference(&update.operation_id, &rotation)
        .unwrap()
        .unwrap();
    assert_eq!(
        restored,
        reference(&saved, &key, if activated { 3 } else { 1 })
    );
    let subject = VerifiedSecretSubjectV1::from_authenticated_transport(
        restored.subject(),
        restored.owner_scope(),
    )
    .unwrap();
    let resolved = secrets
        .resolve_secret(
            &subject,
            &restored,
            restored.purpose(),
            restored.allowed_destinations().iter().next().unwrap(),
            restored.generation(),
        )
        .unwrap();
    assert_eq!(secrets.fingerprint(&resolved).unwrap(), fingerprint);

    let mut expected = saved.clone();
    let restored_refs = std::slice::from_ref(&restored);
    let head_before = repository.current_revisions(&workspace).unwrap().target;
    if activated {
        assert!(
            repository
                .reconcile_compute_compensation(&stale, restored_refs)
                .is_err()
        );
        assert!(
            repository
                .reconcile_compute_compensation(&update, &[reference(&desired, &key, 3)])
                .is_err()
        );
        assert_eq!(
            repository.current_revisions(&workspace).unwrap().target,
            head_before
        );
        assert_eq!(
            repository
                .compute_management_source(&saved.source_id)
                .unwrap(),
            Some(saved.clone())
        );
        repository
            .reconcile_compute_compensation(&update, restored_refs)
            .unwrap();
        expected.revision += 2;
        expected.credentials[0].credential = restored.clone();
    } else {
        repository
            .reconcile_compute_compensation(&update, &[])
            .unwrap();
    }
    let head_after = head_before + if activated { 1 } else { 0 };
    let reopened = fixture.repository(workspace.clone());
    if activated {
        reopened
            .reconcile_compute_compensation(&update, restored_refs)
            .unwrap();
        let snapshot = PgGatewaySnapshots::open(repository.clone(), protection).unwrap();
        assert!(
            snapshot
                .configured_credential_material(
                    &desired.credentials[0].credential,
                    &desired.credentials[0].fingerprint
                )
                .is_err()
        );
        snapshot
            .revoke_credential(&key, restored.generation())
            .unwrap();
        assert!(
            reopened
                .reconcile_compute_compensation(&update, restored_refs)
                .is_err()
        );
    }
    assert_eq!(
        reopened.current_revisions(&workspace).unwrap().target,
        head_after
    );
    assert_eq!(
        reopened
            .compute_management_source(&saved.source_id)
            .unwrap(),
        Some(expected)
    );
    assert_eq!(
        reopened.key_budget_bindings(&saved.source_id).unwrap(),
        bindings
    );
    assert_eq!(
        reopened.key_budget_definition(&budget.budget_id).unwrap(),
        Some(budget)
    );
}
