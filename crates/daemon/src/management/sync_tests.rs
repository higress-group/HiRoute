//! Actual management-core process + real PG + production assembler/installer.
//! TLS transport vectors belong to T09/T10; no substitute accounting ACK is used.
use super::*;
use crate::management::ManagementHandle;
use hiroute_control_protocol::{
    snapshots::{KeySpendingBudgetV1, KeySpendingSnapshotV1, PricingSnapshotV1},
    v1::{self, sync_config_response::Configuration},
};
use hiroute_domain::*;
use hiroute_gateway::server::remote::bundle::{BundleClock, BundleInstaller, ClockSample};
use hiroute_management_rpc::WorkloadIdentity;
use hiroute_management_storage::{
    PgPool, repository::PgControlRepository, snapshot::PgGatewaySnapshots,
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Mutex};
#[allow(dead_code)]
mod common {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../management-storage/tests/repository/common.rs"
    ));
}
#[path = "sync_tests/fixture.rs"]
mod fixture;
#[path = "sync_tests/refresh.rs"]
mod refresh;

// ReceiptClock projects elapsed monotonic time onto the last wall-clock sample.
// A slow fixture must not consume a lease while scripted Management time is paused.
struct Clock(Mutex<ClockSample>);

impl Clock {
    fn new(unix_ms: u64) -> Self {
        Self(Mutex::new(ClockSample {
            unix_ms,
            monotonic: std::time::Instant::now(),
        }))
    }

    fn set_time(&self, unix_ms: u64) {
        let mut now = self.0.lock().unwrap();
        let elapsed = unix_ms.saturating_sub(now.unix_ms);
        now.monotonic += Duration::from_millis(elapsed);
        now.unix_ms = unix_ms;
    }
}

impl BundleClock for Clock {
    fn sample(&self) -> ClockSample {
        *self.0.lock().unwrap()
    }
}

#[test]
fn scripted_lease_clock_advances_only_with_the_scenario() {
    let clock = Clock::new(9_000);
    let start = clock.sample().monotonic;
    assert_eq!(clock.sample().monotonic, start);
    clock.set_time(10_000);
    let advanced = clock.sample();
    assert_eq!(advanced.monotonic - start, Duration::from_secs(1));
    clock.set_time(9_900);
    assert_eq!(clock.sample().monotonic, advanced.monotonic);
    assert_eq!(clock.sample().unix_ms, 9_900);
}

fn request(workspace: &WorkspaceId, process: &str) -> v1::SyncConfigRequest {
    v1::SyncConfigRequest {
        workspace_id: workspace.to_string(),
        instance: Some(v1::InstanceIdentity {
            namespace: "gateway-system".into(),
            service_account: "gateway".into(),
            pod_name: "gateway-0".into(),
            pod_uid: "pod-t07".into(),
            process_epoch: process.into(),
        }),
        ..Default::default()
    }
}
fn caller() -> WorkloadIdentity {
    WorkloadIdentity {
        namespace: "gateway-system".into(),
        service_account: "gateway".into(),
        pod_name: "gateway-0".into(),
        pod_uid: "pod-t07".into(),
    }
}
fn full(response: &v1::SyncConfigResponse) -> &v1::BundleManifest {
    match response.configuration.as_ref().unwrap() {
        Configuration::FullBundle(value) => value,
        _ => panic!("full snapshot required"),
    }
}

#[test]
#[ignore = "requires an exclusive owned real PG and isolated actual management process"]
fn real_management_v1_v2_complete_snapshot_and_pg_failure() {
    const NAME: &str =
        "management::sync::tests::real_management_v1_v2_complete_snapshot_and_pg_failure";
    if crate::test_support::isolated_ignored_agent_home(NAME) {
        return;
    }
    let pg = common::Fixture::load_native();
    pg.bootstrap();
    // Close setup connections and their session locks before repository readiness.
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
    let key = SnapshotProtectionKey::new(ProtectedSecret::new(vec![29; 32]).unwrap()).unwrap();
    let store = PgGatewaySnapshots::open(repository.clone(), key.clone()).unwrap();
    store.initialize_workspace().unwrap();
    let source = fixture::source(&store, "t07-native", 1, None);
    let (source, period) = fixture::budget(&store, &source);
    let price = fixture::price(&repository, &source, None, 1_000_000);
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let assets = root.join("assets");
    std::fs::create_dir(&assets).unwrap();
    std::fs::write(assets.join("index.html"), "T07 management acceptance").unwrap();
    let diagnostics = Arc::new(hiroute_diagnostics::runtime::DiagnosticRuntime::start(
        hiroute_diagnostics::runtime::RuntimeConfig {
            root: root.join("diagnostics"),
            role: hiroute_diagnostics::event::ProcessRole::Daemon,
            component: hiroute_diagnostics::record::Component::Daemon,
            parent_session_id: None,
            level_override: None,
        },
    ));
    let mut management = crate::management::start_management(
        pg.config("runtime"),
        workspace.clone(),
        &root.join("storage"),
        &root.join("run"),
        assets,
        diagnostics.clone(),
        Default::default(),
    )
    .unwrap();
    fixture::publish(&management, &source, "t07-plan-v1");
    fixture::grant(&repository);
    let clock = Arc::new(Clock::new(9_000));
    // The trusted provisioning adapter records an explicit period while it is
    // current. Its expiry passes before this service's first bundle assembly.
    store.record_budget_period(&period).unwrap();
    clock.set_time(10_000);
    let service = ManagementSync::open_with_clock(
        repository.clone(),
        key.clone(),
        GatewaySyncPolicy {
            manifest_ttl_ms: 1000,
            credential_ttl_ms: 10_000,
            hmac_ttl_ms: 20_000,
            refresh_ahead_ms: 100,
            issuance_skew_ms: 0,
            deletion_page_size: 2,
        },
        clock.clone(),
    )
    .unwrap();
    service
        .publish_current()
        .expect("complete real management bundle must admit through production validation");
    let mut req = request(&workspace, "process-1");
    let runtime = pg.runtime();
    let first = runtime
        .block_on(service.sync_config(caller(), req.clone()))
        .unwrap();
    let v1 = full(&first);
    assert_period(v1, &period, &source.source_id, 1);
    assert_eq!(v1.credentials.len(), 1);
    assert_eq!(v1.credentials[0].generation, 1);
    assert_eq!(
        v1.native_network.as_ref().unwrap().schema_version,
        hiroute_control_protocol::snapshots::NATIVE_NETWORK_SNAPSHOT_SCHEMA_V1
    );
    let installer = BundleInstaller::new(
        workspace.clone(),
        clock.clone(),
        Err(NativeNetworkErrorV1::InvalidEnvironment),
    )
    .unwrap();
    installer.apply_verified_response(&first).unwrap();
    let prices = PricingSnapshotV1::decode(v1.pricing.as_ref().unwrap(), &workspace).unwrap();
    let quote = hiroute_application::prices::PriceSnapshotHandle::Available(Arc::new(prices))
        .freeze_price(&price.target, 10, PriceBillingContextV1::StandardTokens)
        .unwrap();
    assert_eq!(quote.rates.input_uncached, TokenRateV1::known(1_000_000));
    req.confirmed_version = first.target_version.clone();
    clock.set_time(10_100);
    let same = runtime
        .block_on(service.sync_config(caller(), req.clone()))
        .unwrap();
    assert!(matches!(
        same.configuration,
        Some(Configuration::Unchanged(_))
    ));
    let source2 = fixture::source(&store, "t07-native", 2, Some(&source));
    let price2 = fixture::price(&repository, &source2, Some(price), 3_000_000);
    fixture::publish(&management, &source2, "t07-plan-v2");
    fixture::grant(&repository);
    service
        .publish_current()
        .expect("V2 complete bundle must match committed active authority");
    let second = runtime
        .block_on(service.sync_config(caller(), req.clone()))
        .unwrap();
    let v2 = full(&second);
    assert_period(v2, &period, &source.source_id, 2);
    let prices2 = PricingSnapshotV1::decode(v2.pricing.as_ref().unwrap(), &workspace).unwrap();
    let quote2 = hiroute_application::prices::PriceSnapshotHandle::Available(Arc::new(prices2))
        .freeze_price(&price2.target, 10, PriceBillingContextV1::StandardTokens)
        .unwrap();
    assert_eq!(quote2.rates.input_uncached, TokenRateV1::known(3_000_000));
    assert_eq!(v2.credentials[0].generation, 2);
    assert_ne!(
        v1.pricing.as_ref().unwrap().sha256,
        v2.pricing.as_ref().unwrap().sha256
    );
    assert_ne!(
        v1.publication.as_ref().unwrap().sha256,
        v2.publication.as_ref().unwrap().sha256
    );
    assert_eq!(
        v1.write_hmac_key.as_ref().unwrap().key,
        v2.write_hmac_key.as_ref().unwrap().key
    );
    installer.apply_verified_response(&second).unwrap();
    let mut restarted = request(&workspace, "process-2");
    restarted.confirmed_version = second.target_version.clone();
    let restart = runtime
        .block_on(service.sync_config(caller(), restarted.clone()))
        .unwrap();
    assert!(matches!(
        restart.configuration,
        Some(Configuration::FullBundle(_))
    ));
    assert!(
        runtime
            .block_on(service.sync_config(caller(), req.clone()))
            .is_err()
    );
    req = restarted;
    req.confirmed_version = restart.target_version.clone();
    pg.control("stop");
    clock.set_time(10_200);
    assert!(
        runtime
            .block_on(service.sync_config(caller(), req.clone()))
            .is_err()
    );
    pg.control("start");
    let recovered = runtime
        .block_on(service.sync_config(caller(), req.clone()))
        .unwrap();
    assert!(matches!(
        recovered.configuration,
        Some(Configuration::Unchanged(_))
    ));
    req.confirmed_version = recovered.target_version.clone();
    clock.set_time(20_000);
    let renewed = runtime
        .block_on(service.sync_config(caller(), req.clone()))
        .expect("expired spending periods must not block credential lease renewal");
    let renewed_bundle = full(&renewed);
    assert_period(renewed_bundle, &period, &source.source_id, 2);
    assert!(
        renewed_bundle.credentials[0]
            .validity
            .as_ref()
            .unwrap()
            .expires_at_unix_ms
            > v2.credentials[0]
                .validity
                .as_ref()
                .unwrap()
                .expires_at_unix_ms
    );
    installer.apply_verified_response(&renewed).unwrap();
    assert_eq!(
        serde_json::to_value(store.budget_period(&period.definition).unwrap().unwrap()).unwrap(),
        serde_json::to_value(&period).unwrap(),
        "bundle refresh must not renew, extend or replace spending authority"
    );
    assert_eq!(
        repository.key_budget_bindings(&source.source_id).unwrap(),
        BTreeMap::from([("key-t07".into(), period.definition.budget_id.clone())])
    );
    req.confirmed_version = renewed.target_version.clone();
    store.revoke_credential("key-t07", 2).unwrap();
    assert!(
        runtime
            .block_on(service.sync_config(caller(), req.clone()))
            .is_err()
    );
    management.shutdown();
    // PG recovery cannot confirm drain for the backup boot whose connection was lost.
    assert_eq!(
        management.join(Duration::from_secs(5)),
        Err("management backup process drain unconfirmed".into())
    );
    diagnostics.shutdown();
    pg.evidence("t07-management-v1-v2",&json!({"status":"passed","pid":std::process::id(),"workspace":workspace,"v1":bundle_evidence(v1),"v2":bundle_evidence(v2),"credential_generations":[1,2],"input_rates_micros_per_million":[1_000_000,3_000_000],"unchanged":true,"same_pod_process_restart":"full","pg_outage":"refused","management_shutdown":"backup_drain_unconfirmed_after_pg_outage","revoked_material":"refused","publication":"actual management ApplicationService, PG terminal publication","grant":"trusted internal provisioning adapter","expired_spending_period":{"cold_assembly":true,"changed_publication":true,"credential_lease_renewal":true,"binding_and_original_period_preserved":true},"tls":"separate T09/T10 evidence","accounting":"not assessed"}));
}

fn assert_period(
    bundle: &v1::BundleManifest,
    period: &KeySpendingBudgetV1,
    source_id: &str,
    generation: u64,
) {
    let spending = KeySpendingSnapshotV1::decode(bundle.key_spending.as_ref().unwrap()).unwrap();
    assert_eq!(spending.budgets.len(), 1);
    assert_eq!(
        serde_json::to_value(&spending.budgets[0]).unwrap(),
        serde_json::to_value(period).unwrap()
    );
    assert_eq!(spending.bindings.len(), 1);
    let binding = &spending.bindings[0];
    assert_eq!(binding.key_id, "key-t07");
    assert_eq!(binding.generation, generation);
    assert_eq!(binding.source_id, source_id);
    assert_eq!(binding.budget_id, period.definition.budget_id);
    assert!(period.expires_at_unix_ms < bundle.validity.as_ref().unwrap().issued_at_unix_ms);
}

fn bundle_evidence(bundle: &v1::BundleManifest) -> Value {
    fn hex(bytes: &[u8]) -> String {
        use std::fmt::Write;
        let mut result = String::with_capacity(bytes.len() * 2);
        for byte in bytes {
            write!(&mut result, "{byte:02x}").expect("string formatting");
        }
        result
    }
    let version = bundle.version.as_ref().unwrap();
    json!({"revision":version.bundle_revision,"control_epoch":version.control_epoch,
        "bundle_sha256":hex(&version.bundle_sha256),
        "publication_sha256":hex(&bundle.publication.as_ref().unwrap().sha256),
        "pricing_sha256":hex(&bundle.pricing.as_ref().unwrap().sha256),
        "native_network_sha256":hex(&bundle.native_network.as_ref().unwrap().sha256),
        "write_hmac_epoch":bundle.write_hmac_key.as_ref().unwrap().key_epoch,
        "credentials":bundle.credentials.iter().map(|value|json!({"key_id":value.key_id,"generation":value.generation})).collect::<Vec<_>>()})
}

fn deployment_config() -> Value {
    json!({
        "listen": "127.0.0.1:0",
        "protection_key_file": "/run/key",
        "tls_directory": "/run/tls",
        "tls_reload_interval_ms": 1_000,
        "kube_api_server": "https://kubernetes.default.svc",
        "kube_ca_file": "/run/ca",
        "kube_bearer_token_file": "/run/token",
        "gateway_namespace": "gateway-system",
        "gateway_service_account": "gateway",
        "token_review_timeout_ms": 1_000,
        "token_review_concurrency": 1,
        "policy": {
            "manifest_ttl_ms": 1_000,
            "credential_ttl_ms": 1_000,
            "hmac_ttl_ms": 1_000,
            "refresh_ahead_ms": 100,
            "issuance_skew_ms": 0,
            "deletion_page_size": 1
        }
    })
}

#[test]
fn gateway_sync_rejects_removed_delivery_and_authority_configuration() {
    serde_json::from_value::<GatewaySyncDeployment>(deployment_config()).unwrap();
    for field in [
        "direct_usage",
        "usage_authority_file",
        "usage_authority_reload",
    ] {
        let mut value = deployment_config();
        value[field] = json!(true);
        assert!(serde_json::from_value::<GatewaySyncDeployment>(value).is_err());
    }
}

#[test]
fn managed_tier2_rejects_static_authority_configuration() {
    let value = json!({"managed_capture":true,"max_batch_records":1,"max_batch_bytes":1024,"max_in_flight":1,"timeout_ms":1000});
    serde_json::from_value::<super::super::Tier2Deployment>(value.clone()).unwrap();
    for field in ["authority_file", "capture_content"] {
        let mut changed = value.clone();
        changed[field] = json!(true);
        assert!(serde_json::from_value::<super::super::Tier2Deployment>(changed).is_err());
    }
}

#[test]
fn token_review_cache_defaults_and_explicit_bounds() {
    let config: GatewaySyncDeployment = serde_json::from_value(deployment_config()).unwrap();
    assert_eq!(config.token_review_cache.positive_ttl_ms, 5_000);
    assert_eq!(config.token_review_cache.capacity, 1_024);
    assert_eq!(config.token_review_cache.bearer_refresh_ms, 1_000);
    config.token_review_cache.validate().unwrap();
    for (key, value) in [
        ("positive_ttl_ms", 10_001),
        ("capacity", 0),
        ("capacity", 65_537),
        ("bearer_refresh_ms", 5_001),
    ] {
        let mut input = deployment_config();
        input["token_review_cache"] = json!({ key: value });
        let config: GatewaySyncDeployment = serde_json::from_value(input).unwrap();
        assert!(config.token_review_cache.validate().is_err());
    }
}
