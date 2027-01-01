use super::*;

fn record(revision: u64) -> DecisionServiceV2 {
    DecisionServiceV2 {
        schema: DecisionServiceSchemaV2::V2,
        id: "decision/enterprise-saved".into(),
        revision,
        name: format!("Saved revision {revision}"),
        connection: DecisionConnectionV2::Custom {
            endpoint: "https://decision.example/test".into(),
            timeout_ms: 3000,
            auth_header: None,
        },
    }
}

fn change(
    workspace: &WorkspaceId,
    key: &str,
    target: u64,
    expected: u64,
    service: Option<DecisionServiceV2>,
) -> OperationV1 {
    let input = DecisionServiceOperationInputV2 {
        change: DecisionServiceChangeV2 {
            id: record(1).id,
            expected_revision: expected,
            service,
            expected_source_revisions: vec![],
        },
        input_slot: None,
    };
    let spec = ChangeSpecV1 {
        schema_version: CHANGE_SPEC_SCHEMA_V1,
        command_id: "decision.connections.apply".into(),
        resource_id: Some(input.change.id.clone()),
        desired_state: serde_json::to_value(&input).unwrap(),
    };
    let control = json!({"decision_service_operation_v2":DecisionServiceOperationV2{schema:DECISION_SERVICE_OPERATION_SCHEMA_V2.into(),input,sources:vec![]}});
    let plan = TransactionPlanV1::from_registered_typed_planner(
        spec,
        control,
        None,
        vec![],
        vec![],
        vec![],
    )
    .unwrap();
    operation_from_plan(workspace, key, target, plan)
}

fn stage(repository: &PgControlRepository, operation: &OperationV1) -> PortResult<OwnedEffectV1> {
    let authorization = authorize(repository, operation, operation.operation_id.as_str());
    assert!(matches!(
        repository
            .begin_operation(operation, &authorization)
            .unwrap(),
        BeginOperationOutcome::Created
    ));
    repository.apply_control(
        &operation.operation_id,
        &operation.workspace_id,
        operation.expected_revisions.target,
        operation.plan.control(),
    )
}

#[test]
#[ignore = "requires an exclusive owned PostgreSQL fixture"]
fn real_pg_saved_decisions_commit_before_publication_exact_history_cas_and_delete() {
    let fixture = Fixture::load();
    fixture.bootstrap();
    let workspace = common::workspace();
    let repository = fixture.repository(workspace.clone());
    assert!(repository.active_publication(&workspace).unwrap().is_none());
    let mut first = change(&workspace, "saved-first", 0, 0, Some(record(1)));
    let effect = stage(&repository, &first).unwrap();
    assert!(
        repository
            .saved_decision_service(&record(1).id, 1)
            .unwrap()
            .is_none()
    );
    let mut premature = first.clone();
    premature.state = OperationState::Succeeded;
    assert!(
        repository.finish_operation(&mut premature).is_err(),
        "staged effect alone cannot grant saved authority"
    );
    repository.activate_control(&effect).unwrap();
    assert!(
        repository
            .saved_decision_service(&record(1).id, 1)
            .unwrap()
            .is_none(),
        "activation cannot expose a nonterminal saved record"
    );
    terminal(&repository, &mut first, OperationState::Succeeded);
    assert_eq!(
        repository.saved_decision_service(&record(1).id, 1).unwrap(),
        Some(DecisionServiceRecord::V2(record(1)))
    );
    assert!(
        repository.active_publication(&workspace).unwrap().is_none(),
        "saving a connection must not publish a route"
    );
    let foreign = repository.for_workspace(common::workspace());
    assert!(
        foreign
            .saved_decision_service(&record(1).id, 1)
            .unwrap()
            .is_none()
    );
    let reopened = fixture.repository(workspace.clone());
    assert_eq!(
        reopened.saved_decision_services().unwrap(),
        vec![DecisionServiceRecord::V2(record(1))]
    );
    let mut second = change(&workspace, "saved-second", 1, 1, Some(record(2)));
    let effect = stage(&reopened, &second).unwrap();
    reopened.activate_control(&effect).unwrap();
    terminal(&reopened, &mut second, OperationState::Succeeded);
    assert_eq!(
        reopened.saved_decision_service(&record(1).id, 1).unwrap(),
        Some(DecisionServiceRecord::V2(record(1)))
    );
    assert_eq!(
        reopened.saved_decision_service(&record(1).id, 2).unwrap(),
        Some(DecisionServiceRecord::V2(record(2)))
    );
    assert_eq!(
        reopened.saved_decision_services().unwrap(),
        vec![DecisionServiceRecord::V2(record(2))]
    );
    assert!(
        reopened
            .saved_decision_service(&record(1).id, 3)
            .unwrap()
            .is_none()
    );
    let mut stale = change(&workspace, "saved-stale", 2, 1, Some(record(2)));
    assert_eq!(
        stage(&reopened, &stale).unwrap_err().code,
        PortErrorCode::Conflict
    );
    terminal(&reopened, &mut stale, OperationState::RolledBack);
    let mut remove = change(&workspace, "saved-remove", 2, 2, None);
    let effect = stage(&reopened, &remove).unwrap();
    reopened.activate_control(&effect).unwrap();
    terminal(&reopened, &mut remove, OperationState::Succeeded);
    assert!(reopened.saved_decision_services().unwrap().is_empty());
    assert!(
        reopened
            .saved_decision_service(&record(1).id, 1)
            .unwrap()
            .is_none()
    );
    assert!(
        fixture
            .repository(workspace)
            .saved_decision_service(&record(1).id, 2)
            .unwrap()
            .is_none()
    );
}

#[path = "decisions/removal.rs"]
mod removal;
