use super::*;
use serde_json::json;

#[allow(dead_code)]
pub(super) mod common {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/repository/common.rs"
    ));
}

pub(super) fn header_operation(
    workspace: &WorkspaceId,
    fingerprint: &CanonicalDigest,
) -> (OperationV1, SecretMutationV1) {
    let service: DecisionServiceV2 = serde_json::from_value(json!({
        "schema":"hiroute.decision-service/v2", "id":"decision/pg-header", "revision":1, "name":"PG header",
        "connection":{"kind":"native","provider":"openai","model":"synthetic-model","wire_protocol":"openai_decisions",
            "endpoint":"https://provider.example/v1/decisions","timeout_ms":3000,
            "authentication":{"kind":"independent","auth_header":{"name":"Authorization","value_secret_ref":"decision/header-key"}}}
    })).unwrap();
    let original = CredentialRefV1::new(
        "decision/header-key",
        "personal/default",
        "hirouted",
        "http-header",
        [],
        0,
    )
    .unwrap();
    let mutation =
        SecretMutationV1::upsert(original, 0, "input/header", Some(fingerprint.clone())).unwrap();
    let input = DecisionServiceOperationInputV2 {
        change: DecisionServiceChangeV2 {
            id: service.id.clone(),
            expected_revision: 0,
            service: Some(service),
            expected_source_revisions: vec![],
        },
        input_slot: Some("input/header".into()),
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
        vec![mutation.clone()],
        vec![],
        vec![],
    )
    .unwrap();
    (
        common::operation_from_plan(workspace, "header-authority", 0, plan),
        mutation,
    )
}

pub(super) fn source_operation(
    workspace: &WorkspaceId,
    fingerprint: &CanonicalDigest,
) -> (OperationV1, SecretMutationV1, ComputeManagementSourceV2) {
    let mut source = common::source("source/p0");
    source.authentication = GatewayAuthenticationSemanticsV1::Bearer;
    source.target.protocol_profile_id = "profile/responses".into();
    source.credentials = vec![ComputeManagedCredentialV2 {
        key_id: "key/p0".into(),
        credential: reference(1),
        fingerprint: fingerprint.clone(),
        ordinal: 0,
        enabled: true,
    }];
    source.validate().unwrap();
    let mutation =
        SecretMutationV1::upsert(reference(0), 0, "input/provider", Some(fingerprint.clone()))
            .unwrap();
    let spec = ChangeSpecV1 {
        schema_version: CHANGE_SPEC_SCHEMA_V1,
        command_id: "compute.connection.apply".into(),
        resource_id: Some(source.source_id.clone()),
        desired_state: json!({"schema":COMPUTE_MANAGEMENT_CHANGE_SCHEMA_V2}),
    };
    let plan = TransactionPlanV1::from_compute_management_planner(
        spec,
        None,
        source.clone(),
        vec![mutation.clone()],
    )
    .unwrap();
    (
        common::operation_from_plan(workspace, "source-authority", 0, plan),
        mutation,
        source,
    )
}

pub(super) fn decision_operation(
    workspace: &WorkspaceId,
    source: &ComputeManagementSourceV2,
) -> (OperationV1, SecretMutationV1) {
    let service: DecisionServiceV2 = serde_json::from_value(json!({
        "schema":"hiroute.decision-service/v2", "id":"decision/pg-shared", "revision":1, "name":"PG shared",
        "connection":{"kind":"native","provider":"openai","model":"synthetic-model","wire_protocol":"openai_decisions",
            "endpoint":"https://provider.example/v1/decisions","timeout_ms":3000,
            "authentication":{"kind":"shared_source","source_id":source.source_id,"source_lineage_digest":source.lineage_digest}}
    })).unwrap();
    let transition = register_decision_consumer(source, &service).unwrap();
    let mutation = transition.secrets[0].clone();
    let input = DecisionServiceOperationInputV2 {
        change: DecisionServiceChangeV2 {
            id: service.id.clone(),
            expected_revision: 0,
            service: Some(service),
            expected_source_revisions: vec![DecisionExpectedSourceRevisionV1 {
                source_id: source.source_id.clone(),
                revision: source.revision,
            }],
        },
        input_slot: None,
    };
    let spec = ChangeSpecV1 {
        schema_version: CHANGE_SPEC_SCHEMA_V1,
        command_id: "decision.connections.apply".into(),
        resource_id: Some(input.change.id.clone()),
        desired_state: serde_json::to_value(&input).unwrap(),
    };
    let control = json!({"decision_service_operation_v2":DecisionServiceOperationV2{schema:DECISION_SERVICE_OPERATION_SCHEMA_V2.into(),input,sources:vec![DecisionSourceMutationV1{before:transition.before,after:transition.after}]}});
    let plan = TransactionPlanV1::from_registered_typed_planner(
        spec,
        control,
        None,
        vec![mutation.clone()],
        vec![],
        vec![],
    )
    .unwrap();
    (
        common::operation_from_plan(workspace, "decision-authority", 1, plan),
        mutation,
    )
}

pub(super) fn replacement_operation(
    workspace: &WorkspaceId,
    source: &ComputeManagementSourceV2,
    request_path: &str,
    fingerprint: &CanonicalDigest,
) -> (OperationV1, SecretMutationV1) {
    let mut desired = source.clone();
    desired.revision += 1;
    desired.target.request_path = request_path.into();
    let destinations = desired.native_destinations().unwrap();
    let old = &source.credentials[0].credential;
    let proposed = CredentialRefV1::new(
        old.credential_id(),
        old.owner_scope(),
        old.subject(),
        old.purpose(),
        destinations.clone(),
        old.generation(),
    )
    .unwrap();
    let mutation = if fingerprint == &source.credentials[0].fingerprint {
        SecretMutationV1::rebind(old.clone(), destinations, fingerprint.clone()).unwrap()
    } else {
        SecretMutationV1::upsert(
            proposed.clone(),
            old.generation(),
            "input/replacement",
            Some(fingerprint.clone()),
        )
        .unwrap()
    };
    desired.credentials[0].credential = after_reference(&proposed, old.generation() + 1).unwrap();
    desired.credentials[0].fingerprint = fingerprint.clone();
    let spec = ChangeSpecV1 {
        schema_version: CHANGE_SPEC_SCHEMA_V1,
        command_id: "compute.connection.apply".into(),
        resource_id: Some(source.source_id.clone()),
        desired_state: json!({"schema":COMPUTE_MANAGEMENT_CHANGE_SCHEMA_V2}),
    };
    let plan = TransactionPlanV1::from_compute_management_planner(
        spec,
        Some(source),
        desired,
        vec![mutation.clone()],
    )
    .unwrap();
    (
        common::operation_from_plan(workspace, "replacement-authority", 1, plan),
        mutation,
    )
}

#[test]
fn native_replacement_uses_the_admitted_before_image_and_new_input() {
    let workspace = WorkspaceId::parse("enterprise/one").unwrap();
    let old = CanonicalDigest::of_bytes(b"previous");
    let new = CanonicalDigest::of_bytes(b"replacement");
    let (_, _, mut source) = source_operation(&workspace, &old);
    source.provenance = ComputeManagementProvenanceV2::Registered {
        connection_option_id: "option/native".into(),
        registry_version: "v1".into(),
        catalog_digest: CanonicalDigest::of_bytes(b"registry"),
    };
    let (operation, mutation) = replacement_operation(&workspace, &source, "/v2/responses", &new);
    let previous = authorize_mutation(&operation, &mutation, workspace.as_str(), Phase::Apply)
        .unwrap()
        .unwrap();
    assert_eq!(previous, source.credentials[0]);
    assert_ne!(
        previous.credential.allowed_destinations(),
        mutation.credential().allowed_destinations()
    );
    assert!(authorize_mutation(&operation, &mutation, "enterprise/two", Phase::Apply).is_err());

    let (reuse, rebind) = replacement_operation(&workspace, &source, "/v2/responses", &old);
    assert!(authorize_mutation(&reuse, &rebind, workspace.as_str(), Phase::Apply).is_err());
    assert!(authorize_mutation(&reuse, &rebind, workspace.as_str(), Phase::Activate).is_err());
    assert_eq!(
        authorize_mutation(&reuse, &rebind, workspace.as_str(), Phase::Observe)
            .unwrap()
            .unwrap(),
        source.credentials[0]
    );
}

#[test]
fn canonical_saved_header_operation_alone_admits_its_logical_reference() {
    let workspace = WorkspaceId::parse("enterprise/one").unwrap();
    let (operation, mutation) = header_operation(&workspace, &CanonicalDigest::of_bytes(b"header"));
    assert!(authorize_mutation(&operation, &mutation, workspace.as_str(), Phase::Apply).is_ok());
    assert!(authorize_mutation(&operation, &mutation, "enterprise/two", Phase::Apply).is_err());
    let other = SecretMutationV1::upsert(
        CredentialRefV1::new(
            "decision/other",
            "personal/default",
            "hirouted",
            "http-header",
            [],
            0,
        )
        .unwrap(),
        0,
        "input/header",
        mutation.fingerprint().cloned(),
    )
    .unwrap();
    assert!(authorize_mutation(&operation, &other, workspace.as_str(), Phase::Apply).is_err());
}

#[test]
fn shared_decision_operation_admits_only_its_registered_exact_rebind() {
    let workspace = WorkspaceId::parse("enterprise/one").unwrap();
    let fingerprint = CanonicalDigest::of_bytes(b"provider");
    let (initial, first, source) = source_operation(&workspace, &fingerprint);
    assert!(authorize_mutation(&initial, &first, workspace.as_str(), Phase::Apply).is_ok());
    let (operation, mutation) = decision_operation(&workspace, &source);
    assert!(authorize_mutation(&operation, &mutation, workspace.as_str(), Phase::Apply).is_ok());
    assert_eq!(mutation.expected_generation(), 1);
    let other = SecretMutationV1::rebind(
        mutation.credential().clone(),
        ["destination/forged".into()].into(),
        fingerprint,
    )
    .unwrap();
    assert!(authorize_mutation(&operation, &other, workspace.as_str(), Phase::Apply).is_err());
}
