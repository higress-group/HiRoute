//! A real signed-in Console request issues the grant consumed over loopback by
//! the same Gateway client used in production. No Kubernetes services are present.
use super::*;
use hiroute_gateway::server::remote::channel::ManagementChannel;
use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair, KeyUsagePurpose};
use std::fs;

#[path = "node_enrollment/billing.rs"]
mod billing;

#[test]
#[ignore = "requires an exclusive PostgreSQL fixture and actual management loopback listeners"]
fn real_node_enrollment_to_configuration_and_revocation() {
    const CASE: &str = "management::sync::tests::node_enrollment::real_node_enrollment_to_configuration_and_revocation";
    run(CASE, false);
}

#[test]
#[ignore = "requires exclusive PostgreSQL and primary/replica TLS Redis AOF fixtures"]
fn real_node_enrollment_to_redis_billing_and_pg_shadow() {
    const CASE: &str = "management::sync::tests::node_enrollment::real_node_enrollment_to_redis_billing_and_pg_shadow";
    run(CASE, true);
}

fn run(case: &str, billing_enabled: bool) {
    if crate::test_support::isolated_ignored_agent_home(case) {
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
    let ws = common::workspace();
    let repository = pg.repository(ws.clone());
    let key = SnapshotProtectionKey::new(ProtectedSecret::new(vec![53; 32]).unwrap()).unwrap();
    let snapshots = PgGatewaySnapshots::open(repository.clone(), key.clone()).unwrap();
    snapshots.initialize_workspace().unwrap();
    let source = fixture::source(&snapshots, "enrollment-source", 1, None);
    fixture::price(&repository, &source, None, 1_000_000);
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().canonicalize().unwrap();
    let assets = dir.join("assets");
    fs::create_dir(&assets).unwrap();
    fs::write(assets.join("index.html"), "node access test").unwrap();
    let diagnostics = Arc::new(hiroute_diagnostics::runtime::DiagnosticRuntime::start(
        hiroute_diagnostics::runtime::RuntimeConfig {
            root: dir.join("diagnostics"),
            role: hiroute_diagnostics::event::ProcessRole::Daemon,
            component: hiroute_diagnostics::record::Component::Daemon,
            parent_session_id: None,
            level_override: None,
        },
    ));
    let mut management = crate::management::start_management(
        pg.config("runtime"),
        ws.clone(),
        &dir.join("storage"),
        &dir.join("run"),
        assets,
        diagnostics.clone(),
        Default::default(),
    )
    .unwrap();
    fixture::publish(&management, &source, "node-plan");
    fixture::grant(&repository);
    let mut config: GatewaySyncDeployment = serde_json::from_value(deployment_config()).unwrap();
    if billing_enabled {
        config.billing_shadow = Some(crate::management::billing::tests::deployment(&ws));
    }
    config.policy.manifest_ttl_ms = 60_000;
    config.policy.credential_ttl_ms = 120_000;
    config.policy.hmac_ttl_ms = 120_000;
    config.tls_directory = dir.join("server");
    fs::create_dir(&config.tls_directory).unwrap();
    let server_key = KeyPair::generate().unwrap();
    let server = CertificateParams::new(vec!["localhost".into()])
        .unwrap()
        .self_signed(&server_key)
        .unwrap();
    fs::write(config.tls_directory.join("tls.crt"), server.pem()).unwrap();
    fs::write(
        config.tls_directory.join("tls.key"),
        server_key.serialize_pem(),
    )
    .unwrap();
    config.node_ca_cert_file = dir.join("node-ca.pem");
    config.node_ca_key_file = dir.join("node-ca.key");
    let signing_key = KeyPair::generate().unwrap();
    let mut issuer = CertificateParams::default();
    issuer.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    issuer.key_usages = vec![KeyUsagePurpose::KeyCertSign];
    fs::write(
        &config.node_ca_cert_file,
        issuer.self_signed(&signing_key).unwrap().pem(),
    )
    .unwrap();
    fs::write(&config.node_ca_key_file, signing_key.serialize_pem()).unwrap();
    let addr = management.start_gateway_sync(config, key).unwrap();
    let console = crate::console::node_access_console(&management._runtime);
    let (status, issued) = console("join-tokens/create", json!({"workspace_id":ws.as_str()}));
    assert_eq!(status, 200);
    assert_eq!(issued["grant"].as_object().unwrap().len(), 3);
    assert_eq!(issued["grant"]["revoked"], false);
    let token = issued["token"].as_str().unwrap();
    fs::write(dir.join("join.token"), token).unwrap();
    let node = ManagementChannel::new(
        format!("https://localhost:{}", addr.port())
            .parse()
            .unwrap(),
        dir.join("server/tls.crt"),
        dir.join("join.token"),
        Duration::from_secs(5),
    )
    .unwrap();
    let runtime = pg.runtime();
    let (node_id, assigned) = runtime.block_on(node.initialize(None)).unwrap();
    assert_eq!(assigned, ws);
    let mut sync = request(&ws, "registered");
    sync.instance.as_mut().unwrap().node_id = node_id.clone();
    let (mut client, first) = runtime.block_on(node.prepare(sync.clone())).unwrap();
    let first = runtime.block_on(client.sync_config(first)).unwrap();
    assert_eq!(
        first
            .metadata()
            .get(hiroute_control_protocol::billing::SHADOW_HEADER)
            .map(|value| value.to_str().unwrap()),
        billing_enabled.then_some(hiroute_control_protocol::billing::SHADOW_VERSION),
    );
    let first = first.into_inner();
    let billing_request = billing_enabled.then(|| {
        runtime.block_on(async {
            let pool = PgPool::open(pg.config("runtime")).await.unwrap();
            billing::exercise(
                &node,
                &pool,
                sync.instance.as_ref().unwrap(),
                first.target_version.as_ref().unwrap(),
            )
            .await
        })
    });
    assert_eq!(
        full(&first).version.as_ref().unwrap().workspace_id,
        ws.as_str()
    );
    sync.confirmed_version = first.target_version.clone();
    assert_eq!(
        console(
            "join-tokens/revoke",
            json!({"workspace_id":ws.as_str(),"grant_id":issued["grant"]["grantId"]})
        )
        .0,
        200
    );
    runtime.block_on(client.sync_config(sync.clone())).unwrap();
    let (status, overview) = console("workspaces/read", json!({}));
    assert_eq!(status, 200);
    assert!(!overview.to_string().contains(token));
    let row = overview["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["workspaceId"] == ws.as_str())
        .unwrap();
    assert_eq!(row["nodes"][0]["nodeId"], node_id);
    assert_eq!(row["grants"][0]["revoked"], true);
    assert_eq!(row["instances"][0]["nodeId"], node_id);
    assert!(row["instances"][0]["confirmed"].is_object());
    assert_eq!(
        console(
            "nodes/revoke",
            json!({"workspace_id":ws.as_str(),"node_id":node_id})
        )
        .0,
        200
    );
    let status = runtime
        .block_on(client.sync_config(sync))
        .map(|_| ())
        .expect_err("revoked node still authorized");
    assert_eq!(status.code(), tonic::Code::PermissionDenied);
    assert_eq!(status.metadata().get("hiroute-node-revoked").unwrap(), "1");
    if let Some(request) = billing_request {
        runtime.block_on(billing::assert_revoked(&node, request));
    }
    drop(client);
    drop(node);
    drop(console);
    management.shutdown();
    management.join(Duration::from_secs(10)).unwrap();
    diagnostics.shutdown();
}
