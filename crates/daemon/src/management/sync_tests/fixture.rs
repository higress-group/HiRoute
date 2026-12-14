use super::*;
use hiroute_application_api::{
    LOCAL_CONTROL_SCHEMA_V2, LocalControlRequestV2, PLAN_CONTENT_CHANGE_SCHEMA_V2, PrincipalV1,
};

pub fn apply(repository: &PgControlRepository, plan: TransactionPlanV1, key: &str) {
    let revisions = repository
        .current_revisions(repository.workspace())
        .unwrap();
    let mut operation =
        common::operation_from_plan(repository.workspace(), key, revisions.target, plan);
    operation.expected_revisions = revisions;
    let auth = common::authorize(repository, &operation, key);
    assert!(matches!(
        repository.begin_operation(&operation, &auth).unwrap(),
        BeginOperationOutcome::Created
    ));
    let effect = repository
        .apply_control(
            &operation.operation_id,
            repository.workspace(),
            operation.expected_revisions.target,
            operation.plan.control(),
        )
        .unwrap();
    repository.activate_control(&effect).unwrap();
    common::terminal(repository, &mut operation, OperationState::Succeeded);
}

pub fn source(
    store: &PgGatewaySnapshots,
    id: &str,
    generation: u64,
    before: Option<&ComputeManagementSourceV2>,
) -> ComputeManagementSourceV2 {
    let mut source = before.cloned().unwrap_or_else(|| common::source(id));
    if before.is_some() {
        source.revision += 1;
    }
    source.authentication = GatewayAuthenticationSemanticsV1::Bearer;
    let reference = CredentialRefV1::new(
        "key-t07",
        format!("source/{id}"),
        "hirouted",
        "provider-auth",
        source.native_destinations().unwrap(),
        generation,
    )
    .unwrap();
    let secret = ProtectedSecret::new(
        format!("t07-disposable-upstream-generation-{generation}").into_bytes(),
    )
    .unwrap();
    let fingerprint = store.credential_fingerprint(&secret).unwrap();
    source.credentials = vec![ComputeManagedCredentialV2 {
        key_id: "key-t07".into(),
        credential: reference.clone(),
        fingerprint: fingerprint.clone(),
        ordinal: 0,
        enabled: true,
    }];
    source.validate().unwrap();
    store
        .put_credential(&reference, &secret, before.map(|_| generation - 1), None)
        .unwrap();
    let old = CredentialRefV1::new(
        "key-t07",
        format!("source/{id}"),
        "hirouted",
        "provider-auth",
        source.native_destinations().unwrap(),
        generation - 1,
    )
    .unwrap();
    let mutation =
        SecretMutationV1::upsert(old, generation - 1, "slot/t07", Some(fingerprint)).unwrap();
    let spec = ChangeSpecV1 {
        schema_version: CHANGE_SPEC_SCHEMA_V1,
        command_id: "compute.connection.apply".into(),
        resource_id: Some(id.into()),
        desired_state: json!({"schema":COMPUTE_MANAGEMENT_CHANGE_SCHEMA_V2}),
    };
    let network = NativeSourceNetworkRecordV1::initial(&source).unwrap();
    let plan = TransactionPlanV1::from_compute_management_planner(
        spec,
        before,
        source.clone(),
        vec![mutation],
    )
    .unwrap()
    .with_source_network(NativeNetworkMutationV1 {
        schema: NATIVE_NETWORK_MUTATION_SCHEMA_V1.into(),
        before: before.map(|source| NativeSourceNetworkRecordV1::initial(source).unwrap()),
        after: Some(network),
    })
    .unwrap();
    apply(
        store.control_repository(),
        plan,
        &format!("source-{generation}"),
    );
    source
}

pub fn price(
    repository: &PgControlRepository,
    source: &ComputeManagementSourceV2,
    before: Option<SourcePriceOverrideV1>,
    rate: u64,
) -> SourcePriceOverrideV1 {
    let target = PriceTargetV1 {
        workspace_id: repository.workspace().clone(),
        source_id: source.source_id.clone(),
        source_identity_digest: source.lineage_digest.clone(),
        model_identity: PriceModelIdentityV1::LocalModel(source.models[0].model_ref.clone()),
        currency: "USD".into(),
        valuation_kind: PriceValuationKindV1::UsageEstimate,
    };
    let after = SourcePriceOverrideV1 {
        target: target.clone(),
        revision: before.as_ref().map_or(1, |value| value.revision + 1),
        setting: SourcePriceSettingV1::Set {
            rates: TokenRatesV1::from_legacy(rate, rate * 2),
        },
    };
    let change = SourcePriceChangeV2 {
        schema: SOURCE_PRICE_CHANGE_SCHEMA_V2.into(),
        target,
        binding_id: source.models[0].binding_id.clone(),
        expected_binding_revision: 1,
        expected_source_revision: source.revision,
        before,
        after: after.clone(),
    };
    let spec = ChangeSpecV1 {
        schema_version: CHANGE_SPEC_SCHEMA_V1,
        command_id: "prices.override.apply".into(),
        resource_id: Some(source.source_id.clone()),
        desired_state: serde_json::to_value(change).unwrap(),
    };
    apply(
        repository,
        TransactionPlanV1::from_source_price_planner(spec).unwrap(),
        &format!("price-{}", after.revision),
    );
    after
}

pub fn budget(
    store: &PgGatewaySnapshots,
    source: &ComputeManagementSourceV2,
) -> (
    ComputeManagementSourceV2,
    hiroute_control_protocol::snapshots::KeySpendingBudgetV1,
) {
    let mut after = source.clone();
    after.revision += 1;
    let spec = ChangeSpecV1 {
        schema_version: CHANGE_SPEC_SCHEMA_V1,
        command_id: "compute.connection.apply".into(),
        resource_id: Some(source.source_id.clone()),
        desired_state: json!({"schema":COMPUTE_MANAGEMENT_CHANGE_SCHEMA_V2}),
    };
    let base = TransactionPlanV1::from_compute_management_planner(
        spec,
        Some(source),
        after.clone(),
        vec![],
    )
    .unwrap();
    let key_id = &source.credentials[0].key_id;
    let budget_id = format!(
        "budget/{}",
        &CanonicalDigest::of(&(
            "hiroute.key-budget/v1",
            &source.source_id,
            key_id,
            &base.spec().desired_state,
        ))
        .unwrap()
        .as_str()[7..39]
    );
    let definition = KeyBudgetDefinitionV1 {
        budget_id: budget_id.clone(),
        revision: 1,
        display_name: "T07 expired spending period".into(),
        policy: KeyBudgetPolicyV1 {
            currency: "USD".into(),
            amount_micros: 1_000_000,
            renewal: None,
        },
    };
    let plan = base
        .with_key_budgets(
            vec![KeyBudgetEditV1 {
                key: KeyBudgetSelectorV1::Saved {
                    key_id: key_id.clone(),
                },
                assignment: KeyBudgetAssignmentV1::Configure {
                    budget_id: None,
                    expected_revision: 0,
                    display_name: definition.display_name.clone(),
                    policy: definition.policy.clone(),
                    initial_remaining_micros: Some(600_000),
                },
            }],
            KeyBudgetMutationV1 {
                bindings_before: BTreeMap::new(),
                bindings_after: BTreeMap::from([(key_id.clone(), budget_id.clone())]),
                definitions_before: vec![],
                definitions_after: vec![definition.clone()],
                initial_remaining: BTreeMap::from([(budget_id, 600_000)]),
            },
        )
        .unwrap();
    apply(store.control_repository(), plan, "t07-budget-configure");
    let period = hiroute_control_protocol::snapshots::KeySpendingBudgetV1 {
        definition,
        budget_epoch: 1,
        period_id: "t07-expired-period".into(),
        expires_at_unix_ms: 9_950,
    };
    (after, period)
}

pub fn dispatch(handle: &ManagementHandle, operation: &str, payload: Value) -> Value {
    let result = handle
        ._runtime
        .application()
        .dispatch(LocalControlRequestV2 {
            schema_version: LOCAL_CONTROL_SCHEMA_V2,
            request_id: format!("t07-{operation}"),
            principal: PrincipalV1::interactive_user(),
            operation_id: operation.into(),
            payload,
            protected_grant: None,
        });
    assert!(result.error.is_none(), "{result:?}");
    result.data.unwrap()
}

pub fn publish(handle: &ManagementHandle, source: &ComputeManagementSourceV2, key: &str) {
    let change = json!({"schema":PLAN_CONTENT_CHANGE_SCHEMA_V2,"target":{"intent":"create","creation_key":key},"editor":{"schema":PLAN_EDITOR_SCHEMA_V2,"display_name":key,"purpose":"T07 actual management publication","mode":"fixed_model","candidates":[{"binding_id":source.models[0].binding_id}],"smart":{"economy":[],"primary":[],"judgment":JudgmentSettingsV1::default(),"reselect_on_user_message":false,"classifier":{"kind":"local_rules"},"complex_keywords":[]},"free":{"candidates":[],"primary":[],"primary_fallback":false},"delegation_enabled":false,"requirements":{},"limits":{"maximum_attempts":1,"request_timeout_ms":30000,"attempt_timeout_ms":30000}},"consumed_draft":null});
    let preview = dispatch(handle, "PreviewAgentPlanChange", json!({"change":change}));
    let result = dispatch(
        handle,
        "ApplyAgentPlanChange",
        json!({"change":change,"accept_digest":preview["change_digest"],"expected_revisions":preview["expected_revisions"],"idempotency_key":key}),
    );
    assert_eq!(result["state"], "succeeded");
}

/// Trusted integration adapter grants the actual compiled publication. Grant
/// provisioning UI and native Agent installation are outside the T07 contract.
pub fn grant(repository: &PgControlRepository) {
    let before = repository
        .active_publication(repository.workspace())
        .unwrap()
        .unwrap();
    let publication = before.verify_current().unwrap();
    let plan_id = publication.plans.last().unwrap().agent_plan_id().clone();
    let selection = AgentModelSelectionV2::CodexDefault {
        native_model_mode: CodexNativeModelModeV2::PreserveAvailable,
        fixed_models: vec![],
        allowed_plan_ids: [plan_id.clone()].into(),
        default_selection: AgentModelDefaultSelectionV2::Plan { plan_id },
    };
    let grant = GatewayAccessGrantV1::new(
        "t07-access",
        before.publication_revision.get(),
        CanonicalDigest::of_bytes(b"t07-private-client-key"),
        AgentIngressProtocolV1::Responses,
        AgentModelGrantV2::derive(
            AgentIngressProtocolV1::Responses,
            &selection,
            &publication,
            &BTreeMap::new(),
        )
        .unwrap(),
    )
    .unwrap();
    let next = publication
        .next_with_access_grant(
            GatewayPublicationRevision::new(before.publication_revision.get() + 1).unwrap(),
            grant,
        )
        .unwrap();
    let record =
        PublicationRecordV1::from_publication(repository.workspace().clone(), &next).unwrap();
    repository
        .prepare_publication(&record, Some(before.publication_revision))
        .unwrap();
    repository
        .mark_publication_active(
            repository.workspace(),
            record.publication_revision,
            &record.digest,
        )
        .unwrap();
}
