use super::*;

pub(super) async fn query<T: DeserializeOwned>(
    session: &ProductSession,
    operation: &str,
    payload: &impl serde::Serialize,
) -> T {
    let response: MachineEnvelopeV2<T> = session
        .client
        .query(operation, operation, payload)
        .await
        .unwrap();
    assert!(
        response.error.is_none(),
        "{operation}: {:?}",
        response.error
    );
    response.data.expect("public operation data")
}

pub(super) async fn apply(
    session: &mut ProductSession,
    preview: ComputeSavePreviewV2,
    key: &str,
) -> Result<hiroute_product_session::session::ModelSaveAccepted, DesktopFailure> {
    let confirmation = session
        .prepare_model_save_confirmation(
            ComputeConnectionApplyRequestV1 {
                spec: preview.spec,
                accept_digest: preview.accept_digest,
                expected_revisions: preview.expected_revisions,
                idempotency_key: key.into(),
            },
            "en".into(),
        )
        .await?;
    assert!(
        !confirmation.requires_confirmation(),
        "policy-only save changes no existing credential"
    );
    session
        .finish_model_save_confirmation(confirmation, true)
        .await
}

pub(super) async fn save_native(
    session: &mut ProductSession,
    trap: &TcpListener,
    repository: &PgControlRepository,
    pg: &common::Fixture,
) -> String {
    let input = session
        .authority
        .register_model_input(zeroize::Zeroizing::new(
            "synthetic-native-budget-key".into(),
        ))
        .unwrap();
    let declared = |value: Value| json!({"value":value,"basis":"user_declared"});
    let models = ["budget-native-one", "budget-native-two"].map(|id| json!({
        "upstream_model_id":id,"display_name":id,"catalog_configuration_id":null,"membership":"user_declared",
        "capabilities":{"tool":declared(json!(true)),"vision":declared(json!(false)),"streaming":declared(json!(true)),
            "context_tokens":declared(json!(32768)),"max_output_tokens":declared(json!(4096)),
            "native_reasoning":declared(json!({"kind":"fixed","profile":"provider-default"}))}
    }));
    let request: NativeModelConnectionCheckRequestV1 = serde_json::from_value(json!({
        "input_candidate":input,"draft":{"candidate_ref":null,"lineage_ref":"lineage/native-budget-policy",
            "display_name":"Native policy fixture","existing_source_id":null,"expected_source_revision":null,
            "edit_revision":1,"check_id":"native-budget-policy-check","base_url":format!("http://{}",trap.local_addr().unwrap()),
            "base_kind":"api_root","request_path_override":null,"inventory_path_override":null,"protocol":"responses",
            "protocol_profile_id":"profile/custom/responses","protocol_profile_revision":1,"authentication":{"kind":"bearer"},
            "additional_endpoints":[],"configuration_revision":1,"models":models}
    })).unwrap();
    let snapshot: ComputeManagementSnapshotV2 = query(session, "ListCompute", &json!({})).await;
    protected_checks(session, &request, &snapshot.revisions, repository, pg, trap).await;
    // Use the released CLI's same-UID check wrapper. The independently scoped
    // protected checks above retain their own authority assertions.
    let checked: ModelConnectionCheckViewV1 = query(
        session,
        "TestComputeConnection",
        &ComputeConnectionTestRequestV1::Native { request },
    )
    .await;
    assert_eq!(checked.candidate.models.len(), 2);
    assert!(
        checked
            .candidate
            .models
            .iter()
            .all(|model| model.selectable)
    );
    let preview: ComputeSavePreviewV2 = query(session, "PreviewComputeSave", &json!({"change":{
        "schema":hiroute_application_api::COMPUTE_MANAGEMENT_CHANGE_SCHEMA_V2,"subject":{"kind":"candidate","candidate":checked.candidate.candidate},
        "expected_revisions":snapshot.revisions,"selected_model_refs":checked.candidate.models.iter().map(|model| &model.model_ref).collect::<Vec<_>>(),
        "intent":"save_ready","key_edits":[]
    }})).await;
    let saved = apply(session, preview, "native-budget-source-save")
        .await
        .unwrap();
    assert_eq!(saved.operation.state, "succeeded");
    let result = session
        .client
        .get_compute_save_result("native-budget-source-result", saved.operation)
        .await
        .unwrap();
    assert!(result.error.is_none(), "{:?}", result.error);
    let result = result.data.unwrap();
    assert_eq!(result.disposition, ComputeSaveDispositionV2::Saved);
    session.authority.release_model_input(&input).unwrap();
    result.source_id.unwrap()
}

async fn protected_checks(
    session: &ProductSession,
    request: &NativeModelConnectionCheckRequestV1,
    revisions: &RevisionSetV1,
    repository: &PgControlRepository,
    pg: &common::Fixture,
    trap: &TcpListener,
) {
    assert_ne!(repository.workspace(), &WorkspaceId::default());
    let foreign = repository.for_workspace(common::workspace());
    assert_ne!(foreign.workspace(), repository.workspace());
    let network_request = NativeModelConnectionCheckRequestV2 {
        request: request.clone(),
        network_edit: NativeNetworkEditV1 {
            expected_network_revision: 0,
            policy: NativeNetworkPolicyV1::Direct,
        },
    };
    let mut evidence = Vec::new();
    for (operation, payload) in [
        (
            CHECK_NATIVE_MODEL_CONNECTION_OPERATION_V1,
            serde_json::to_value(request).unwrap(),
        ),
        (
            CHECK_NATIVE_MODEL_CONNECTION_V2,
            serde_json::to_value(network_request).unwrap(),
        ),
    ] {
        let digest = CanonicalDigest::of(&payload).unwrap();
        let foreign_token = hiroute_product_session::random_id().unwrap();
        let expires = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
            + 60;
        foreign
            .grant_apply_capability(
                &CanonicalDigest::of_bytes(foreign_token.as_bytes()),
                "desktop",
                operation,
                &digest,
                revisions,
                expires,
            )
            .unwrap();
        let denied = session
            .client
            .call_typed::<Value>(LocalControlWireRequestV2 {
                schema_version: LOCAL_CONTROL_SCHEMA_V2,
                request_id: format!("foreign-{operation}"),
                operation_id: operation.into(),
                payload: payload.clone(),
                protected_grant: Some(ProtectedClientGrantV2 {
                    principal_kind: PrincipalKind::Desktop,
                    capability: foreign_token,
                }),
            })
            .await
            .unwrap();
        assert_eq!(
            denied.error.as_ref().map(|e| e.code),
            Some(ErrorCode::CapabilityDenied)
        );
        assert!(denied.data.is_none());
        assert_eq!(
            pending_connections(trap),
            0,
            "a foreign workspace grant must not reach the provider"
        );
        let token = session
            .authority
            .register_operation(&digest, revisions, operation)
            .unwrap();
        let wrong_principal = session
            .client
            .call_typed::<Value>(LocalControlWireRequestV2 {
                schema_version: LOCAL_CONTROL_SCHEMA_V2,
                request_id: format!("principal-{operation}"),
                operation_id: operation.into(),
                payload: payload.clone(),
                protected_grant: Some(ProtectedClientGrantV2 {
                    principal_kind: PrincipalKind::InteractiveUser,
                    capability: token.to_string(),
                }),
            })
            .await
            .unwrap();
        assert_eq!(
            wrong_principal.error.as_ref().map(|e| e.code),
            Some(ErrorCode::CapabilityDenied)
        );
        assert_eq!(pending_connections(trap), 0);
        let accepted = session
            .client
            .call_typed::<Value>(LocalControlWireRequestV2 {
                schema_version: LOCAL_CONTROL_SCHEMA_V2,
                request_id: format!("protected-{operation}"),
                operation_id: operation.into(),
                payload,
                protected_grant: Some(ProtectedClientGrantV2 {
                    principal_kind: PrincipalKind::Desktop,
                    capability: token.to_string(),
                }),
            })
            .await
            .unwrap();
        assert!(
            accepted.error.is_none(),
            "{operation}: {:?}",
            accepted.error
        );
        assert!(accepted.data.is_some());
        assert_eq!(
            pending_connections(trap),
            0,
            "declared no-inference checks must not send provider traffic"
        );
        evidence.push(json!({"operation":operation,"foreign_workspace":foreign.workspace(),"foreign_grant_error":denied.error,
            "wrong_principal_error":wrong_principal.error,"accepted_current_workspace":repository.workspace(),"result":accepted.data,"upstream_connections":0}));
    }
    pg.evidence(
        "t18-t29-protected-native-check-workspace.json",
        &json!({"workspace":repository.workspace(),"checks":evidence}),
    );
}

pub(super) fn budget_request(
    source: &ComputeManagementSourceV2,
    revisions: RevisionSetV1,
    definition: Option<&KeyBudgetDefinitionV1>,
    amount: u64,
) -> ComputeKeyBudgetSaveRequestV1 {
    serde_json::from_value(json!({"change":{"schema":COMPUTE_MANAGEMENT_CHANGE_SCHEMA_V3,"api_link":null,"default_preferences":{},"change":{
        "schema":hiroute_application_api::COMPUTE_MANAGEMENT_CHANGE_SCHEMA_V2,"subject":{"kind":"saved_source","source_id":source.source_id},
        "expected_revisions":revisions,"selected_model_refs":source.models.iter().map(|model| &model.model_ref).collect::<Vec<_>>(),
        "intent":"save_ready","key_edits":[]}},"network_edit":null,"key_budget_edits":[{
        "key":{"kind":"saved","key_id":source.credentials[0].key_id},"assignment":{"intent":"configure",
            "budget_id":definition.map(|v| &v.budget_id),"expected_revision":definition.map_or(0, |v| v.revision),
            "display_name":"Native API policy","policy":{"currency":"USD","amount_micros":amount,"renewal":null},"initial_remaining_micros":null}}]
    })).unwrap()
}

pub(super) async fn publish_plan(session: &mut ProductSession, source: &ComputeManagementSourceV2) {
    let editor: PlanEditorStateV2 = serde_json::from_value(json!({
        "schema":PLAN_EDITOR_SCHEMA_V2,"display_name":"Native policy route","purpose":"Preserve the published route during policy edits",
        "mode":"fixed_model","candidates":[{"binding_id":source.models[0].binding_id}],
        "smart":{"economy":[],"primary":[],"judgment":JudgmentSettingsV1::default(),"reselect_on_user_message":false,"classifier":{"kind":"local_rules"},"complex_keywords":[]},
        "free":{"candidates":[],"primary":[],"primary_fallback":false},"delegation_enabled":false,"requirements":{},
        "limits":{"maximum_attempts":1,"request_timeout_ms":30000,"attempt_timeout_ms":30000}
    })).unwrap();
    let input = serde_json::from_value(json!({"action":"publish","plan_id":null,"draft_id":"native-budget-plan",
        "expected_head_revision":null,"expected_draft_revision":null,"editor":editor,"language":"en"})).unwrap();
    let confirmation = session.preview_editor(input).await.unwrap();
    assert!(!confirmation.requires_confirmation());
    let result = session
        .finish_native_confirmation(confirmation, true)
        .await
        .unwrap();
    assert_eq!(result.state, "submitted");
    let accepted_id = result
        .operation
        .expect("the accepted Plan operation")
        .operation_id;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let operation: Value = query(
            session,
            "GetOperation",
            &OperationLookupV1 {
                operation_id: accepted_id.clone(),
                after_sequence: 0,
            },
        )
        .await;
        assert_eq!(
            operation["operation_id"].as_str(),
            Some(accepted_id.as_str())
        );
        let state: hiroute_domain::OperationState =
            serde_json::from_value(operation["state"].clone()).unwrap();
        if state == hiroute_domain::OperationState::Succeeded {
            break;
        }
        assert!(!state.is_terminal(), "Plan operation failed: {operation:?}");
        assert!(
            std::time::Instant::now() < deadline,
            "Plan operation did not finish: {operation:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

pub(super) fn same_source(before: &ComputeManagementSourceV2, after: &ComputeManagementSourceV2) {
    let mut expected = before.clone();
    expected.revision = after.revision;
    assert_eq!(
        &expected, after,
        "policy-only edits preserve model, credential, enabled state, endpoint and provenance"
    );
}

pub(super) fn same_routes(before: &Value, after: &Value) {
    for key in [
        "network",
        "preferences",
        "api_links",
        "native_routes",
        "plans",
        "plan_heads",
        "publication_heads",
        "publications",
        "bundles",
        "protected_materials",
    ] {
        assert_eq!(before[key], after[key], "budget policy changed {key}");
    }
}

pub(super) fn assert_no_credit(value: &Value) {
    assert_eq!(value["periods"], json!([]));
    for grant in value["financial_grants"].as_array().unwrap() {
        assert_eq!(grant["count"], 0);
    }
}

pub(super) fn assert_owner(
    value: &Value,
    operation: &str,
    definition: &KeyBudgetDefinitionV1,
    source: &ComputeManagementSourceV2,
) {
    assert_eq!(value["source_revision"], source.revision);
    assert_eq!(value["source_owner"], operation);
    let rows = value["definitions"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["owner_operation_id"], operation);
    assert_eq!(
        rows[0]["definition"],
        serde_json::to_value(definition).unwrap()
    );
    assert_eq!(
        rows[0]["definition_digest"],
        CanonicalDigest::of(definition).unwrap().as_str()
    );
    let op = value["operations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|op| op["operation_id"] == operation)
        .unwrap();
    assert_eq!(op["state"], "succeeded");
    assert_eq!(op["finalization_pending"], false);
    assert_eq!(op["activated"], true);
    assert_eq!(op["compensated"], false);
    assert_eq!(op["after_revision"], value["target_revision"]);
    assert_eq!(
        op["before_revision"].as_u64().unwrap() + 1,
        op["after_revision"].as_u64().unwrap()
    );
    assert_eq!(op["expected_revisions"]["target"], op["before_revision"]);
    let bindings = value["bindings"].as_array().unwrap();
    assert_eq!(bindings.len(), 1);
    assert_eq!(bindings[0]["budget_id"], definition.budget_id);
    assert_eq!(bindings[0]["source_id"], source.source_id);
    assert_eq!(bindings[0]["key_id"], source.credentials[0].key_id);
}

pub(super) async fn state(
    pg: &common::Fixture,
    repository: &PgControlRepository,
    source: &str,
) -> Value {
    // Diagnostic SELECTs use the actual owning schema; financial issuance may
    // be absent entirely. Never install an issuer merely to make a test pass.
    let pool = PgPool::open(pg.config("migrate")).await.unwrap();
    let db = pool.get().await.unwrap();
    let workspace = repository.workspace().as_str();
    let row = db.query_one("SELECT jsonb_build_object(
        'source_revision',s.revision,'source_owner',s.owner_operation_id,'target_revision',h.revision,
        'network',s.network_json,'preferences',s.preferences_json,'api_links',s.api_links_json,
        'definitions',(SELECT coalesce(jsonb_agg(jsonb_build_object('budget_id',d.budget_id,'definition',d.definition_json::jsonb,'definition_digest',d.definition_digest,'owner_operation_id',d.owner_operation_id) ORDER BY d.budget_id),'[]') FROM key_budget_definitions d WHERE d.workspace_id=s.workspace_id),
        'bindings',(SELECT coalesce(jsonb_agg(to_jsonb(b) ORDER BY b.key_id),'[]') FROM key_budget_bindings b WHERE b.workspace_id=s.workspace_id AND b.source_id=s.source_id),
        'operation_count',(SELECT count(*) FROM operations o WHERE o.workspace_id=s.workspace_id),
        'writer_claims',(SELECT coalesce(jsonb_agg(to_jsonb(w)),'[]') FROM writer_claim w WHERE w.workspace_id=s.workspace_id),
        'operations',(SELECT coalesce(jsonb_agg(jsonb_build_object('operation_id',o.operation_id,'state',o.state,'finalization_pending',o.finalization_pending,'expected_revisions',o.expected_revisions_json::jsonb,'before_revision',e.before_revision,'after_revision',e.after_revision,'activated',e.activated,'compensated',e.compensated) ORDER BY o.operation_id),'[]') FROM operations o JOIN control_effects e USING(operation_id) WHERE o.workspace_id=s.workspace_id),
        'periods',(SELECT coalesce(jsonb_agg(to_jsonb(p) ORDER BY p.budget_id),'[]') FROM gateway_budget_periods p WHERE p.workspace_id=s.workspace_id),
        'native_routes',(SELECT coalesce(jsonb_agg(to_jsonb(n) ORDER BY n.source_id,n.network_revision),'[]') FROM gateway_native_routes n WHERE n.workspace_id=s.workspace_id),
        'plans',(SELECT coalesce(jsonb_agg(to_jsonb(p) ORDER BY p.plan_id,p.content_revision),'[]') FROM plan_versions p WHERE p.workspace_id=s.workspace_id),
        'plan_heads',(SELECT coalesce(jsonb_agg(to_jsonb(p) ORDER BY p.plan_id),'[]') FROM plan_heads p WHERE p.workspace_id=s.workspace_id),
        'publication_heads',(SELECT coalesce(jsonb_agg(to_jsonb(p)),'[]') FROM publication_heads p WHERE p.workspace_id=s.workspace_id),
        'publications',(SELECT coalesce(jsonb_agg(to_jsonb(p) ORDER BY p.publication_revision),'[]') FROM gateway_publications p WHERE p.workspace_id=s.workspace_id),
        'bundles',(SELECT coalesce(jsonb_agg(to_jsonb(b) ORDER BY b.bundle_revision),'[]') FROM gateway_bundle_versions b WHERE b.workspace_id=s.workspace_id),
        'protected_materials',(SELECT coalesce(jsonb_agg(jsonb_build_object('kind',m.kind,'material_id',m.material_id,'generation',m.generation,'revoked',m.revoked) ORDER BY m.kind,m.material_id,m.generation),'[]') FROM gateway_protected_materials m WHERE m.workspace_id=s.workspace_id)
        )::text FROM compute_management_sources s JOIN workspace_revision_heads h USING(workspace_id) WHERE s.workspace_id=$1 AND s.source_id=$2", &[&workspace,&source]).await.unwrap();
    let mut value: Value = serde_json::from_str(&row.get::<_, String>(0)).unwrap();
    let tables = db.query("SELECT n.nspname FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE c.relname='quota_provision_grants' AND c.relkind='r' ORDER BY n.nspname", &[]).await.unwrap();
    let mut grants = Vec::new();
    for row in tables {
        let namespace: String = row.get(0);
        let sql = format!(
            "SELECT count(*) FROM \"{}\".quota_provision_grants WHERE workspace_id=$1",
            namespace.replace('"', "\"\"")
        );
        let count: i64 = db.query_one(&sql, &[&workspace]).await.unwrap().get(0);
        grants.push(json!({"schema":namespace,"count":count}));
    }
    value["financial_grants"] = json!(grants);
    value
}

pub(super) fn pending_connections(listener: &TcpListener) -> u64 {
    let mut count = 0;
    loop {
        match listener.accept() {
            Ok(_) => count += 1,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return count,
            Err(error) => panic!("independent Native listener failed: {error}"),
        }
    }
}
