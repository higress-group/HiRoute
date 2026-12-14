use super::*;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::server::dispatch::GatewayRequestAuthority;
use crate::server::request_plan::IngressProtocol;
use hiroute_control_protocol::v1::{self, sync_config_response};

#[path = "tests/pricing.rs"]
mod pricing;

#[path = "tests/upstream_policy.rs"]
mod upstream_policy;

#[path = "tests/key_spending.rs"]
mod key_spending;

struct TestClock {
    base: Instant,
    unix_ms: AtomicU64,
    elapsed_ms: AtomicU64,
    fractional_ns: AtomicU64,
}

impl TestClock {
    fn advance(&self, milliseconds: u64) {
        self.unix_ms.fetch_add(milliseconds, Ordering::SeqCst);
        self.elapsed_ms.fetch_add(milliseconds, Ordering::SeqCst);
    }
}

impl BundleClock for TestClock {
    fn sample(&self) -> ClockSample {
        ClockSample {
            unix_ms: self.unix_ms.load(Ordering::SeqCst),
            monotonic: self.base
                + Duration::from_millis(self.elapsed_ms.load(Ordering::SeqCst))
                + Duration::from_nanos(self.fractional_ns.load(Ordering::SeqCst)),
        }
    }
}

fn clocked() -> (Arc<TestClock>, Arc<BundleInstaller>) {
    let clock = Arc::new(TestClock {
        base: Instant::now(),
        unix_ms: AtomicU64::new(1_000_000),
        elapsed_ms: AtomicU64::new(0),
        fractional_ns: AtomicU64::new(0),
    });
    let installer = Arc::new(
        BundleInstaller::new(
            WorkspaceId::default(),
            clock.clone(),
            hiroute_domain::NativeProxyEnvironmentV1::from_variables("bundle-test".into(), []),
        )
        .unwrap(),
    );
    (clock, installer)
}

fn manifest(response: &mut v1::SyncConfigResponse) -> &mut v1::BundleManifest {
    match response.configuration.as_mut().unwrap() {
        sync_config_response::Configuration::FullBundle(manifest) => manifest,
        _ => unreachable!(),
    }
}

fn reseal(response: &mut v1::SyncConfigResponse) {
    fixture::seal(manifest(response));
    response.target_version = manifest(response).version.clone();
}

fn cold() -> BundleInstaller {
    BundleInstaller::new(
        WorkspaceId::default(),
        Arc::new(SystemBundleClock),
        hiroute_domain::NativeProxyEnvironmentV1::from_variables("bundle-test".into(), []),
    )
    .unwrap()
}

#[test]
fn every_process_begins_with_no_confirmed_configuration_and_a_fresh_epoch() {
    let first = cold();
    let second = cold();
    assert_ne!(first.process_epoch(), second.process_epoch());
    assert!(first.confirmed_version().is_none());
    assert!(second.confirmed_version().is_none());
    assert!(first.pin().is_none());
    assert!(second.pin().is_none());
}

#[test]
fn rejected_new_material_retains_the_entire_active_generation() {
    let (_, installer) = clocked();
    installer
        .apply_verified_response(&fixture::full_response(1, 1_000_000, 120_000, None))
        .unwrap();
    let before = installer.pin().unwrap();
    let mut missing = fixture::full_response(2, 1_000_000, 120_000, None);
    manifest(&mut missing).credentials.pop();
    reseal(&mut missing);
    assert!(matches!(
        installer.apply_verified_response(&missing),
        Err(BundleError::Dependencies)
    ));
    assert!(Arc::ptr_eq(&before, &installer.pin().unwrap()));
    let mut corrupt = fixture::full_response(2, 1_000_000, 120_000, None);
    manifest(&mut corrupt)
        .pricing
        .as_mut()
        .unwrap()
        .payload
        .push(b' ');
    reseal(&mut corrupt);
    assert!(matches!(
        installer.apply_verified_response(&corrupt),
        Err(BundleError::DigestMismatch)
    ));
    assert!(Arc::ptr_eq(&before, &installer.pin().unwrap()));
    let mut delegation = fixture::full_response(2, 1_000_000, 120_000, None);
    manifest(&mut delegation).worker_delegation_enabled = true;
    reseal(&mut delegation);
    assert!(matches!(
        installer.apply_verified_response(&delegation),
        Err(BundleError::UnsupportedSchema)
    ));
    assert!(Arc::ptr_eq(&before, &installer.pin().unwrap()));
}

#[test]
fn a_pinned_request_keeps_its_models_routes_grant_prices_and_hmac_after_installation() {
    let (_, installer) = clocked();
    installer
        .apply_verified_response(&fixture::full_response(1, 1_000_000, 120_000, None))
        .unwrap();
    let authority = GatewayRequestAuthority::new(installer.clone());
    let request = authority
        .begin(
            IngressProtocol::Responses,
            Some("Bearer enterprise-client-v1"),
        )
        .unwrap();
    installer
        .apply_verified_response(&fixture::full_response(
            2,
            1_000_000,
            120_000,
            Some("http://127.0.0.1:12345"),
        ))
        .unwrap();
    let old = request
        .authorize_alias("enterprise-smoke", Instant::now())
        .unwrap();
    let next = authority
        .authorize_bytes(
            IngressProtocol::Responses,
            Some("Bearer enterprise-client-v2"),
            br#"{"model":"enterprise-smoke"}"#,
            Instant::now(),
        )
        .unwrap();
    assert_eq!(old.receipt().publication_revision, 1);
    assert_eq!(old.receipt().grant_generation, 1);
    assert_eq!(next.receipt().publication_revision, 2);
    assert_eq!(next.receipt().grant_generation, 2);
    let old_context = old.request_snapshot().unwrap();
    let next_context = next.request_snapshot().unwrap();
    assert_eq!(
        old_context
            .native_network
            .source("source-primary")
            .unwrap()
            .network_revision,
        1
    );
    assert_eq!(
        next_context
            .native_network
            .source("source-primary")
            .unwrap()
            .network_revision,
        2
    );
    assert!(matches!(
        old_context
            .native_network
            .source("source-primary")
            .unwrap()
            .policy,
        hiroute_domain::NativeNetworkPolicyV1::Direct
    ));
    assert!(matches!(
        next_context
            .native_network
            .source("source-primary")
            .unwrap()
            .policy,
        hiroute_domain::NativeNetworkPolicyV1::Manual { .. }
    ));
    let price = old
        .pricing_bindings()
        .iter()
        .find(|binding| binding.stable_binding_id.as_ref() == "binding-primary")
        .unwrap();
    let evidence = old_context
        .capture_prices(old.pricing_bindings(), 1_000_000)
        .freeze_attempt(
            &price.stable_binding_id,
            &price.model_configuration_id,
            &price.profile_digest,
            1_000_000,
        );
    assert_eq!(
        evidence.request_generation.unwrap().configuration_revision,
        1
    );
    assert_eq!(
        evidence.quote.unwrap().actual_offer_ref.as_deref(),
        Some("offer-primary-v1")
    );
    assert_eq!(old_context.correlation_key(), [17; 32]);
    assert!(
        authority
            .begin(
                IngressProtocol::Responses,
                Some("Bearer enterprise-client-v1")
            )
            .is_err()
    );
    assert!(
        authority
            .begin(
                IngressProtocol::Responses,
                Some("Bearer hr_run_model_forbidden")
            )
            .is_err()
    );
}

#[test]
fn an_unavailable_control_plane_never_renews_absolute_expiry_and_cold_start_is_empty() {
    let (clock, installer) = clocked();
    installer
        .apply_verified_response(&fixture::full_response(1, 1_000_000, 600_000, None))
        .unwrap();
    clock.advance(180_001);
    assert!(installer.pin().is_none());
    assert_eq!(installer.confirmed_version().unwrap().bundle_revision, 1);
    let restarted = BundleInstaller::new(
        WorkspaceId::default(),
        clock,
        hiroute_domain::NativeProxyEnvironmentV1::from_variables("restarted".into(), []),
    )
    .unwrap();
    assert!(restarted.pin().is_none());
    assert!(restarted.confirmed_version().is_none());
    assert_ne!(installer.process_epoch(), restarted.process_epoch());
}

#[test]
fn unchanged_is_process_bound_and_cannot_extend_credentials_or_a_replaced_version() {
    let (clock, installer) = clocked();
    let first = fixture::full_response(1, 1_000_000, 120_000, None);
    let version = first.target_version.clone().unwrap();
    let mut unchanged = v1::SyncConfigResponse {
        target_version: Some(version.clone()),
        configuration: Some(sync_config_response::Configuration::Unchanged(
            v1::UnchangedBundle {
                version: Some(version),
                validity: Some(fixture::validity(1_000_000, 300_000)),
            },
        )),
        ..Default::default()
    };
    assert!(matches!(
        installer.apply_verified_response(&unchanged),
        Err(BundleError::Rollback)
    ));
    installer.apply_verified_response(&first).unwrap();
    let pinned = installer.pin().unwrap();
    installer.apply_verified_response(&unchanged).unwrap();
    assert!(matches!(
        installer.apply_verified_response(&first),
        Err(BundleError::Rollback)
    ));
    assert_eq!(
        installer
            .pin()
            .unwrap()
            .request_snapshot
            .as_ref()
            .unwrap()
            .material_deadline,
        pinned.request_snapshot.as_ref().unwrap().material_deadline
    );
    clock.advance(180_001);
    assert!(!pinned.request_snapshot.as_ref().unwrap().is_valid());
    assert!(installer.pin().is_some());
    let second = fixture::full_response(2, clock.sample().unix_ms, 120_000, None);
    installer.apply_verified_response(&second).unwrap();
    if let Some(sync_config_response::Configuration::Unchanged(value)) =
        unchanged.configuration.as_mut()
    {
        value.validity = Some(fixture::validity(clock.sample().unix_ms, 600_000));
    }
    assert!(matches!(
        installer.apply_verified_response(&unchanged),
        Err(BundleError::Rollback)
    ));
    assert_eq!(installer.confirmed_version().unwrap().bundle_revision, 2);
}

#[test]
fn monotonic_expiry_survives_a_wall_clock_rollback_at_renewal() {
    let (clock, installer) = clocked();
    let first = fixture::full_response(1, 1_000_000, 600_000, None);
    installer.apply_verified_response(&first).unwrap();
    clock.advance(60_000);
    let version = first.target_version.clone().unwrap();
    let unchanged = v1::SyncConfigResponse {
        target_version: Some(version.clone()),
        configuration: Some(sync_config_response::Configuration::Unchanged(
            v1::UnchangedBundle {
                version: Some(version),
                validity: Some(fixture::validity(1_000_000, 180_000)),
            },
        )),
        ..Default::default()
    };
    installer.apply_verified_response(&unchanged).unwrap();
    clock.unix_ms.fetch_sub(50_000, Ordering::SeqCst);
    installer.apply_verified_response(&unchanged).unwrap();
    clock.advance(120_001);
    assert!(installer.pin().is_none());
}

#[test]
fn rollback_and_new_control_epochs_require_exact_authenticated_recovery_metadata() {
    let (_, installer) = clocked();
    installer
        .apply_verified_response(&fixture::full_response(2, 1_000_000, 600_000, None))
        .unwrap();
    assert!(matches!(
        installer.apply_verified_response(&fixture::full_response(1, 1_000_000, 600_000, None)),
        Err(BundleError::Rollback)
    ));
    let mut restored = fixture::full_response(1, 1_000_000, 600_000, None);
    manifest(&mut restored)
        .version
        .as_mut()
        .unwrap()
        .control_epoch = "restored-epoch".into();
    reseal(&mut restored);
    assert!(matches!(
        installer.apply_verified_response(&restored),
        Err(BundleError::Rollback)
    ));
    restored.recovery = Some(v1::RecoveryTransition {
        previous_control_epoch: "enterprise-control-a".into(),
        next_control_epoch: "restored-epoch".into(),
        recovery_id: "authorized-recovery".into(),
    });
    installer.apply_verified_response(&restored).unwrap();
    assert_eq!(
        installer.confirmed_version().unwrap().control_epoch,
        "restored-epoch"
    );
}

#[test]
fn repeated_submillisecond_receipts_cannot_move_an_unchanged_absolute_deadline() {
    let (clock, installer) = clocked();
    let first = fixture::full_response(1, 1_000_000, 600_000, None);
    installer.apply_verified_response(&first).unwrap();
    let deadline = installer
        .pin()
        .unwrap()
        .request_snapshot
        .as_ref()
        .unwrap()
        .validity
        .deadline;
    let version = first.target_version.clone().unwrap();
    let unchanged = v1::SyncConfigResponse {
        target_version: Some(version.clone()),
        configuration: Some(sync_config_response::Configuration::Unchanged(
            v1::UnchangedBundle {
                version: Some(version),
                validity: Some(fixture::validity(1_000_000, 180_000)),
            },
        )),
        ..Default::default()
    };
    clock.unix_ms.fetch_sub(1_000, Ordering::SeqCst);
    for _ in 0..1_000 {
        clock.fractional_ns.fetch_add(200_000, Ordering::SeqCst);
        installer.apply_verified_response(&unchanged).unwrap();
        assert_eq!(
            installer
                .pin()
                .unwrap()
                .request_snapshot
                .as_ref()
                .unwrap()
                .validity
                .deadline,
            deadline
        );
    }
}

#[test]
fn price_only_bundles_advance_independently_of_the_publication_revision() {
    use hiroute_application::prices::PriceSnapshot;
    use hiroute_control_protocol::snapshots::PricingSnapshotV1;
    let (_, installer) = clocked();
    let first = fixture::full_response(1, 1_000_000, 120_000, None);
    installer.apply_verified_response(&first).unwrap();
    let authority = GatewayRequestAuthority::new(installer.clone());
    let request = authority
        .begin(
            IngressProtocol::Responses,
            Some("Bearer enterprise-client-v1"),
        )
        .unwrap();
    let mut second = first.clone();
    let full = manifest(&mut second);
    full.version.as_mut().unwrap().bundle_revision = 2;
    let mut prices: PricingSnapshotV1 =
        serde_json::from_slice(&full.pricing.as_ref().unwrap().payload).unwrap();
    let mut references = Vec::new();
    for entry in &mut prices.entries {
        for rule in &mut entry.catalog_rules {
            rule.rule_ref.revision = 2;
            rule.rule_ref.digest = hiroute_domain::CanonicalDigest::of_bytes(
                format!("price-only/{}", rule.rule_ref.id).as_bytes(),
            );
            rule.rates = hiroute_domain::TokenRatesV1::from_legacy(2_000_000, 4_000_000);
            references.push(rule.rule_ref.clone());
        }
    }
    let prices = PriceSnapshot::build(2, references, prices.entries).unwrap();
    full.pricing = Some(
        PricingSnapshotV1::from_snapshot(WorkspaceId::default(), &prices)
            .unwrap()
            .encode()
            .unwrap(),
    );
    reseal(&mut second);
    installer.apply_verified_response(&second).unwrap();
    let old = request
        .authorize_alias("enterprise-smoke", Instant::now())
        .unwrap();
    let next = authority
        .authorize_bytes(
            IngressProtocol::Responses,
            Some("Bearer enterprise-client-v1"),
            br#"{"model":"enterprise-smoke"}"#,
            Instant::now(),
        )
        .unwrap();
    assert_eq!(old.publication_revision(), 1);
    assert_eq!(next.publication_revision(), 1);
    assert_eq!(old.request_snapshot().unwrap().version.bundle_revision, 1);
    assert_eq!(next.request_snapshot().unwrap().version.bundle_revision, 2);
    assert_eq!(
        old.request_snapshot()
            .unwrap()
            .prices
            .generation_ref()
            .configuration_revision,
        1
    );
    assert_eq!(
        next.request_snapshot()
            .unwrap()
            .prices
            .generation_ref()
            .configuration_revision,
        2
    );
}

async fn primary_lease(
    snapshot: &RequestSnapshot,
    revision: u64,
) -> Option<crate::ports::CredentialLease> {
    primary_lease_with_reference(snapshot, revision, "credential/primary-a").await
}

async fn primary_lease_with_reference(
    snapshot: &RequestSnapshot,
    revision: u64,
    credential_ref: &str,
) -> Option<crate::ports::CredentialLease> {
    let target = hiroute_domain::GatewayOperationalTargetV1::RegisteredHttps {
        uri: "https://t08-primary.invalid/v1/responses".into(),
    };
    let digest = hiroute_domain::CanonicalDigest::of(&target).unwrap();
    let model = format!("primary-v{revision}");
    let scope = crate::ports::ExecutionScope::new(
        Instant::now() + Duration::from_secs(1),
        tokio_util::sync::CancellationToken::new(),
    );
    snapshot
        .credentials
        .lease_exact(
            crate::ports::CredentialLeaseRequest {
                execution_binding_id: "binding-primary",
                stable_binding_id: "binding-primary",
                credential_ref,
                credential_destination_ref: "connection-option/source-primary",
                excluded_key_ids: &[],
                connector_runtime: hiroute_domain::ConnectorRuntimeKind::BuiltinNative,
                connector_id: "builtin-openai",
                upstream_protocol: IngressProtocol::Responses,
                upstream_model_id: &model,
                native_transport_model: &model,
                logical_endpoint: target.uri(),
                operational_target: target.uri(),
                operational_target_digest: digest.as_str(),
                runtime_epoch: None,
                target_epoch: None,
                protocol_profile_digest: digest.as_str(),
                request_path: "/v1/responses",
                authentication:
                    &crate::server::core_runtime::profiles::AuthenticationSemantics::Bearer,
            },
            &scope,
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn expired_v1_credentials_and_captured_send_guards_never_borrow_v2_material() {
    let (clock, installer) = clocked();
    installer
        .apply_verified_response(&fixture::full_response(1, 1_000_000, 20_000, None))
        .unwrap();
    let first = installer
        .pin()
        .unwrap()
        .request_snapshot
        .as_ref()
        .unwrap()
        .clone();
    let captured = primary_lease(&first, 1).await.unwrap();
    installer
        .apply_verified_response(&fixture::full_response(2, 1_000_000, 120_000, None))
        .unwrap();
    clock.advance(30_000);
    assert!(primary_lease(&first, 1).await.is_none());
    assert!(captured.send_guard().unwrap().check().is_err());
    let second = installer
        .pin()
        .unwrap()
        .request_snapshot
        .as_ref()
        .unwrap()
        .clone();
    let current = primary_lease(&second, 2).await.unwrap();
    let mut headers = http::HeaderMap::new();
    current.apply_authorization(&mut headers).unwrap();
    assert_eq!(
        headers[http::header::AUTHORIZATION],
        "Bearer enterprise-primary-a-v2"
    );
    assert!(current.send_guard().unwrap().check().is_ok());
}

#[tokio::test]
async fn shared_decision_keys_are_bound_to_the_published_source_and_lineage() {
    use crate::server::publication::{
        AliasComplexityClassifierV1, AliasGroupIdV1, AliasModelGroupV1, AliasRequestOwnedRouteV1,
        AliasRoutingV1, GatewayPublicationSnapshotV3,
    };
    use hiroute_domain::{
        CanonicalDigest, ComplexityClassifierModeV1, DecisionCredentialBindingV1, DecisionServiceV2,
    };
    use sha2::{Digest, Sha256};
    let (_, installer) = clocked();
    let service: DecisionServiceV2 = serde_json::from_value(serde_json::json!({
        "schema":"hiroute.decision-service/v2", "id":"enterprise-decision", "revision":1, "name":"Enterprise decision",
        "connection":{"kind":"native","provider":"openai","wire_protocol":"openai_decisions","model":"decision-native","endpoint":"https://t08-primary.invalid/v1/decisions","timeout_ms":1000,
            "authentication":{"kind":"shared_source","source_id":"source-primary","source_lineage_digest":CanonicalDigest::of_bytes(b"source-primary")}}
    })).unwrap();
    let binding = DecisionCredentialBindingV1::for_service(&service)
        .unwrap()
        .unwrap();
    let mut full = fixture::full_response(1, 1_000_000, 120_000, None);
    let manifest = manifest(&mut full);
    let component = manifest.publication.as_mut().unwrap();
    let mut publication: GatewayPublicationSnapshotV3 =
        serde_json::from_slice(&component.payload).unwrap();
    publication.aliases[0].routing = Some(AliasRoutingV1 {
        agent_plan_id: "legacy/enterprise-smoke".into(),
        plan_display_name: None,
        codex_parallel_tool_calls: None,
        request_owned: AliasRequestOwnedRouteV1::Classified {
            native_protocol: None,
            judgment: Some(hiroute_domain::JudgmentSettingsV1::default()),
            reselect_on_user_message: true,
            classifier: AliasComplexityClassifierV1 {
                revision: "enterprise-decision/v1".into(),
                mode: ComplexityClassifierModeV1::DecisionServiceV2 {
                    service: Box::new(service),
                },
                user_keywords: vec![],
            },
            simple_groups: vec![AliasGroupIdV1::Custom],
            complex_groups: vec![AliasGroupIdV1::Custom],
        },
        groups: vec![AliasModelGroupV1 {
            group_id: AliasGroupIdV1::Custom,
            candidate_local_ids: vec![1, 2],
        }],
    });
    publication.payload_digest = publication.canonical_digest().unwrap();
    component.payload = serde_json::to_vec(&publication).unwrap();
    component.sha256 = Sha256::digest(&component.payload).to_vec();
    manifest.decision_source_credentials = vec![v1::DecisionSourceCredentials {
        source_id: binding.source_id.clone(),
        source_lineage_digest: binding.source_lineage_digest.to_string(),
        credential_refs: vec!["credential/primary-a".into(), "credential/primary-b".into()],
    }];
    reseal(&mut full);
    installer.apply_verified_response(&full).unwrap();
    let context = installer
        .pin()
        .unwrap()
        .request_snapshot
        .as_ref()
        .unwrap()
        .clone();
    let admission = context
        .credentials
        .admit_decision_credentials(&binding)
        .unwrap();
    assert_eq!(
        admission
            .keys
            .iter()
            .map(|key| key.key_id.as_str())
            .collect::<Vec<_>>(),
        ["key-primary-a", "key-primary-b"]
    );
    let request = hiroute_domain::DecisionCredentialLeaseRequestV1 {
        binding,
        admitted_keys: admission.keys,
        excluded_key_ids: vec![],
        key_id: "key-primary-a".into(),
    };
    let scope = crate::ports::ExecutionScope::new(
        Instant::now() + Duration::from_secs(1),
        tokio_util::sync::CancellationToken::new(),
    );
    let lease = context
        .credentials
        .lease_decision_credential(&request, &scope)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(lease.credential_ref(), "key-primary-a");
    assert_eq!(lease.generation(), 1);
    let mut headers = http::HeaderMap::new();
    lease.apply_authorization(&mut headers).unwrap();
    assert_eq!(
        headers[http::header::AUTHORIZATION],
        "Bearer enterprise-primary-a-v1"
    );
    let (_, cold) = clocked();
    if let Some(sync_config_response::Configuration::FullBundle(manifest)) =
        full.configuration.as_mut()
    {
        manifest.decision_source_credentials[0].source_lineage_digest =
            CanonicalDigest::of_bytes(b"unrelated-source").to_string();
    }
    reseal(&mut full);
    assert!(matches!(
        cold.apply_verified_response(&full),
        Err(BundleError::Dependencies)
    ));
}

#[test]
fn management_diagnostic_ports_require_a_valid_generation_and_reuse_exact_authority() {
    let (clock, installer) = clocked();
    assert!(installer.classifier_diagnostic_ports().is_err());
    installer
        .apply_verified_response(&fixture::full_response(1, 1_000_000, 60_000, None))
        .unwrap();
    let ports = installer.classifier_diagnostic_ports().unwrap();
    let publication = installer.pin().unwrap();
    assert!(Arc::ptr_eq(
        &ports.credentials,
        &publication.request_snapshot.as_ref().unwrap().credentials,
    ));
    assert_eq!(
        ports
            .native_network
            .unwrap()
            .pin()
            .unwrap()
            .entries()
            .unwrap()
            .count(),
        2
    );
    clock.advance(60_001);
    assert!(installer.classifier_diagnostic_ports().is_err());
}
