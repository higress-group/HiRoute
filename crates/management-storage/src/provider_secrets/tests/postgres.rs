//! Storage fault boundary only; the normal ProductSession scenario is a daemon gate.
use super::{admission::*, *};

fn begin(repository: &PgControlRepository, operation: &mut OperationV1) {
    operation.expected_revisions = repository
        .current_revisions(&operation.workspace_id)
        .unwrap();
    let authorization = common::authorize(repository, operation, operation.operation_id.as_str());
    assert!(matches!(
        repository
            .begin_operation(operation, &authorization)
            .unwrap(),
        BeginOperationOutcome::Created
    ));
}

fn step(repository: &PgControlRepository, operation: &mut OperationV1, kind: OperationStepKind) {
    operation.transition(kind.state()).unwrap();
    operation.step_mut(kind).status = OperationStepStatus::Started;
    operation.step_mut(kind).attempts += 1;
    repository.save_operation(operation).unwrap();
}

fn complete(
    repository: &PgControlRepository,
    operation: &mut OperationV1,
    kind: OperationStepKind,
) {
    operation.step_mut(kind).status = OperationStepStatus::Applied;
    repository.save_operation(operation).unwrap();
}

fn activate(
    repository: &PgControlRepository,
    secrets: &PgProviderSecrets,
    operation: &mut OperationV1,
    mutation: &SecretMutationV1,
    input: Option<&ProtectedSecret>,
) -> (OwnedEffectV1, OwnedEffectV1) {
    begin(repository, operation);
    // Admission requires both the journal phase and its durable step receipt.
    assert!(
        secrets
            .apply_secret(&operation.operation_id, mutation, input)
            .is_err()
    );
    step(repository, operation, OperationStepKind::Prepare);
    complete(repository, operation, OperationStepKind::Prepare);
    step(repository, operation, OperationStepKind::ApplySecrets);
    if input.is_some() {
        let wrong = ProtectedSecret::new(b"fixture-wrong-input".to_vec()).unwrap();
        assert!(
            secrets
                .apply_secret(&operation.operation_id, mutation, Some(&wrong))
                .is_err()
        );
    }
    let secret = secrets
        .apply_secret(&operation.operation_id, mutation, input)
        .unwrap();
    assert_eq!(
        secrets
            .observe_secret(&operation.operation_id, mutation)
            .unwrap(),
        EffectReconciliation::Staged(secret.clone())
    );
    assert_eq!(
        secrets.generation(mutation.credential()).unwrap(),
        mutation.expected_generation(),
        "staging leaves the serving generation unchanged"
    );
    assert_eq!(
        secrets
            .apply_secret(&operation.operation_id, mutation, input)
            .unwrap(),
        secret
    );
    operation
        .step_mut(OperationStepKind::ApplySecrets)
        .effects
        .push(secret.clone());
    complete(repository, operation, OperationStepKind::ApplySecrets);
    step(repository, operation, OperationStepKind::MaterializeSources);
    let control = repository
        .apply_control(
            &operation.operation_id,
            &operation.workspace_id,
            operation.expected_revisions.target,
            operation.plan.control(),
        )
        .unwrap();
    operation
        .step_mut(OperationStepKind::MaterializeSources)
        .effects
        .push(control.clone());
    complete(repository, operation, OperationStepKind::MaterializeSources);
    for kind in [
        OperationStepKind::CompilePublication,
        OperationStepKind::ApplyAgentArtifacts,
    ] {
        step(repository, operation, kind);
        complete(repository, operation, kind);
    }
    step(repository, operation, OperationStepKind::Activate);
    assert_eq!(secrets.activate_secret(&secret).unwrap(), secret);
    assert_eq!(secrets.activate_secret(&secret).unwrap(), secret);
    repository.activate_control(&control).unwrap();
    complete(repository, operation, OperationStepKind::Activate);
    (secret, control)
}

#[test]
#[ignore = "requires an exclusive owned PostgreSQL fixture"]
fn real_pg_replacement_keeps_old_snapshot_material_and_restores_old_fingerprint() {
    let fixture = common::Fixture::load();
    fixture.bootstrap();
    fixture.runtime().block_on(async {
        crate::PgPool::open(fixture.config("migrate"))
            .await
            .unwrap()
            .bootstrap_gateway_sync("hiroute_runtime")
            .await
            .unwrap();
    });
    let workspace = common::workspace();
    let repository = fixture.repository(workspace.clone());
    let key = SnapshotProtectionKey::new(ProtectedSecret::new(vec![47; 32]).unwrap()).unwrap();
    let secrets = PgProviderSecrets::open(repository.clone(), key.clone()).unwrap();
    let old_value = ProtectedSecret::new(b"fixture-provider-original".to_vec()).unwrap();
    let new_value = ProtectedSecret::new(b"fixture-provider-replacement".to_vec()).unwrap();
    let old_fingerprint = secrets.fingerprint(&old_value).unwrap();
    let new_fingerprint = secrets.fingerprint(&new_value).unwrap();
    let (mut initial, upsert, source) = source_operation(&workspace, &old_fingerprint);
    activate(
        &repository,
        &secrets,
        &mut initial,
        &upsert,
        Some(&old_value),
    );
    initial.transition(OperationState::Succeeded).unwrap();
    repository.finish_operation(&mut initial).unwrap();
    repository
        .complete_operation_finalization(&initial)
        .unwrap();

    let (mut operation, mutation) = replacement_operation(
        &workspace,
        &source,
        &source.target.request_path,
        &new_fingerprint,
    );
    let (effect, control) = activate(
        &repository,
        &secrets,
        &mut operation,
        &mutation,
        Some(&new_value),
    );
    assert_eq!(effect.before_fingerprint, Some(old_fingerprint.clone()));
    assert_eq!(effect.after_fingerprint, Some(new_fingerprint.clone()));
    let original = &source.credentials[0].credential;
    let after = staged_reference(&mutation, workspace.as_str()).unwrap();
    let subject = VerifiedSecretSubjectV1::from_authenticated_transport(
        original.subject(),
        original.owner_scope(),
    )
    .unwrap();
    let resolve = |reference: &CredentialRefV1| {
        secrets.resolve_secret(
            &subject,
            reference,
            reference.purpose(),
            reference.allowed_destinations().iter().next().unwrap(),
            reference.generation(),
        )
    };
    assert_eq!(after.generation(), 2);
    assert!(resolve(original).is_err());
    assert_eq!(
        secrets.fingerprint(&resolve(&after).unwrap()).unwrap(),
        new_fingerprint
    );
    let store = PgGatewaySnapshots::open(repository.clone(), key).unwrap();
    assert!(
        store
            .configured_credential_material(original, &old_fingerprint)
            .is_ok()
    );

    operation.transition(OperationState::RollingBack).unwrap();
    operation.step_mut(OperationStepKind::ApplySecrets).status = OperationStepStatus::Compensating;
    repository.save_operation(&mut operation).unwrap();
    repository.compensate_control(&control).unwrap();
    assert_eq!(
        secrets.compensate_secret(&effect).unwrap(),
        CompensationOutcome::Compensated
    );
    assert_eq!(
        secrets.compensate_secret(&effect).unwrap(),
        CompensationOutcome::AlreadyCompensated
    );
    let restored = secrets
        .compensated_secret_reference(&operation.operation_id, &mutation)
        .unwrap()
        .unwrap();
    assert_eq!(restored, after_reference(original, 3).unwrap());
    assert_eq!(
        secrets.fingerprint(&resolve(&restored).unwrap()).unwrap(),
        old_fingerprint
    );
    assert!(
        store
            .configured_credential_material(original, &old_fingerprint)
            .is_ok()
    );
    assert!(
        store
            .configured_credential_material(&after, &new_fingerprint)
            .is_err()
    );
}

#[test]
#[ignore = "requires an exclusive owned PostgreSQL fixture"]
fn real_pg_rebind_forward_compensation_authenticates_owned_generation_and_replays() {
    let fixture = common::Fixture::load();
    fixture.bootstrap();
    fixture.runtime().block_on(async {
        crate::PgPool::open(fixture.config("migrate"))
            .await
            .unwrap()
            .bootstrap_gateway_sync("hiroute_runtime")
            .await
            .unwrap();
    });
    let workspace = common::workspace();
    let repository = fixture.repository(workspace.clone());
    let key = SnapshotProtectionKey::new(ProtectedSecret::new(vec![45; 32]).unwrap()).unwrap();
    let secrets = PgProviderSecrets::open(repository.clone(), key.clone()).unwrap();
    let value = ProtectedSecret::new(b"synthetic-rebind-material".to_vec()).unwrap();
    let fingerprint = secrets.fingerprint(&value).unwrap();
    let (mut initial, upsert, source) = source_operation(&workspace, &fingerprint);
    activate(&repository, &secrets, &mut initial, &upsert, Some(&value));
    initial.transition(OperationState::Succeeded).unwrap();
    repository.finish_operation(&mut initial).unwrap();
    // A succeeded operation has the same finalization-pending handoff as the
    // normal coordinator. save_operation_tail is reserved for nonterminal tails.
    assert!(repository.operation_finalization_pending(&initial).unwrap());
    repository
        .complete_operation_finalization(&initial)
        .unwrap();
    assert!(!repository.operation_finalization_pending(&initial).unwrap());
    assert_eq!(
        repository
            .load_operation(&initial.operation_id)
            .unwrap()
            .unwrap(),
        initial
    );
    let (mut operation, mutation) = decision_operation(&workspace, &source);
    let (effect, control) = activate(&repository, &secrets, &mut operation, &mutation, None);
    let after = staged_reference(&mutation, workspace.as_str()).unwrap();
    assert_eq!(after.generation(), 2);
    let original = mutation.credential();
    let subject = VerifiedSecretSubjectV1::from_authenticated_transport(
        original.subject(),
        original.owner_scope(),
    )
    .unwrap();
    assert!(
        secrets
            .resolve_secret(
                &subject,
                original,
                original.purpose(),
                original.allowed_destinations().iter().next().unwrap(),
                1
            )
            .is_err()
    );
    operation.transition(OperationState::RollingBack).unwrap();
    operation.step_mut(OperationStepKind::ApplySecrets).status = OperationStepStatus::Compensating;
    repository.save_operation(&mut operation).unwrap();
    repository.compensate_control(&control).unwrap();
    assert_eq!(
        secrets.compensate_secret(&effect).unwrap(),
        CompensationOutcome::Compensated
    );
    assert_eq!(
        secrets.compensate_secret(&effect).unwrap(),
        CompensationOutcome::AlreadyCompensated
    );
    let restored = secrets
        .compensated_secret_reference(&operation.operation_id, &mutation)
        .unwrap()
        .unwrap();
    assert_eq!(restored, after_reference(original, 3).unwrap());
    let plaintext = secrets
        .resolve_secret(
            &subject,
            &restored,
            restored.purpose(),
            restored.allowed_destinations().iter().next().unwrap(),
            3,
        )
        .unwrap();
    assert_eq!(secrets.fingerprint(&plaintext).unwrap(), fingerprint);
    repository
        .reconcile_compute_compensation(&operation, std::slice::from_ref(&restored))
        .unwrap();
    repository
        .reconcile_compute_compensation(&operation, std::slice::from_ref(&restored))
        .unwrap();
    let current = repository
        .compute_management_source(&source.source_id)
        .unwrap()
        .unwrap();
    assert_eq!(current.revision, source.revision + 2);
    assert_eq!(current.credentials[0].credential, restored);
    let store = PgGatewaySnapshots::open(repository.clone(), key).unwrap();
    assert!(
        store
            .configured_credential_material(&after, &fingerprint)
            .is_err(),
        "the widened generation was revoked"
    );
    store
        .revoke_credential(restored.credential_id(), restored.generation())
        .unwrap();
    assert!(
        secrets
            .compensated_secret_reference(&operation.operation_id, &mutation)
            .is_err()
    );
    assert!(
        secrets.compensate_secret(&effect).is_err(),
        "replay must not revive an externally revoked restoration"
    );
}

#[test]
#[ignore = "requires an exclusive owned PostgreSQL fixture"]
fn real_pg_header_uses_workspace_material_and_compensation_keeps_absence() {
    let fixture = common::Fixture::load();
    fixture.bootstrap();
    fixture.runtime().block_on(async {
        crate::PgPool::open(fixture.config("migrate"))
            .await
            .unwrap()
            .bootstrap_gateway_sync("hiroute_runtime")
            .await
            .unwrap();
    });
    let workspace = common::workspace();
    let repository = fixture.repository(workspace.clone());
    let key = SnapshotProtectionKey::new(ProtectedSecret::new(vec![46; 32]).unwrap()).unwrap();
    let secrets = PgProviderSecrets::open(repository.clone(), key.clone()).unwrap();
    let value = ProtectedSecret::new(b"synthetic-header-material".to_vec()).unwrap();
    let fingerprint = secrets.fingerprint(&value).unwrap();
    let (mut operation, mutation) = header_operation(&workspace, &fingerprint);
    let (effect, control) = activate(
        &repository,
        &secrets,
        &mut operation,
        &mutation,
        Some(&value),
    );
    assert_eq!(secrets.generation(mutation.credential()).unwrap(), 1);
    let store = PgGatewaySnapshots::open(repository.clone(), key).unwrap();
    let material = store
        .header_material(mutation.credential().credential_id())
        .unwrap();
    assert_eq!(material.reference.owner_scope(), workspace.as_str());
    assert_eq!(material.fingerprint, fingerprint);
    assert_eq!(
        repository
            .saved_decision_header_generation(mutation.credential().credential_id())
            .unwrap(),
        Some(1)
    );
    operation.transition(OperationState::RollingBack).unwrap();
    operation.step_mut(OperationStepKind::ApplySecrets).status = OperationStepStatus::Compensating;
    repository.save_operation(&mut operation).unwrap();
    repository.compensate_control(&control).unwrap();
    assert_eq!(
        secrets.compensate_secret(&effect).unwrap(),
        CompensationOutcome::Compensated
    );
    assert_eq!(
        secrets.compensate_secret(&effect).unwrap(),
        CompensationOutcome::AlreadyCompensated
    );
    assert!(
        secrets
            .compensated_secret_reference(&operation.operation_id, &mutation)
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .header_material(mutation.credential().credential_id())
            .is_err()
    );
    assert_eq!(secrets.generation(mutation.credential()).unwrap(), 2);
    assert_eq!(
        repository
            .saved_decision_header_generation(mutation.credential().credential_id())
            .unwrap(),
        None
    );
}

#[test]
#[ignore = "requires an exclusive owned PostgreSQL fixture"]
fn real_pg_revoked_head_allows_replacement_but_rejects_rebind_and_restoration() {
    let fixture = common::Fixture::load();
    fixture.bootstrap();
    fixture.runtime().block_on(async {
        crate::PgPool::open(fixture.config("migrate"))
            .await
            .unwrap()
            .bootstrap_gateway_sync("hiroute_runtime")
            .await
            .unwrap();
    });
    let workspace = common::workspace();
    let repository = fixture.repository(workspace.clone());
    let key = SnapshotProtectionKey::new(ProtectedSecret::new(vec![49; 32]).unwrap()).unwrap();
    let secrets = PgProviderSecrets::open(repository.clone(), key.clone()).unwrap();
    let original = ProtectedSecret::new(b"synthetic-revoked-provider-key".to_vec()).unwrap();
    let replacement = ProtectedSecret::new(b"synthetic-new-provider-key".to_vec()).unwrap();
    let fingerprint = secrets.fingerprint(&original).unwrap();
    let replacement_fingerprint = secrets.fingerprint(&replacement).unwrap();
    let (mut initial, upsert, source) = source_operation(&workspace, &fingerprint);
    activate(
        &repository,
        &secrets,
        &mut initial,
        &upsert,
        Some(&original),
    );
    initial.transition(OperationState::Succeeded).unwrap();
    repository.finish_operation(&mut initial).unwrap();
    repository
        .complete_operation_finalization(&initial)
        .unwrap();
    let store = PgGatewaySnapshots::open(repository.clone(), key.clone()).unwrap();
    let previous = source.credentials[0].clone();
    store
        .revoke_credential(previous.credential.credential_id(), 1)
        .unwrap();

    let schema = repository.schema().to_owned();
    let workspace_name = workspace.to_string();
    repository
        .run(move |pool| async move {
            let mut client = pool.get().await.map_err(|_| unavailable())?;
            let tx = client.transaction().await.map_err(database)?;
            let next = after_reference(&previous.credential, 2)?;
            assert_eq!(
                material::before_mutation(
                    &tx,
                    &schema,
                    &workspace_name,
                    &next,
                    Some(&previous),
                    SecretMutationKind::Rebind,
                    &key,
                )
                .await
                .err()
                .unwrap()
                .code,
                PortErrorCode::Conflict,
            );
            assert_eq!(
                material::before(&tx, &schema, &workspace_name, &next, Some(&previous), &key)
                    .await
                    .err()
                    .unwrap()
                    .code,
                PortErrorCode::Conflict,
            );
            Ok(())
        })
        .unwrap();

    let (mut operation, mutation) = replacement_operation(
        &workspace,
        &source,
        &source.target.request_path,
        &replacement_fingerprint,
    );
    let (effect, _) = activate(
        &repository,
        &secrets,
        &mut operation,
        &mutation,
        Some(&replacement),
    );
    let after = staged_reference(&mutation, workspace.as_str()).unwrap();
    assert!(
        store
            .configured_credential_material(&after, &replacement_fingerprint)
            .is_ok()
    );
    operation.transition(OperationState::RollingBack).unwrap();
    operation.step_mut(OperationStepKind::ApplySecrets).status = OperationStepStatus::Compensating;
    repository.save_operation(&mut operation).unwrap();
    assert_eq!(
        secrets.compensate_secret(&effect).unwrap_err().code,
        PortErrorCode::Conflict
    );
    assert!(
        store
            .configured_credential_material(&source.credentials[0].credential, &fingerprint)
            .is_err()
    );
    assert!(
        store
            .configured_credential_material(&after, &replacement_fingerprint)
            .is_ok()
    );
}
