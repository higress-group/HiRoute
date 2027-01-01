//! Normal saved-service authoring and diagnosis through a real management host.
use super::common;
use crate::classifier_diagnostic::tests::{diagnostics, server_on_listener, service};
use hiroute_application_api::{DecisionFailureCodeV2, DecisionTestOutcomeV2, ErrorCode};
use hiroute_application_api::{DecisionServiceChangeV2, DecisionServiceTestRequestV2};
use hiroute_domain::{CanonicalDigest, DecisionServiceRecord};
use hiroute_domain::{DecisionConnectionV2, PublicationRepositoryPort};
use hiroute_management_storage::{
    PgPool,
    snapshot::{PgGatewaySnapshots, SnapshotProtectionKey},
};
use hiroute_product_session::{ProductSession, failure::DesktopFailure};
use serde_json::json;
use std::{net::TcpListener, sync::Arc, time::Duration};

#[test]
#[ignore = "requires an exclusive owned real PG and isolated actual management authority"]
fn saved_exact_service_probes_before_publication_and_revocation_blocks_outbound() {
    const NAME: &str = "management::probe::tests::saved_management::saved_exact_service_probes_before_publication_and_revocation_blocks_outbound";
    if crate::test_support::isolated_ignored_agent_home(NAME) {
        return;
    }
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
    let key =
        SnapshotProtectionKey::new(hiroute_domain::ProtectedSecret::new(vec![61; 32]).unwrap())
            .unwrap();
    let store = PgGatewaySnapshots::open(repository.clone(), key.clone()).unwrap();
    store.initialize_workspace().unwrap();
    assert!(repository.active_publication(&workspace).unwrap().is_none());
    let directory = crate::test_support::private_tempdir();
    let root = directory.path().canonicalize().unwrap();
    let assets = root.join("assets");
    std::fs::create_dir(&assets).unwrap();
    std::fs::write(assets.join("index.html"), "T21 saved service probe").unwrap();
    let diagnostics = Arc::new(diagnostics(&root));
    let mut management = crate::management::start_management(
        pg.config("runtime"),
        workspace.clone(),
        &root.join("storage"),
        &root.join("run"),
        assets,
        diagnostics.clone(),
        crate::management::ManagementStartOptions {
            probe: Some(crate::management::ManagementProbeConfig::new(
                key,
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
    // Keep the exact saved endpoint observable before starting any responder.
    // A wrong-digest call must not create even one pending upstream connection.
    let rejected_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    rejected_listener.set_nonblocking(true).unwrap();
    let endpoint = format!(
        "http://{}/v1/decisions",
        rejected_listener.local_addr().unwrap()
    );
    let DecisionServiceRecord::V2(mut desired) = service(&endpoint) else {
        unreachable!()
    };
    desired.revision = 1;
    let evidence = pg.runtime().block_on(async {
        session.save_decision_service_v2(DecisionServiceChangeV2 {
            id: desired.id.clone(), expected_revision: 0, service: Some(desired), expected_source_revisions: vec![],
        }, Some(zeroize::Zeroizing::new("synthetic-management-probe-secret".into()))).await.unwrap();
        let saved = repository.saved_decision_service("decision/probe", 1).unwrap().unwrap();
        let digest = CanonicalDigest::of(&saved).unwrap();
        let mut query = DecisionServiceTestRequestV2 { id: saved.id().into(), revision: 1, expected_configuration_digest: CanonicalDigest::of_bytes(b"wrong-configuration") };
        let rejected = session.test_decision_service_v3(query.clone()).await;
        let denied_connections = pending_connections(&rejected_listener);
        let negative_evidence = json!({
            "scope":"normal ProductSession V3 wrong-digest result and independent exact-endpoint listener",
            "saved_configuration_digest":digest,
            "requested_configuration_digest":query.expected_configuration_digest,
            "result":rejected.as_ref().ok(),
            "transport_error":rejected.is_err(),
            "upstream_connections":denied_connections,
        });
        eprintln!("T21 wrong_digest_evidence={negative_evidence}");
        pg.evidence("t21-saved-prepublication-wrong-digest.json", &negative_evidence);
        let rejected = rejected.expect("released V3 reports a structured rejected diagnostic");
        assert_eq!(rejected.check.outcome, DecisionTestOutcomeV2::Failed);
        assert_eq!(rejected.check.failure_code, Some(DecisionFailureCodeV2::DecisionRevisionConflict));
        assert_eq!(rejected.check.tested_configuration_digest, digest);
        assert!(rejected.check.duration_millis.is_none());
        assert!(rejected.check.tested_credential_state_revision.is_none());
        assert!(rejected.network.is_none());
        assert!(rejected.failure.is_none());
        assert!(rejected.decision_failure.is_none());
        assert_eq!(denied_connections, 0, "a rejected configuration must not reach its saved upstream");
        let (served_endpoint, upstream) = server_on_listener(rejected_listener, "management_saved_prepublication", 200, false);
        assert_eq!(served_endpoint, endpoint);
        query.expected_configuration_digest = digest.clone();
        let result = session.test_decision_service_v3(query).await.unwrap();
        assert_eq!(result.check.outcome, DecisionTestOutcomeV2::Passed);
        assert_eq!(result.check.tested_configuration_digest, digest);
        assert!(result.check.tested_credential_state_revision.is_some());
        let observed = upstream.join().unwrap();
        // Keep a real listener open for the revoked revision. Any attempted
        // connection remains observable even if the diagnostic times out.
        let trap = TcpListener::bind("127.0.0.1:0").unwrap();
        trap.set_nonblocking(true).unwrap();
        let DecisionServiceRecord::V2(mut next) = saved.clone() else { unreachable!() };
        next.revision = 2;
        let DecisionConnectionV2::Native { endpoint, .. } = &mut next.connection else { unreachable!() };
        *endpoint = format!("http://{}/v1/decisions", trap.local_addr().unwrap());
        let update = DecisionServiceChangeV2 {
            id: next.id.clone(), expected_revision: 1, service: Some(next), expected_source_revisions: vec![],
        };
        // Changing the origin cannot silently carry an existing independent
        // header to a new destination. Preserve the released negative branch.
        let missing_input = session.save_decision_service_v2(update.clone(), None).await;
        let missing_input_connections = pending_connections(&trap);
        let premature_revision = repository.saved_decision_service("decision/probe", 2).unwrap();
        let missing_input_evidence = json!({"scope":"normal independent-header origin edit without new protected input",
            "id":update.id,"expected_revision":update.expected_revision,"proposed_revision":2,
            "destination_origin_changed":true,"fresh_protected_input":false,
            "backend_error_code":backend_code(&missing_input),"unexpected_apply_result":missing_input.as_ref().ok(),
            "saved_revision_2_exists":premature_revision.is_some(),"upstream_connections":missing_input_connections});
        eprintln!("T21 missing_input_update_evidence={missing_input_evidence}");
        pg.evidence("t21-saved-prepublication-missing-input-update.json", &missing_input_evidence);
        assert_eq!(backend_code(&missing_input), Some(ErrorCode::InvalidArguments));
        assert!(premature_revision.is_none());
        assert_eq!(missing_input_connections, 0);
        let updated = session.save_decision_service_v2(update.clone(),
            Some(zeroize::Zeroizing::new("synthetic-management-probe-secret".into()))).await;
        let update_connections = pending_connections(&trap);
        let update_evidence = json!({"scope":"normal origin edit with newly admitted protected header input",
            "id":update.id,"expected_revision":update.expected_revision,"proposed_revision":2,
            "destination_origin_changed":true,"fresh_protected_input":true,
            "backend_error_code":backend_code(&updated),"result":updated.as_ref().ok(),"upstream_connections":update_connections});
        eprintln!("T21 protected_update_evidence={update_evidence}");
        pg.evidence("t21-saved-prepublication-protected-update.json", &update_evidence);
        updated.expect("a new destination requires a new authorized protected-input handoff");
        assert_eq!(update_connections, 0, "saving a diagnostic does not invoke its provider");
        let next = repository.saved_decision_service("decision/probe", 2).unwrap().unwrap();
        assert_ne!(next.auth_header().unwrap().value_secret_ref, saved.auth_header().unwrap().value_secret_ref);
        assert_eq!(CanonicalDigest::of(&repository.saved_decision_service("decision/probe", 1).unwrap().unwrap()).unwrap(), digest);
        let header = next.auth_header().unwrap();
        let material = store.header_material(&header.value_secret_ref).unwrap();
        let generation = material.reference.generation();
        store.revoke_credential(material.reference.credential_id(), generation).unwrap();
        let revoked = session.test_decision_service_v3(DecisionServiceTestRequestV2 {
            id: next.id().into(), revision: 2, expected_configuration_digest: CanonicalDigest::of(&next).unwrap(),
        }).await;
        let revoked_connections = pending_connections(&trap);
        let revoked_evidence = json!({"scope":"revoked saved header generation at independently observed endpoint",
            "result":revoked.as_ref().ok(), "transport_error":revoked.is_err(), "upstream_connections":revoked_connections});
        eprintln!("T21 revoked_evidence={revoked_evidence}");
        pg.evidence("t21-saved-prepublication-revoked.json", &revoked_evidence);
        assert!(revoked.is_err(), "management preparation must reject revoked protected material");
        assert_eq!(revoked_connections, 0);
        assert!(repository.active_publication(&workspace).unwrap().is_none());
        let pool = PgPool::open(pg.config("runtime")).await.unwrap();
        let bundles: i64 = pool.get().await.unwrap().query_one(
            "SELECT count(*) FROM gateway_bundle_versions WHERE workspace_id=$1", &[&workspace.as_str()],
        ).await.unwrap().get(0);
        assert_eq!(bundles, 0, "diagnostics must not create Gateway bundles");
        json!({"scope":"real management ProductSession saved prepublication diagnostic; synthetic Native loopback upstream", "workspace":workspace,
            "result":result,"upstream_request_body_digest":CanonicalDigest::of(&observed).unwrap(),
            "saved_revision":1,"next_saved_revision":2,"revoked_generation":generation,"revoked_upstream_connections":revoked_connections,
            "wrong_digest":negative_evidence,"authorized_upstream_requests":1,
            "missing_input_update":missing_input_evidence,"protected_update":update_evidence,
            "gateway_publication_created":false,"gateway_bundles_created":bundles})
    });
    management.shutdown();
    management.join(Duration::from_secs(5)).unwrap();
    diagnostics.shutdown();
    pg.evidence("t21-saved-prepublication-probe.json", &evidence);
}

fn pending_connections(listener: &TcpListener) -> u64 {
    let mut count = 0;
    loop {
        match listener.accept() {
            Ok((_stream, _address)) => count += 1,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return count,
            Err(error) => panic!("independent upstream listener failed: {error}"),
        }
    }
}

fn backend_code<T>(result: &Result<T, DesktopFailure>) -> Option<ErrorCode> {
    match result {
        Err(DesktopFailure::Backend { envelope }) => {
            envelope.error.as_ref().map(|error| error.code)
        }
        _ => None,
    }
}
