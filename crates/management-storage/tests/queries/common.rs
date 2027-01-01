use super::*;

pub fn apply(repository: &PgControlRepository, operation: &OperationV1) -> OwnedEffectV1 {
    let permission = authorize(repository, operation, operation.operation_id.as_str());
    assert!(matches!(
        repository.begin_operation(operation, &permission).unwrap(),
        BeginOperationOutcome::Created
    ));
    repository
        .apply_control(
            &operation.operation_id,
            &operation.workspace_id,
            operation.expected_revisions.target,
            operation.plan.control(),
        )
        .unwrap()
}
pub fn price_plan(change: &SourcePriceChangeV2) -> TransactionPlanV1 {
    TransactionPlanV1::from_source_price_planner(ChangeSpecV1 {
        schema_version: CHANGE_SPEC_SCHEMA_V1,
        command_id: "prices.override.apply".into(),
        resource_id: Some(change.target.source_id.clone()),
        desired_state: serde_json::to_value(change).unwrap(),
    })
    .unwrap()
}
pub fn draft(workspace: &WorkspaceId) -> PlanDraftV1 {
    serde_json::from_value(json!({
        "schema": PLAN_DRAFT_SCHEMA_V1, "workspace_id": workspace,
        "draft_id":"draft/query", "revision":1,
        "editor": {"schema":PLAN_EDITOR_SCHEMA_V2,"display_name":"", "purpose":"",
          "mode":"fixed_model","candidates":[],"smart":{"economy":[],"primary":[],"judgment":JudgmentSettingsV1::default(),"reselect_on_user_message":false,"classifier":{"kind":"local_rules"},"complex_keywords":[]},
          "free":{"candidates":[],"primary":[],"primary_fallback":false},"delegation_enabled":false,
          "requirements":{},"limits":{"maximum_attempts":6,"request_timeout_ms":60000,"attempt_timeout_ms":30000}}
    })).unwrap()
}
pub fn draft_plan(draft: &PlanDraftV1, expected: Option<u64>) -> TransactionPlanV1 {
    let change = PlanDraftChangeV1 {
        schema: PLAN_DRAFT_CHANGE_SCHEMA_V1.into(),
        workspace_id: draft.workspace_id.clone(),
        draft_id: draft.draft_id.clone(),
        expected_revision: expected,
        action: PlanDraftActionV1::Save {
            draft: Box::new(draft.clone()),
        },
    };
    TransactionPlanV1::from_plan_draft_planner(ChangeSpecV1 {
        schema_version: CHANGE_SPEC_SCHEMA_V1,
        command_id: "routing.apply".into(),
        resource_id: Some(format!("plan-draft/{}", draft.draft_id)),
        desired_state: serde_json::to_value(change).unwrap(),
    })
    .unwrap()
}
pub fn content_plan(workspace: &WorkspaceId) -> TransactionPlanV1 {
    let mut publication: GatewayPublicationV1 = serde_json::from_slice(include_bytes!(
        "../../../../e2e/product/fixtures/routing/current-publication.v3.json"
    ))
    .unwrap();
    publication = publication.into_current().unwrap();
    publication.workspace_id = workspace.clone();
    publication.publication_revision = GatewayPublicationRevision::new(1).unwrap();
    let versions: Vec<_> = publication
        .plans
        .iter()
        .map(|compiled| {
            let legacy = PlanVersionV1::from_unversioned_compiled_recovery(
                workspace.clone(),
                compiled.clone(),
            )
            .unwrap();
            PlanVersionV1::new(workspace.clone(), legacy.configuration, legacy.compiled).unwrap()
        })
        .collect();
    publication.plan_heads = versions
        .iter()
        .map(|version| PlanHeadV1 {
            reference: version.reference.clone(),
            head_revision: version.reference.content_revision,
            model_alias: version.compiled.model_alias().clone(),
            status: PlanLifecycleV1::Enabled,
        })
        .collect();
    let version = versions[0].clone();
    let head = publication.plan_heads[0].clone();
    let spec = ChangeSpecV1 {
        schema_version: CHANGE_SPEC_SCHEMA_V1,
        command_id: "routing.apply".into(),
        resource_id: Some(format!("agent-plan/{}", version.reference.plan_id.as_str())),
        desired_state: json!({"schema":"hiroute.plan-content-change/v2","target":{"intent":"create","creation_key":"pg-contract"},"editor":version.configuration.editor(Some(head.model_alias.as_str().into())).unwrap(),"consumed_draft":null}),
    };
    let record = PublicationRecordV1::from_publication(workspace.clone(), &publication).unwrap();
    TransactionPlanV1::from_plan_content_planner(spec, version, head, None, None, record, None)
        .unwrap()
}

pub fn lifecycle_plan(
    workspace: &WorkspaceId,
    before: &PlanHeadV1,
    version: &PlanVersionV1,
    status: PlanLifecycleV1,
) -> TransactionPlanV1 {
    let initial = content_plan(workspace);
    let original: PublicationRecordV1 =
        serde_json::from_value(initial.external()[0].desired()["publication_record"].clone())
            .unwrap();
    let publication = original.verify_current().unwrap();
    let mut head = before.clone();
    head.head_revision += 1;
    head.status = status;
    let mut publication = if before.status == PlanLifecycleV1::Enabled {
        publication
    } else {
        publication
            .next_with_plan_lifecycle(GatewayPublicationRevision::new(2).unwrap(), before.clone())
            .unwrap()
    };
    if status == PlanLifecycleV1::Deleted {
        // Configured grants must be removed by their owner before a Plan can be deleted.
        let grants = publication
            .grants
            .iter()
            .filter(|grant| grant.permits_plan(&head.model_alias))
            .map(|grant| grant.grant_id.clone())
            .collect::<Vec<_>>();
        for grant in grants {
            publication = publication
                .next_without_access_grant(
                    GatewayPublicationRevision::new(publication.publication_revision.get() + 1)
                        .unwrap(),
                    &grant,
                )
                .unwrap();
        }
    }
    let digest = publication.digest().unwrap();
    let next = publication
        .next_with_plan_lifecycle(
            GatewayPublicationRevision::new(publication.publication_revision.get() + 1).unwrap(),
            head.clone(),
        )
        .unwrap();
    let record = PublicationRecordV1::from_publication(workspace.clone(), &next).unwrap();
    TransactionPlanV1::from_plan_content_planner(ChangeSpecV1{
        schema_version:CHANGE_SPEC_SCHEMA_V1,command_id:"routing.apply".into(),resource_id:Some(format!("agent-plan/{}",head.reference.plan_id.as_str())),
        desired_state:json!({"schema":"hiroute.plan-lifecycle-change/v1","plan_id":head.reference.plan_id,"expected_head_revision":before.head_revision,"status":status})
    },version.clone(),head,Some(before.clone()),None,record,Some(digest)).unwrap()
}
