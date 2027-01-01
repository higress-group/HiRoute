//! Definition/configuration witness only; quota execution accounts stay with T29.
use super::*;
use std::collections::BTreeMap;

fn rename_plan(
    before: &ComputeManagementSourceV2,
    after: ComputeManagementSourceV2,
) -> TransactionPlanV1 {
    let spec = ChangeSpecV1 {
        schema_version: CHANGE_SPEC_SCHEMA_V1,
        command_id: "compute.connection.apply".into(),
        resource_id: Some(after.source_id.clone()),
        desired_state: json!({"schema":COMPUTE_MANAGEMENT_CHANGE_SCHEMA_V2,"edit":{"action":"rename","display_name":after.display_name}}),
    };
    TransactionPlanV1::from_compute_management_planner(spec, Some(before), after, vec![]).unwrap()
}
fn apply(repository: &PgControlRepository, value: &OperationV1) -> OwnedEffectV1 {
    let auth = authorize(repository, value, value.operation_id.as_str());
    assert!(matches!(
        repository.begin_operation(value, &auth).unwrap(),
        BeginOperationOutcome::Created
    ));
    let effect = repository
        .apply_control(
            &value.operation_id,
            &value.workspace_id,
            value.expected_revisions.target,
            value.plan.control(),
        )
        .unwrap();
    repository.activate_control(&effect).unwrap();
    effect
}

#[test]
#[ignore = "requires an exclusive owned PostgreSQL fixture"]
fn real_pg_budget_definitions_defaults_and_policy_compensation_do_not_reset_execution_state() {
    let server = Fixture::load();
    server.bootstrap();
    let workspace = common::workspace();
    let repository = server.repository(workspace.clone());
    let mut saved = source("budget-source");
    saved.authentication = GatewayAuthenticationSemanticsV1::Bearer;
    let destinations = saved.native_destinations().unwrap();
    let key = "key-budget";
    let credential = CredentialRefV1::new(
        key,
        format!("source/{}", saved.source_id),
        "hirouted",
        "provider-auth",
        destinations.clone(),
        1,
    )
    .unwrap();
    let fingerprint = CanonicalDigest::of_bytes(b"synthetic-protected-key-fingerprint");
    saved.credentials = vec![ComputeManagedCredentialV2 {
        key_id: key.into(),
        credential,
        fingerprint: fingerprint.clone(),
        ordinal: 0,
        enabled: true,
    }];
    saved.validate().unwrap();
    let spec = ChangeSpecV1 {
        schema_version: CHANGE_SPEC_SCHEMA_V1,
        command_id: "compute.connection.apply".into(),
        resource_id: Some(saved.source_id.clone()),
        desired_state: json!({"schema":COMPUTE_MANAGEMENT_CHANGE_SCHEMA_V2}),
    };
    let secret = SecretMutationV1::upsert(
        CredentialRefV1::new(
            key,
            format!("source/{}", saved.source_id),
            "hirouted",
            "provider-auth",
            destinations,
            0,
        )
        .unwrap(),
        0,
        "slot/new-key",
        Some(fingerprint),
    )
    .unwrap();
    let plan =
        TransactionPlanV1::from_compute_management_planner(spec, None, saved.clone(), vec![secret])
            .unwrap();
    let mut create = operation_from_plan(&workspace, "budget-source-create", 0, plan);
    apply(&repository, &create);
    terminal(&repository, &mut create, OperationState::Succeeded);
    let mut with_policy = saved.clone();
    with_policy.revision = 2;
    let defaults = SourceDefaultPreferencesV1::from([(
        saved.models[0].binding_id.clone(),
        BTreeMap::from([(
            ModelDefaultFieldV1::Vision,
            ModelDefaultPreferenceV1::PreserveSaved,
        )]),
    )]);
    let base = rename_plan(&saved, with_policy.clone())
        .with_source_defaults(Default::default(), defaults.clone())
        .unwrap();
    let budget_id = format!(
        "budget/{}",
        &CanonicalDigest::of(&(
            "hiroute.key-budget/v1",
            &saved.source_id,
            key,
            &base.spec().desired_state
        ))
        .unwrap()
        .as_str()[7..39]
    );
    let definition = KeyBudgetDefinitionV1 {
        budget_id: budget_id.clone(),
        revision: 1,
        display_name: "Shared budget".into(),
        policy: KeyBudgetPolicyV1 {
            currency: "USD".into(),
            amount_micros: 1_000_000,
            renewal: None,
        },
    };
    let bindings = BTreeMap::from([(key.to_owned(), budget_id.clone())]);
    let edits = vec![KeyBudgetEditV1 {
        key: KeyBudgetSelectorV1::Saved { key_id: key.into() },
        assignment: KeyBudgetAssignmentV1::Configure {
            budget_id: None,
            expected_revision: 0,
            display_name: definition.display_name.clone(),
            policy: definition.policy.clone(),
            initial_remaining_micros: Some(600_000),
        },
    }];
    let plan = base
        .with_key_budgets(
            edits,
            KeyBudgetMutationV1 {
                bindings_before: Default::default(),
                bindings_after: bindings.clone(),
                definitions_before: vec![],
                definitions_after: vec![definition.clone()],
                initial_remaining: BTreeMap::from([(budget_id.clone(), 600_000)]),
            },
        )
        .unwrap();
    let mut configure = operation_from_plan(&workspace, "budget-configure", 1, plan);
    apply(&repository, &configure);
    terminal(&repository, &mut configure, OperationState::Succeeded);
    assert_eq!(
        repository.key_budget_definition(&budget_id).unwrap(),
        Some(definition.clone())
    );
    assert_eq!(
        repository.key_budget_bindings(&saved.source_id).unwrap(),
        bindings
    );
    assert_eq!(
        repository
            .source_default_preferences(&saved.source_id)
            .unwrap(),
        defaults
    );
    let (snapshot, preferences) = repository
        .compute_management_snapshot_with_preferences(&workspace)
        .unwrap();
    assert_eq!(snapshot.sources, vec![with_policy.clone()]);
    assert_eq!(preferences.get(&saved.source_id), Some(&defaults));
    assert_eq!(
        repository
            .compute_management_snapshot_with_preferences(&common::workspace())
            .unwrap_err()
            .code,
        PortErrorCode::PermissionDenied
    );
    let foreign = repository.for_workspace(common::workspace());
    let (snapshot, preferences) = foreign
        .compute_management_snapshot_with_preferences(foreign.workspace())
        .unwrap();
    assert!(snapshot.sources.is_empty());
    assert!(preferences.is_empty());
    let mut after = with_policy.clone();
    after.revision = 3;
    let mut changed = definition.clone();
    changed.revision = 2;
    changed.policy.amount_micros = 2_000_000;
    let edits = vec![KeyBudgetEditV1 {
        key: KeyBudgetSelectorV1::Saved { key_id: key.into() },
        assignment: KeyBudgetAssignmentV1::Configure {
            budget_id: Some(budget_id.clone()),
            expected_revision: 1,
            display_name: changed.display_name.clone(),
            policy: changed.policy.clone(),
            initial_remaining_micros: None,
        },
    }];
    let plan = rename_plan(&with_policy, after)
        .with_source_defaults(defaults.clone(), defaults.clone())
        .unwrap()
        .with_key_budgets(
            edits,
            KeyBudgetMutationV1 {
                bindings_before: bindings.clone(),
                bindings_after: bindings.clone(),
                definitions_before: vec![definition.clone()],
                definitions_after: vec![changed.clone()],
                initial_remaining: Default::default(),
            },
        )
        .unwrap();
    let mut update = operation_from_plan(&workspace, "budget-update", 2, plan);
    let effect = apply(&repository, &update);
    assert_eq!(
        repository.key_budget_definition(&budget_id).unwrap(),
        Some(changed)
    );
    assert_eq!(
        repository.compensate_control(&effect).unwrap(),
        CompensationOutcome::Compensated
    );
    terminal(&repository, &mut update, OperationState::RolledBack);
    assert_eq!(
        repository.key_budget_definition(&budget_id).unwrap(),
        Some(definition.clone())
    );
    assert_eq!(
        repository.key_budget_bindings(&saved.source_id).unwrap(),
        bindings
    );
    assert_eq!(
        repository
            .source_default_preferences(&saved.source_id)
            .unwrap(),
        defaults
    );
    let final_definition = verify_read_authority(
        &server,
        &repository,
        &workspace,
        &saved.source_id,
        &definition,
        &configure.operation_id,
    );
    server.control("restart");
    let restarted = server.repository(workspace.clone());
    assert_eq!(
        restarted.key_budget_definition(&budget_id).unwrap(),
        Some(final_definition)
    );
    server.evidence("budget-config-receipt.json",&json!({"workspace":workspace.as_str(),"budget_id":budget_id,"assertions":["existing domain V6 validates definition/binding/initial witness","defaults and budget definition commit with source revision","policy-only change and compensation restore exact previous config owner","same key binding and default preferences survive rollback/restart","no balance, occupied, spent, budget_epoch or period execution account is created or reset by this repository"],"verdict":"pass"}));
}

struct MigrationDatabaseCreate<'a>(&'a Fixture);

impl Drop for MigrationDatabaseCreate<'_> {
    fn drop(&mut self) {
        self.0
            .operator_sql("REVOKE CREATE ON DATABASE hiroute_enterprise FROM hiroute_migrate;");
    }
}

fn verify_read_authority(
    server: &Fixture,
    repository: &PgControlRepository,
    workspace: &WorkspaceId,
    source: &str,
    definition: &KeyBudgetDefinitionV1,
    owner: &OperationId,
) -> KeyBudgetDefinitionV1 {
    use hiroute_management_storage::quota_provision::{QuotaProvisionGrant, companion_schema};
    let provisioner = format!("budget_reader_provisioner_{}", std::process::id());
    let issuer = format!("budget_reader_issuer_{}", std::process::id());
    server.operator_sql(&format!("CREATE ROLE {provisioner}; CREATE ROLE {issuer};"));
    // The installer admits a retained companion only when its complete schema
    // already exists. Match the provisioning Job's temporary database CREATE
    // privilege, then revoke it even if either bootstrap panics.
    server.operator_sql("GRANT CREATE ON DATABASE hiroute_enterprise TO hiroute_migrate;");
    let database_create = MigrationDatabaseCreate(server);
    server.runtime().block_on(async {
        let pool = PgPool::open(server.config("migrate")).await.unwrap();
        // Only the explicit Gateway runtime identity gains companion SELECT.
        pool.bootstrap_quota_provision(&provisioner, &issuer)
            .await
            .unwrap();
        pool.bootstrap_gateway_sync("hiroute_runtime")
            .await
            .unwrap();
    });
    drop(database_create);
    let target = "rediss://localhost:6379/0";
    let prefix = "budget-reader:";
    assert!(
        repository
            .read_key_budget_metadata(Some(source), None, target, prefix)
            .is_err()
    );
    let grant = QuotaProvisionGrant {
        grant_id: format!("budget-reader-{workspace}"),
        workspace_id: workspace.clone(),
        control_epoch: "budget-reader-epoch".into(),
        budget_id: definition.budget_id.clone(),
        definition_digest: CanonicalDigest::of(definition).unwrap(),
        definition_owner_operation_id: owner.to_string(),
        period_id: "budget-reader-period".into(),
        budget_epoch: 1,
        expires_at_unix_ms: 4_000_000_000_000,
        opening_micros: 600_000,
        redis_target: target.into(),
        redis_prefix: prefix.into(),
    };
    let budget = hiroute_control_protocol::snapshots::KeySpendingBudgetV1 {
        definition: definition.clone(),
        budget_epoch: 1,
        period_id: grant.period_id.clone(),
        expires_at_unix_ms: grant.expires_at_unix_ms,
    };
    let companion = companion_schema("hiroute");
    let address = budget.ledger_address(workspace.as_str(), &grant.control_epoch);
    let digest = CanonicalDigest::of(&grant).unwrap();
    server.operator_sql(&format!(r#"
        INSERT INTO hiroute.gateway_control_epochs(workspace_id,control_epoch,recovery_ready)
            VALUES('{workspace}','{}',true);
        INSERT INTO hiroute.gateway_sync_workspaces(workspace_id,control_epoch,protection_key_id)
            VALUES('{workspace}','{}','budget-reader-key');
        INSERT INTO hiroute.gateway_budget_periods(workspace_id,control_epoch,budget_id,definition_digest,budget_epoch,period_id,expires_at_ms)
            VALUES('{workspace}','{}','{}','{}',1,'{}',{});
        INSERT INTO "{companion}".quota_provision_grants(grant_id,workspace_id,redis_target,redis_prefix,ledger_address,grant_json,grant_digest)
            VALUES('{}','{workspace}','{target}','{prefix}','{address}',$budget_query${}$budget_query$,'{}');
    "#, grant.control_epoch, grant.control_epoch, grant.control_epoch, grant.budget_id,
        grant.definition_digest, grant.period_id, grant.expires_at_unix_ms, grant.grant_id,
        serde_json::to_string(&grant).unwrap(), digest));
    assert!(
        repository
            .read_key_budget_metadata(Some(source), None, target, prefix)
            .is_err(),
        "published metadata without consumed grant cannot mean zero"
    );
    server.operator_sql(&format!(
        "UPDATE \"{companion}\".quota_provision_grants SET claimed=true WHERE grant_id='{}'",
        grant.grant_id
    ));
    let snapshot = repository
        .read_key_budget_metadata(Some(source), None, target, prefix)
        .unwrap();
    assert_eq!(snapshot.budgets.len(), 1);
    assert_eq!(snapshot.bindings.len(), 1);
    assert_eq!(snapshot.budgets[0].budget.definition, *definition);
    assert_eq!(snapshot.budgets[0].key_count, 1);
    assert_eq!(snapshot.budgets[0].opening_micros, 600_000);
    assert_eq!(snapshot.budgets[0].grant_digest, digest.as_str());
    assert_eq!(snapshot.budgets[0].lifetime_spent_before_period_micros, 0);
    assert!(snapshot.budgets[0].historical_periods.is_empty());
    assert!(
        repository
            .read_key_budget_metadata_without_redis(Some(source), None)
            .is_err()
    );
    assert!(
        repository
            .for_workspace(common::workspace())
            .read_key_budget_metadata_without_redis(None, None)
            .unwrap()
            .budgets
            .is_empty()
    );
    server.operator_sql(&format!("DELETE FROM hiroute.key_budget_bindings WHERE workspace_id='{workspace}' AND source_id='{source}'"));
    assert!(
        repository
            .read_key_budget_metadata(Some(source), None, target, prefix)
            .is_err(),
        "source bindings must match their committed configuration witness"
    );
    let unbound = repository
        .read_key_budget_metadata(None, None, target, prefix)
        .unwrap();
    assert_eq!(
        unbound.budgets[0].key_count, 0,
        "an unbound persisted budget remains globally visible"
    );
    for (key, budget) in &snapshot.bindings {
        server.operator_sql(&format!("INSERT INTO hiroute.key_budget_bindings(workspace_id,source_id,key_id,budget_id) VALUES('{workspace}','{source}','{key}','{budget}')"));
    }
    assert!(
        repository
            .read_key_budget_metadata(Some(source), Some("cursor"), target, prefix)
            .is_err()
    );
    assert_eq!(
        repository
            .read_key_budget_metadata(Some("missing-source"), None, target, prefix)
            .err()
            .unwrap()
            .code,
        PortErrorCode::NotFound
    );
    assert!(
        repository
            .read_key_budget_metadata(Some(source), None, target, "other:")
            .is_err()
    );
    server.runtime().block_on(async {
        let pool = PgPool::open(server.config("runtime")).await.unwrap();
        let db = pool.get().await.unwrap();
        let permissions = db.query_one("SELECT has_column_privilege(current_user,$1,'grant_json','SELECT'),has_table_privilege(current_user,$1,'INSERT'),has_column_privilege(current_user,$1,'claimed','UPDATE'),has_function_privilege(current_user,$2,'EXECUTE'),has_database_privilege('hiroute_migrate',current_database(),'CREATE'),has_database_privilege(current_user,current_database(),'CREATE')", &[&format!("{companion}.quota_provision_grants"), &format!("{companion}.quota_lock_workspace(text)")]).await.unwrap();
        assert!(permissions.get::<_, bool>(0));
        for i in 1..6 { assert!(!permissions.get::<_, bool>(i)); }
    });
    let before = repository
        .compute_management_source(source)
        .unwrap()
        .unwrap();
    let mut after = before.clone();
    after.revision += 1;
    let mut changed = definition.clone();
    changed.revision += 1;
    changed.policy.amount_micros += 1;
    let plan = rename_plan(&before, after)
        .with_key_budgets(
            vec![KeyBudgetEditV1 {
                key: KeyBudgetSelectorV1::Saved {
                    key_id: snapshot.bindings.keys().next().unwrap().clone(),
                },
                assignment: KeyBudgetAssignmentV1::Configure {
                    budget_id: Some(changed.budget_id.clone()),
                    expected_revision: definition.revision,
                    display_name: changed.display_name.clone(),
                    policy: changed.policy.clone(),
                    initial_remaining_micros: None,
                },
            }],
            KeyBudgetMutationV1 {
                bindings_before: snapshot.bindings.clone(),
                bindings_after: snapshot.bindings.clone(),
                definitions_before: vec![definition.clone()],
                definitions_after: vec![changed.clone()],
                initial_remaining: Default::default(),
            },
        )
        .unwrap();
    let mut update = operation_from_plan(
        workspace,
        "budget-query-new-policy",
        repository.current_revisions(workspace).unwrap().target,
        plan,
    );
    apply(repository, &update);
    terminal(repository, &mut update, OperationState::Succeeded);
    let mut second = grant.clone();
    second.grant_id = format!("{}-second", grant.grant_id);
    second.budget_epoch = 2;
    second.period_id = "second-period".into();
    second.definition_digest = CanonicalDigest::of(&changed).unwrap();
    second.definition_owner_operation_id = update.operation_id.to_string();
    let period = hiroute_control_protocol::snapshots::KeySpendingBudgetV1 {
        definition: changed.clone(),
        budget_epoch: second.budget_epoch,
        period_id: second.period_id.clone(),
        expires_at_unix_ms: second.expires_at_unix_ms,
    };
    let second_address = period.ledger_address(workspace.as_str(), &second.control_epoch);
    let second_digest = CanonicalDigest::of(&second).unwrap();
    server.operator_sql(&format!("INSERT INTO hiroute.gateway_budget_periods(workspace_id,control_epoch,budget_id,definition_digest,budget_epoch,period_id,expires_at_ms) VALUES('{workspace}','{}','{}','{}',2,'second-period',{})", second.control_epoch, second.budget_id, second.definition_digest, second.expires_at_unix_ms));
    assert!(
        repository
            .read_key_budget_metadata(Some(source), None, target, prefix)
            .is_err(),
        "every published period requires its trusted provision authority"
    );
    server.operator_sql(&format!(r#"INSERT INTO "{companion}".quota_provision_grants(grant_id,workspace_id,redis_target,redis_prefix,ledger_address,grant_json,grant_digest,claimed) VALUES('{}','{workspace}','{target}','{prefix}','{second_address}',$budget_query${}$budget_query$,'{second_digest}',true)"#, second.grant_id, serde_json::to_string(&second).unwrap()));
    let multi = repository
        .read_key_budget_metadata(Some(source), None, target, prefix)
        .unwrap();
    assert_eq!(multi.budgets[0].budget.definition, changed);
    assert_eq!(multi.budgets[0].historical_periods.len(), 1);
    assert_eq!(
        multi.budgets[0].historical_periods[0].budget.definition,
        *definition
    );
    assert_eq!(
        multi.budgets[0].historical_periods[0].grant_digest,
        digest.as_str()
    );
    server.operator_sql(&format!("INSERT INTO hiroute.gateway_budget_periods(workspace_id,control_epoch,budget_id,definition_digest,budget_epoch,period_id,expires_at_ms) VALUES('{workspace}','{}','{}','{}',3,'second-period',{})", second.control_epoch, second.budget_id, second.definition_digest, second.expires_at_unix_ms));
    assert!(
        repository
            .read_key_budget_metadata(Some(source), None, target, prefix)
            .is_err(),
        "duplicate ledger locators cannot be counted twice"
    );
    server.operator_sql(&format!("DELETE FROM hiroute.gateway_budget_periods WHERE workspace_id='{workspace}' AND budget_epoch=3"));
    changed
}
