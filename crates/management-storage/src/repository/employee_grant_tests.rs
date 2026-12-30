use super::*;
use crate::test_support as common;

fn baseline() -> GatewayPublicationV1 {
    let publication: GatewayPublicationV1 = serde_json::from_slice(include_bytes!(
        "../../../../e2e/product/fixtures/routing/current-publication.v3.json"
    ))
    .unwrap();
    publication.validate_current_contract().unwrap();
    publication
}
fn spec(publication: &GatewayPublicationV1) -> EmployeeGrantSpec {
    let plan = publication
        .published_agent_plans()
        .unwrap()
        .into_iter()
        .find(|plan| plan.active)
        .unwrap();
    EmployeeGrantSpec {
        workspace: publication.workspace_id.clone(),
        grant_id: "employee/t15".into(),
        protocol: *plan.supported_ingress.first().unwrap(),
        plans: [plan.agent_plan_id].into(),
        expected_publication_revision: publication.publication_revision,
        expected_generation: 0,
    }
}
#[test]
fn employee_scope_contains_only_exact_selected_published_plan_routes() {
    let publication = baseline();
    let mut input = spec(&publication);
    input.validate().unwrap();
    let material = AgentAccessGrantMaterial::from_csprng_entropy([5; 32]);
    let grant = desired(&input, &publication, material.sha256()).unwrap();
    assert_eq!(grant.generation, 1);
    assert!(grant.model_grant.consumer.is_none());
    assert!(!grant.model_grant.routes.is_empty());
    for route in grant.model_grant.routes.values() {
        assert!(
            matches!(route, AgentModelRouteV2::Plan { plan_id,.. } if input.plans.contains(plan_id))
        );
    }
    input.plans = [AgentPlanId::parse("plan/not-published").unwrap()].into();
    assert!(matches!(
        desired(&input, &publication, material.sha256()),
        Err(EmployeeGrantError::PlanUnavailable)
    ));
    input.grant_id = "agent-connection/foreign-owner".into();
    assert!(input.validate().is_err());
}

#[test]
fn employee_chat_cannot_add_an_unsupported_ingress_to_an_existing_plan() {
    let publication = baseline();
    let mut input = spec(&publication);
    input.protocol = AgentIngressProtocolV1::ChatCompletions;
    let material = AgentAccessGrantMaterial::from_csprng_entropy([5; 32]);
    input.validate().unwrap();
    assert!(matches!(
        desired(&input, &publication, material.sha256()),
        Err(EmployeeGrantError::PlanUnavailable)
    ));
}

#[test]
fn grant_receipt_preserves_record_and_gateway_payload_identities_without_bearer() {
    let publication = baseline();
    let input = spec(&publication);
    let material = AgentAccessGrantMaterial::from_csprng_entropy([5; 32]);
    let grant = desired(&input, &publication, material.sha256()).unwrap();
    let next = publication
        .next_with_access_grant(
            GatewayPublicationRevision::new(publication.publication_revision.get() + 1).unwrap(),
            grant.clone(),
        )
        .unwrap();
    let record = PublicationRecordV1::from_publication(input.workspace.clone(), &next).unwrap();
    let receipt = receipt(&record, &grant, false).unwrap();
    assert_eq!(receipt.publication_digest, record.digest);
    assert_eq!(
        receipt.gateway_publication_digest,
        record.gateway_snapshot().unwrap().payload_digest
    );
    assert_ne!(
        receipt.publication_digest.as_str(),
        receipt.gateway_publication_digest
    );
    let json = serde_json::to_string(&receipt).unwrap();
    assert!(!json.contains(std::str::from_utf8(material.expose()).unwrap()));
    assert!(!json.contains(material.sha256().as_str()));
}

#[test]
#[ignore = "requires an explicitly owned native PG fixture; run after unified implementation closes"]
fn actual_employee_publication_is_atomic_replayable_and_fenced_by_existing_owners() {
    let fixture = common::Fixture::load_native();
    let mut migrate = fixture.config("migrate");
    migrate.schema = format!(
        "employee_grant_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    fixture.operator_sql(&format!(
        "CREATE SCHEMA \"{}\" AUTHORIZATION hiroute_migrate",
        migrate.schema
    ));
    let runtime = fixture.runtime();
    runtime.block_on(async {
        PgPool::open(migrate.clone())
            .await
            .unwrap()
            .bootstrap_control_repository("hiroute_runtime")
            .await
            .unwrap();
    });
    drop(runtime);
    let mut serving = fixture.config("runtime");
    serving.schema = migrate.schema.clone();
    let repository =
        super::super::PgControlRepository::open(serving.clone(), baseline().workspace_id).unwrap();
    let publication = baseline();
    let input = spec(&publication);
    let original =
        PublicationRecordV1::from_publication(input.workspace.clone(), &publication).unwrap();
    repository.prepare_publication(&original, None).unwrap();
    repository
        .mark_publication_active(
            &input.workspace,
            original.publication_revision,
            &original.digest,
        )
        .unwrap();
    // Seed fixture control heads from these exact typed publication heads. The
    // issuer then uses the same strict current-head reader as normal management.
    let runtime = fixture.runtime();
    runtime.block_on(async {
        let pool = PgPool::open(migrate.clone()).await.unwrap(); let db = pool.get().await.unwrap();
        for head in &publication.plan_heads {
            db.execute(&format!("INSERT INTO \"{}\".plan_heads(workspace_id,plan_id,head_revision,head_json) VALUES($1,$2,$3,$4)",migrate.schema), &[&input.workspace.as_str(),&head.reference.plan_id.as_str(),&(head.head_revision as i64),&serde_json::to_string(head).unwrap()]).await.unwrap();
        }
    });
    drop(runtime);
    fixture.operator_sql(&format!("CREATE FUNCTION \"{s}\".fail_employee_activation() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.active_revision IS DISTINCT FROM OLD.active_revision THEN RAISE EXCEPTION 'owned publication fault'; END IF; RETURN NEW; END $$; CREATE TRIGGER employee_activation_fault BEFORE UPDATE ON \"{s}\".publication_heads FOR EACH ROW EXECUTE FUNCTION \"{s}\".fail_employee_activation();",s=migrate.schema));
    let material = AgentAccessGrantMaterial::from_csprng_entropy([5; 32]);
    let runtime = fixture.runtime();
    runtime.block_on(async {
        let pool = PgPool::open(serving.clone()).await.unwrap();
        assert!(
            pool.publish_employee_grant(&input, &material)
                .await
                .is_err()
        );
    });
    drop(runtime);
    assert_eq!(
        repository.active_publication(&input.workspace).unwrap(),
        Some(original.clone())
    );
    assert!(
        repository
            .prepared_publication(&input.workspace)
            .unwrap()
            .is_none()
    );
    fixture.operator_sql(&format!("DROP TRIGGER employee_activation_fault ON \"{s}\".publication_heads; DROP FUNCTION \"{s}\".fail_employee_activation();",s=migrate.schema));
    let runtime = fixture.runtime();
    runtime.block_on(async {
        let pool = PgPool::open(serving.clone()).await.unwrap();
        let issued = pool
            .publish_employee_grant(&input, &material)
            .await
            .unwrap();
        assert!(!issued.existing);
        assert_eq!(issued.generation, 1);
        let replay = pool
            .publish_employee_grant(&input, &material)
            .await
            .unwrap();
        assert!(replay.existing);
        assert_eq!(replay.publication_revision, issued.publication_revision);
        let wrong = AgentAccessGrantMaterial::from_csprng_entropy([6; 32]);
        assert!(matches!(
            pool.publish_employee_grant(&input, &wrong).await,
            Err(EmployeeGrantError::PublicationConflict)
        ));
    });
    drop(runtime);
    let active = repository
        .active_publication(&input.workspace)
        .unwrap()
        .unwrap();
    let current = active.verify_current().unwrap();
    assert_eq!(current.plans, publication.plans);
    for prior in &publication.grants {
        assert!(current.grants.contains(prior));
    }
    let grant = current
        .grants
        .iter()
        .find(|grant| grant.grant_id == input.grant_id)
        .unwrap();
    assert_eq!(grant.bearer_token_sha256, material.sha256());
    let mut mutation = common::operation(
        &input.workspace,
        "employee-owner-fence",
        0,
        None,
        common::source("employee-owner-source"),
    );
    let authorization = common::authorize(&repository, &mutation, "employee-owner-fence");
    repository
        .begin_operation(&mutation, &authorization)
        .unwrap();
    let mut next_input = input.clone();
    next_input.expected_publication_revision = active.publication_revision;
    next_input.expected_generation = 1;
    let runtime = fixture.runtime();
    runtime.block_on(async {
        let pool = PgPool::open(serving.clone()).await.unwrap();
        assert!(matches!(
            pool.publish_employee_grant(&next_input, &material).await,
            Err(EmployeeGrantError::ControlPending)
        ));
    });
    drop(runtime);
    mutation.transition(OperationState::RollingBack).unwrap();
    mutation.transition(OperationState::RolledBack).unwrap();
    repository.finish_operation(&mut mutation).unwrap();
    repository
        .complete_operation_finalization(&mutation)
        .unwrap();
    assert_eq!(
        repository.active_publication(&input.workspace).unwrap(),
        Some(active)
    );
    let runtime = fixture.runtime();
    let replacement = AgentAccessGrantMaterial::from_csprng_entropy([6; 32]);
    runtime.block_on(async {
        let pool = PgPool::open(serving).await.unwrap();
        assert!(matches!(
            pool.publish_employee_grant(&next_input, &material).await,
            Err(EmployeeGrantError::InvalidInput)
        ));
        let rotated = pool
            .publish_employee_grant(&next_input, &replacement)
            .await
            .unwrap();
        assert_eq!(rotated.generation, 2);
        assert!(!rotated.existing);
        assert!(
            pool.publish_employee_grant(&next_input, &replacement)
                .await
                .unwrap()
                .existing
        );
        assert!(matches!(
            pool.publish_employee_grant(&input, &material).await,
            Err(EmployeeGrantError::PublicationConflict)
        ));
    });
    drop(runtime);
    let latest = repository
        .active_publication(&input.workspace)
        .unwrap()
        .unwrap()
        .verify_current()
        .unwrap();
    let employee = latest
        .grants
        .iter()
        .find(|grant| grant.grant_id == input.grant_id)
        .unwrap();
    assert_eq!(employee.generation, 2);
    assert_eq!(employee.bearer_token_sha256, replacement.sha256());
    assert_ne!(employee.bearer_token_sha256, material.sha256());
}
