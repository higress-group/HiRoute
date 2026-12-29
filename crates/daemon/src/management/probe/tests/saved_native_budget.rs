//! Normal Native source policy edits must reach PG without issuing execution credit.
use super::common;
use hiroute_application_api::*;
use hiroute_domain::*;
use hiroute_management_storage::{PgPool, repository::PgControlRepository};
use hiroute_product_session::{HostAuthority, ProductSession, failure::DesktopFailure};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::{net::TcpListener, sync::Arc, time::Duration};

mod fixture;
use fixture::*;

#[test]
#[ignore = "requires an exclusive owned real PG and isolated actual management authority"]
fn saved_native_key_policy_uses_public_preview_and_apply_without_minting_credit() {
    const NAME: &str = "management::probe::tests::saved_native_budget::saved_native_key_policy_uses_public_preview_and_apply_without_minting_credit";
    if crate::test_support::isolated_ignored_agent_home(NAME) {
        return;
    }
    run_fixture(false);
}

#[cfg(unix)]
#[test]
#[ignore = "requires exclusive owned PG and loopback synthetic models"]
fn online_model_test_uses_saved_binding_and_client_key() {
    const NAME: &str = "management::probe::tests::saved_native_budget::online_model_test_uses_saved_binding_and_client_key";
    if !crate::test_support::isolated_ignored_agent_home(NAME) {
        run_fixture(true);
    }
}

fn run_fixture(online: bool) {
    let pg = common::Fixture::load_native();
    pg.bootstrap();
    pg.runtime().block_on(async {
        PgPool::open(pg.config("migrate"))
            .await
            .unwrap()
            .bootstrap_gateway_sync("hiroute_runtime")
            .await
            .unwrap();
    });
    let workspace = common::workspace();
    let repository = pg.repository(workspace.clone());
    let directory = crate::test_support::private_tempdir();
    let root = directory.path().canonicalize().unwrap();
    let assets = root.join("assets");
    std::fs::create_dir(&assets).unwrap();
    std::fs::write(assets.join("index.html"), "T18 T29 saved Native policy").unwrap();
    let diagnostics = Arc::new(crate::classifier_diagnostic::tests::diagnostics(&root));
    let mut management = crate::management::start_management(
        pg.config("runtime"),
        workspace.clone(),
        &root.join("storage"),
        &root.join("run"),
        assets,
        diagnostics.clone(),
        crate::management::ManagementStartOptions {
            probe: Some(crate::management::ManagementProbeConfig::new(
                hiroute_management_storage::snapshot::SnapshotProtectionKey::new(
                    ProtectedSecret::new(vec![73; 32]).unwrap(),
                )
                .unwrap(),
                crate::management::GatewaySyncPolicy {
                    manifest_ttl_ms: 30_000,
                    credential_ttl_ms: 30_000,
                    hmac_ttl_ms: 30_000,
                    refresh_ahead_ms: 100,
                    issuance_skew_ms: 0,
                    deletion_page_size: 2,
                },
            )),
            ..Default::default()
        },
    )
    .unwrap();
    let client = hiroute_client_core::Client::in_process(
        "console",
        Arc::new(crate::control::InProcessControl {
            daemon: management.control.daemon.clone(),
            budgets: management.control.budgets.clone(),
        }),
    );
    let mut session = ProductSession::new(client, management._runtime.authority());
    // Only the online test arms a responder, and only for explicit test actions.
    let trap = TcpListener::bind("127.0.0.1:0").unwrap();
    trap.set_nonblocking(true).unwrap();
    let evidence = pg.runtime().block_on(async {
        let source_id = save_native(&mut session, &trap, &repository, &pg).await;
        let original = repository.compute_management_source(&source_id).unwrap().unwrap();
        let empty: ComputeKeyBudgetsResultV1 = query(&session, "GetComputeKeyBudgets", &ComputeKeyBudgetsQueryV1 {
            source_id: Some(source_id.clone()), cursor: None,
        }).await;
        assert_eq!(empty.source_id.as_deref(), Some(source_id.as_str()));
        assert!(empty.bindings.is_empty() && empty.budgets.is_empty() && empty.next_cursor.is_none());
        for (source, cursor, expected) in [
            (Some("source/missing".into()), None, ErrorCode::ResourceNotFound),
            (Some(source_id.clone()), Some("budget/cursor".into()), ErrorCode::InvalidArguments),
        ] {
            let response: MachineEnvelopeV2<ComputeKeyBudgetsResultV1> = session.client.query(
                "GetComputeKeyBudgets", "budget-query-rejection", &ComputeKeyBudgetsQueryV1 { source_id: source, cursor },
            ).await.unwrap();
            assert_eq!(response.error.as_ref().map(|e| e.code), Some(expected));
            assert!(response.data.is_none());
        }

        assert!(original.provenance.is_native());
        assert_eq!(original.state, MaterializationState::Ready);
        assert_eq!(original.models.len(), 2);
        assert_eq!(original.credentials.len(), 1);
        publish_plan(&mut session, &original).await;
        let publication = repository.active_publication(&workspace).unwrap().unwrap();
        let baseline = state(&pg, &repository, &source_id).await;
        assert!(!baseline["plans"].as_array().unwrap().is_empty());
        assert!(!baseline["publications"].as_array().unwrap().is_empty());
        assert_no_credit(&baseline);
        assert_eq!(pending_connections(&trap), 0);
        #[cfg(unix)]
        if online {
            crate::console::exercise_online_test(&management._runtime, &trap, &original, false);
            assert_eq!(state(&pg, &repository, &source_id).await, baseline);
        }
        let rejected = reject_mixed_changes(&session, &original).await;
        assert_eq!(state(&pg, &repository, &source_id).await, baseline, "rejected mixed edits do not acquire a writer or change configuration");

        let revisions = repository.current_revisions(&workspace).unwrap();
        let request = budget_request(&original, revisions.clone(), None, 1_000_000);
        let preview: ComputeSavePreviewV2 = query(&session, "PreviewComputeKeyBudgets", &request).await;
        assert_eq!(preview.expected_revisions, revisions);
        assert_eq!(preview.spec.desired_state["schema"], COMPUTE_MANAGEMENT_CHANGE_SCHEMA_V6);
        assert_eq!(state(&pg, &repository, &source_id).await, baseline, "preview writes no PG configuration or credit");
        let repeat = ComputeConnectionApplyRequestV1 {
            spec: preview.spec.clone(), accept_digest: preview.accept_digest.clone(),
            expected_revisions: preview.expected_revisions.clone(), idempotency_key: "native-policy-create".into(),
        };
        let saved = apply(&mut session, preview, "native-policy-create").await.unwrap();
        assert_eq!(saved.operation.state, "succeeded");
        let configured = repository.compute_management_source(&source_id).unwrap().unwrap();
        same_source(&original, &configured);
        assert_eq!(configured.revision, original.revision + 1);
        #[cfg(unix)]
        if online {
            crate::console::exercise_online_test(&management._runtime, &trap, &configured, true);
        }
        let bindings = repository.key_budget_bindings(&source_id).unwrap();
        assert_eq!(bindings.len(), 1);
        let budget_id = &bindings[&original.credentials[0].key_id];
        let definition = repository.key_budget_definition(budget_id).unwrap().unwrap();
        assert_eq!(definition.revision, 1);
        assert_eq!(definition.policy.amount_micros, 1_000_000);
        let committed = state(&pg, &repository, &source_id).await;
        assert_owner(&committed, &saved.operation.operation_id, &definition, &configured);
        assert_no_credit(&committed);
        let unknown: MachineEnvelopeV2<ComputeKeyBudgetsResultV1> = session.client.query(
            "GetComputeKeyBudgets", "budget-has-no-published-account", &ComputeKeyBudgetsQueryV1 {
                source_id: Some(source_id.clone()), cursor: None,
            },
        ).await.unwrap();
        assert_eq!(unknown.error.as_ref().map(|e| e.code), Some(ErrorCode::DaemonUnavailable));
        assert!(unknown.data.is_none(), "an unprovisioned allowance must not appear as zero or policy credit");

        same_routes(&baseline, &committed);
        let replay = session.client.apply_compute_save("native-policy-repeat", repeat).await.unwrap();
        assert!(replay.error.is_none(), "{:?}", replay.error);
        assert_eq!(replay.operation.unwrap().operation_id, saved.operation.operation_id);
        assert_eq!(state(&pg, &repository, &source_id).await, committed, "same-workspace retry returns the exact operation without a second effect");

        // These are two real public previews at the same head, not a fabricated
        // stale revision. The second successful writer invalidates the first.
        let revisions = repository.current_revisions(&workspace).unwrap();
        let stale: ComputeSavePreviewV2 = query(&session, "PreviewComputeKeyBudgets", &budget_request(
            &configured, revisions.clone(), Some(&definition), 3_000_000,
        )).await;
        let winner: ComputeSavePreviewV2 = query(&session, "PreviewComputeKeyBudgets", &budget_request(
            &configured, revisions, Some(&definition), 2_000_000,
        )).await;
        assert_eq!(stale.expected_revisions, winner.expected_revisions);
        let updated = apply(&mut session, winner, "native-policy-winner").await.unwrap();
        assert_eq!(updated.operation.state, "succeeded");
        let current = repository.compute_management_source(&source_id).unwrap().unwrap();
        same_source(&original, &current);
        assert_eq!(current.revision, configured.revision + 1);
        let current_definition = repository.key_budget_definition(budget_id).unwrap().unwrap();
        assert_eq!(current_definition.revision, 2);
        assert_eq!(current_definition.policy.amount_micros, 2_000_000);
        let before_stale = state(&pg, &repository, &source_id).await;
        assert_owner(&before_stale, &updated.operation.operation_id, &current_definition, &current);
        assert_no_credit(&before_stale);
        same_routes(&baseline, &before_stale);
        let stale_result = apply(&mut session, stale, "native-policy-stale").await;
        assert_eq!(backend_code(&stale_result), Some(ErrorCode::RevisionConflict));
        assert_eq!(state(&pg, &repository, &source_id).await, before_stale, "stale apply cannot replace the winner or mint credit");
        assert_eq!(pending_connections(&trap), 0);
        let unchanged_publication = repository.active_publication(&workspace).unwrap().unwrap();
        assert_eq!(unchanged_publication.bytes, publication.bytes);
        assert_eq!(unchanged_publication.digest, publication.digest);
        assert_eq!(unchanged_publication.publication_revision, publication.publication_revision);
        json!({"scope":"real owned native PG, actual management host and normal ProductSession/public Control; no Gateway/Redis execution",
            "workspace":workspace,"source_id":source_id,"configured_operation":saved.operation,"updated_operation":updated.operation,
            "definition":current_definition,"baseline":baseline,"configured":committed,"updated":before_stale,
            "rejected_mixed_changes":rejected,"stale_apply_error":"REVISION_CONFLICT","upstream_tcp_connections":0,
            "models_keys_network_and_routes_preserved":true,"financial_grants_and_periods_created":false,
            "redis_configured":false,"redis_execution_balance_not_exercised":true})
    });
    management.shutdown();
    management.join(Duration::from_secs(5)).unwrap();
    diagnostics.shutdown();
    if !online {
        pg.evidence("t18-t29-saved-native-budget-policy.json", &evidence);
    }
}

async fn reject_mixed_changes(
    session: &ProductSession,
    source: &ComputeManagementSourceV2,
) -> Value {
    let snapshot: ComputeManagementSnapshotV2 = query(session, "ListCompute", &json!({})).await;
    let request =
        serde_json::to_value(budget_request(source, snapshot.revisions, None, 9_000_000)).unwrap();
    let key = &source.credentials[0];
    let mut evidence = Vec::new();
    for (label, path, value) in [
        (
            "enable_state",
            "/change/change/intent",
            json!("save_disabled"),
        ),
        (
            "candidate_subject",
            "/change/change/subject",
            json!({"kind":"candidate","candidate":{"candidate_ref":source.last_candidate_ref,"candidate_revision":source.last_candidate_revision}}),
        ),
        (
            "model_selection",
            "/change/change/selected_model_refs",
            json!([source.models[0].model_ref]),
        ),
        (
            "model_order",
            "/change/change/selected_model_refs",
            json!([source.models[1].model_ref, source.models[0].model_ref]),
        ),
        (
            "key_enabled",
            "/change/change/key_edits",
            json!([{"action":"set_enabled","key_id":key.key_id,"expected_generation":key.credential.generation(),"enabled":false}]),
        ),
        (
            "network",
            "/network_edit",
            json!({"expected_network_revision":1,"policy":{"mode":"direct"}}),
        ),
        ("api_link", "/change/api_link", json!({"intent":"remove"})),
        (
            "defaults",
            "/change/default_preferences",
            json!({(source.models[0].binding_id.clone()):{"vision":{"intent":"custom","value":true}}}),
        ),
        (
            "initial_credit",
            "/key_budget_edits/0/assignment/initial_remaining_micros",
            json!(500_000),
        ),
    ] {
        let mut mixed = request.clone();
        set_field(&mut mixed, path, value);
        // Deserialize first so malformed test JSON cannot masquerade as a
        // business guard rejecting an otherwise well-formed public request.
        let typed: ComputeKeyBudgetSaveRequestV1 = serde_json::from_value(mixed).unwrap();
        let response: MachineEnvelopeV2<ComputeSavePreviewV2> = session
            .client
            .query("PreviewComputeKeyBudgets", label, &typed)
            .await
            .unwrap();
        assert_eq!(
            response.error.as_ref().map(|v| v.code),
            Some(ErrorCode::InvalidArguments),
            "{label}: {:?}",
            response.error
        );
        assert!(response.data.is_none());
        assert!(response.operation.is_none());
        evidence.push(json!({"kind":label,"error":response.error}));
    }
    // The Apply owner must repeat its policy-only guard rather than relying on
    // a client having called the dedicated Preview leaf. Keep the original
    // digest: these requests must fail as invalid mixed intent before ordinary
    // digest mismatch handling, with no writer admission.
    let preview: ComputeSavePreviewV2 = query(session, "PreviewComputeKeyBudgets", &request).await;
    for (label, path, value) in [
        (
            "apply_enable_state",
            "/change/change/intent",
            json!("save_disabled"),
        ),
        (
            "apply_model_selection",
            "/change/change/selected_model_refs",
            json!([source.models[0].model_ref]),
        ),
        (
            "apply_key_enabled",
            "/change/change/key_edits",
            json!([{"action":"set_enabled","key_id":key.key_id,"expected_generation":key.credential.generation(),"enabled":false}]),
        ),
        (
            "apply_api_link",
            "/change/api_link",
            json!({"intent":"remove"}),
        ),
        (
            "apply_defaults",
            "/change/default_preferences",
            json!({(source.models[0].binding_id.clone()):{"vision":{"intent":"custom","value":true}}}),
        ),
        (
            "apply_initial_credit",
            "/key_budget_edits/0/assignment/initial_remaining_micros",
            json!(500_000),
        ),
    ] {
        let mut spec = preview.spec.clone();
        set_field(&mut spec.desired_state, path, value);
        let response = session
            .client
            .apply_compute_save(
                label,
                ComputeConnectionApplyRequestV1 {
                    spec,
                    accept_digest: preview.accept_digest.clone(),
                    expected_revisions: preview.expected_revisions.clone(),
                    idempotency_key: label.into(),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            response.error.as_ref().map(|v| v.code),
            Some(ErrorCode::InvalidArguments),
            "{label}: {:?}",
            response.error
        );
        assert!(response.operation.is_none());
        evidence.push(json!({"kind":label,"error":response.error}));
    }
    Value::Array(evidence)
}

fn set_field(value: &mut Value, path: &str, replacement: Value) {
    let (parent, key) = path.rsplit_once('/').unwrap();
    value
        .pointer_mut(parent)
        .unwrap()
        .as_object_mut()
        .unwrap()
        .insert(key.into(), replacement);
}

fn backend_code<T>(result: &Result<T, DesktopFailure>) -> Option<ErrorCode> {
    match result {
        Err(DesktopFailure::Backend { envelope }) => {
            envelope.error.as_ref().map(|error| error.code)
        }
        _ => None,
    }
}
