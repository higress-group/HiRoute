use super::*;
#[path = "projection_fixture.rs"]
mod fixture;

fn plan(
    prepared: &PreparedComputeProjectionV1,
    current: Option<&ComputeSourceV1>,
    registry: &ConnectorRegistryBundleV1,
) -> TransactionPlanV1 {
    let spec = ChangeSpecV1 {
        schema_version: CHANGE_SPEC_SCHEMA_V1,
        command_id: "compute.connection.apply".into(),
        resource_id: Some(prepared.desired.source.source_id.clone()),
        desired_state: json!({"connection_option_id":prepared.desired.source.connection_option_id,"source_id":prepared.desired.source.source_id,"explicit_materialization":true,"expected_source_revision":prepared.expected.source_revision,"projection":prepared}),
    };
    TransactionPlanV1::from_compute_projection_planner(
        spec,
        current,
        prepared.clone(),
        registry,
        true,
    )
    .unwrap()
}
fn create(repository: &PgControlRepository, operation: &OperationV1) -> OwnedEffectV1 {
    let auth = authorize(repository, operation, operation.operation_id.as_str());
    assert!(matches!(
        repository.begin_operation(operation, &auth).unwrap(),
        BeginOperationOutcome::Created
    ));
    repository
        .apply_compute_source(
            &operation.operation_id,
            &operation.workspace_id,
            operation.expected_revisions.target,
            &operation.plan.compute_source().unwrap(),
        )
        .unwrap()
}

#[test]
#[ignore = "requires an exclusive owned PostgreSQL fixture"]
fn real_pg_pool_batch_preserves_workspace_and_record_validation() {
    let server = Fixture::load();
    server.bootstrap();
    let repository = server.repository(common::workspace());
    let prepared = fixture::prepared(&fixture::registry());
    let identity = prepared.desired.credential_pool_identity.unwrap();
    let credential = CredentialRefV1::new(
        "batch-key",
        format!("source/{}", identity.source_id),
        "hirouted",
        "provider-auth",
        std::collections::BTreeSet::from([format!(
            "connection-option/{}",
            identity.connection_option_id
        )]),
        1,
    )
    .unwrap();
    let first = identity
        .materialize_first(
            credential,
            CanonicalDigest::of_bytes(b"synthetic-batch-key"),
        )
        .unwrap();
    let mut second = first.clone();
    second.pool_id = "pool.batch-second".into();
    server.runtime().block_on(async {
        let pool = PgPool::open(server.config("runtime")).await.unwrap();
        let client = pool.get().await.unwrap();
        for value in [&first, &second] {
            client.execute(
                "INSERT INTO hiroute.credential_pools(workspace_id,pool_id,source_id,pool_json,pool_digest,owner_operation_id) VALUES($1,$2,$3,$4,$5,$6)",
                &[&repository.workspace().as_str(), &value.pool_id, &value.source_id,
                  &serde_json::to_string(value).unwrap(), &CanonicalDigest::of(value).unwrap().as_str(), &"batch-fixture"],
            ).await.unwrap();
        }
    });
    let ids = vec![
        second.pool_id.clone(),
        first.pool_id.clone(),
        first.pool_id.clone(),
        "pool.missing".into(),
    ];
    assert_eq!(
        repository.credential_pools(&ids).unwrap(),
        std::collections::BTreeMap::from([
            (first.pool_id.clone(), Ok(first.clone())),
            (second.pool_id.clone(), Ok(second.clone())),
        ])
    );
    assert!(
        repository
            .for_workspace(common::workspace())
            .credential_pools(&ids)
            .unwrap()
            .is_empty()
    );
    assert!(repository.credential_pools(&[]).unwrap().is_empty());
    server.runtime().block_on(async {
        let pool = PgPool::open(server.config("runtime")).await.unwrap();
        pool.get().await.unwrap().execute(
            "UPDATE hiroute.credential_pools SET source_id='foreign-source' WHERE workspace_id=$1 AND pool_id=$2",
            &[&repository.workspace().as_str(), &second.pool_id],
        ).await.unwrap();
    });
    let batch = repository.credential_pools(&ids).unwrap();
    assert_eq!(batch.get(&first.pool_id), Some(&Ok(first.clone())));
    assert_eq!(
        batch[&second.pool_id].as_ref().unwrap_err().code,
        PortErrorCode::Corrupt
    );
    assert_eq!(
        repository.credential_pool(&first.pool_id).unwrap(),
        Some(first)
    );
    assert_eq!(
        repository
            .credential_pool(&second.pool_id)
            .unwrap_err()
            .code,
        PortErrorCode::Corrupt
    );
}

#[test]
#[ignore = "requires an exclusive owned PostgreSQL fixture"]
fn real_pg_registered_projection_uses_sealed_identity_and_compensates_without_sqlite() {
    let server = Fixture::load();
    server.bootstrap();
    let workspace = common::workspace();
    let repository = server.repository(workspace.clone());
    let registry = fixture::registry();
    let prepared = fixture::prepared(&registry);
    registry.validate().unwrap();
    prepared.validate().unwrap();
    let mut first = operation_from_plan(
        &workspace,
        "registered-first",
        0,
        plan(&prepared, None, &registry),
    );
    let effect = create(&repository, &first);
    assert!(
        SourcePriceReadPort::price_source_bindings(&repository)
            .unwrap()
            .is_empty()
    );
    repository.activate_control(&effect).unwrap();
    let before = SourcePriceReadPort::price_source_bindings(&repository).unwrap();
    assert_eq!(
        before,
        vec![(
            prepared.desired.source.clone(),
            prepared.desired.binding.clone()
        )]
    );
    terminal(&repository, &mut first, OperationState::Succeeded);
    let mut refresh = prepared.clone();
    refresh.expected = ComputeProjectionExpectationV1 {
        source_revision: 1,
        source_digest: Some(CanonicalDigest::of(&prepared.desired.source).unwrap()),
        binding_revision: 1,
        binding_digest: Some(CanonicalDigest::of(&prepared.desired.binding).unwrap()),
        inventory_revision: 1,
        inventory_digest: Some(CanonicalDigest::of(&prepared.desired.inventory).unwrap()),
    };
    refresh.desired.source.revision = 2;
    refresh.desired.source.identity.identity_revision = 2;
    let evidence = CanonicalDigest::of_bytes(b"scanner-refresh");
    refresh.desired.source.identity.evidence_refs = vec![evidence.clone()];
    refresh.desired.source.identity_digest = refresh.desired.source.identity.digest().unwrap();
    refresh.desired.binding.revision = 2;
    refresh.desired.binding.source_revision = 2;
    refresh.desired.binding.source_identity_digest = refresh.desired.source.identity_digest.clone();
    refresh.desired.inventory.inventory_revision = 2;
    refresh.desired.scanner.scanner_version = "2".into();
    refresh.desired.scanner.discovered_source_ref = "discovered.refresh".into();
    refresh.desired.scanner.configuration_revision = 2;
    refresh.desired.scanner.evidence_digest = evidence;
    let pool = refresh.desired.credential_pool_identity.as_mut().unwrap();
    pool.binding_revision = 2;
    pool.binding_digest = CanonicalDigest::of(&refresh.desired.binding).unwrap();
    pool.source_revision = 2;
    pool.source_identity_digest = refresh.desired.source.identity_digest.clone();
    refresh.validate().unwrap();
    let mut second = operation_from_plan(
        &workspace,
        "registered-refresh",
        1,
        plan(&refresh, Some(&prepared.desired.source), &registry),
    );
    let effect = create(&repository, &second);
    repository.activate_control(&effect).unwrap();
    assert_eq!(
        SourcePriceReadPort::price_source_bindings(&repository).unwrap(),
        vec![(
            refresh.desired.source.clone(),
            refresh.desired.binding.clone()
        )]
    );
    assert_eq!(
        repository.compensate_control(&effect).unwrap(),
        CompensationOutcome::Compensated
    );
    terminal(&repository, &mut second, OperationState::RolledBack);
    assert_eq!(
        SourcePriceReadPort::price_source_bindings(&repository).unwrap(),
        before
    );
    let mut collision = prepared.clone();
    collision.desired.source.source_id = "source.foreign".into();
    collision.desired.source.identity.account_subject_ref = "account.foreign".into();
    collision.desired.source.identity_digest = collision.desired.source.identity.digest().unwrap();
    collision.desired.binding.source_id = collision.desired.source.source_id.clone();
    collision.desired.binding.source_identity_digest =
        collision.desired.source.identity_digest.clone();
    collision.desired.inventory.source_id = collision.desired.source.source_id.clone();
    let pool = collision.desired.credential_pool_identity.as_mut().unwrap();
    pool.source_id = collision.desired.source.source_id.clone();
    pool.source_identity_digest = collision.desired.source.identity_digest.clone();
    pool.binding_digest = CanonicalDigest::of(&collision.desired.binding).unwrap();
    collision.validate().unwrap();
    let mut foreign = operation_from_plan(
        &workspace,
        "registered-collision",
        3,
        plan(&collision, None, &registry),
    );
    let auth = authorize(&repository, &foreign, "registered-collision");
    repository.begin_operation(&foreign, &auth).unwrap();
    assert_eq!(
        repository
            .apply_compute_source(
                &foreign.operation_id,
                &workspace,
                3,
                &foreign.plan.compute_source().unwrap()
            )
            .unwrap_err()
            .code,
        PortErrorCode::Conflict
    );
    assert!(matches!(
        repository
            .observe_control(&foreign.operation_id, &workspace)
            .unwrap(),
        EffectReconciliation::Missing
    ));
    terminal(&repository, &mut foreign, OperationState::RolledBack);
    assert_eq!(
        SourcePriceReadPort::price_source_bindings(&repository).unwrap(),
        before
    );
    server.control("restart");
    let fresh = server.repository(workspace.clone());
    assert_eq!(
        SourcePriceReadPort::price_source_bindings(&fresh).unwrap(),
        before
    );
    server.evidence("registered-projection-receipt.json",&json!({"workspace":workspace.as_str(),"assertions":["existing SQLite registry/projection fixture validates through same domain planners","typed source control stages invisibly and activates source/binding/inventory together","refresh exact projection revisions/digests checked; compensation restores old source and binding","foreign source cannot overwrite an existing binding identity","real PG restart preserves current projection without business SQLite"],"verdict":"pass"}));
}
