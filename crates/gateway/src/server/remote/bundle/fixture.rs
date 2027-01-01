//! Synthetic complete bundles shared by local acceptance and lifecycle regressions.
use hiroute_control_protocol::bundles::manifest_sha256;
use hiroute_control_protocol::snapshots::{
    NATIVE_NETWORK_SNAPSHOT_SCHEMA_V1, NativeNetworkComponentV1, NativeNetworkSourceV1,
    PricingSnapshotV1,
};
use hiroute_control_protocol::v1::{self, sync_config_response};
use hiroute_domain::*;
use hiroute_domain::{CatalogPriceRuleV2, PriceIndexEntryV1, PriceSnapshot};
use sha2::{Digest, Sha256};

use crate::server::core_runtime::profiles::{CandidateProtocolProfile, fixed_reasoning};
use crate::server::publication::{
    AliasPlanV1, CandidateBindingV1, GatewayPublicationSnapshotV3, GrantV1, ModelRouteV2,
    token_sha256,
};
use crate::server::request_plan::IngressProtocol;

pub fn full_response(
    revision: u64,
    now_ms: u64,
    credential_ttl_ms: u64,
    proxy_url: Option<&str>,
) -> v1::SyncConfigResponse {
    response_for_target(revision, now_ms, credential_ttl_ms, proxy_url, None)
}

/// Send synthetic requests to a loopback Responses server without an external supplier.
pub fn loopback_response(now_ms: u64, address: std::net::SocketAddr) -> v1::SyncConfigResponse {
    assert!(address.ip().is_loopback());
    response_for_target(1, now_ms, 120_000, None, Some(address))
}

fn response_for_target(
    revision: u64,
    now_ms: u64,
    credential_ttl_ms: u64,
    proxy_url: Option<&str>,
    loopback: Option<std::net::SocketAddr>,
) -> v1::SyncConfigResponse {
    let workspace = WorkspaceId::default();
    let protocol = IngressProtocol::Responses;
    let mut candidates = Vec::new();
    let mut prices = Vec::new();
    let mut rules = Vec::new();
    let mut sources = Vec::new();
    let mut credentials = Vec::new();
    for (index, name) in ["primary", "fallback"].into_iter().enumerate() {
        let source = format!("source-{name}");
        let binding = format!("binding-{name}");
        let identity = CanonicalDigest::of_bytes(format!("{source}-v{revision}").as_bytes());
        let model = format!("model-{name}");
        let native_model = format!("{name}-v{revision}");
        let offer = format!("offer-{name}-v{revision}");
        let target = match loopback {
            Some(address) => GatewayOperationalTargetV1::UserConfiguredNative {
                uri: format!("http://{address}/v1/responses"),
            },
            None => GatewayOperationalTargetV1::RegisteredHttps {
                uri: format!("https://t08-{name}.invalid/v1/responses"),
            },
        };
        let mut profile = CandidateProtocolProfile::exact_portable_path(
            protocol,
            protocol,
            &native_model,
            fixed_reasoning("fixed"),
        );
        profile.connector.connector_id = "builtin-openai".into();
        profile.capability.model_configuration_id = model.clone();
        let profiles =
            vec![serde_json::from_value(serde_json::to_value(profile).unwrap()).unwrap()];
        let mut references = Vec::new();
        for key in if name == "primary" {
            vec!["a", "b"]
        } else {
            vec!["a"]
        } {
            let reference = format!("credential/{name}-{key}");
            references.push(reference.clone());
            credentials.push(v1::CredentialLease {
                credential_ref: reference,
                key_id: format!("key-{name}-{key}"),
                generation: revision,
                authorization_header: "authorization".into(),
                authorization_value: format!("Bearer enterprise-{name}-{key}-v{revision}")
                    .into_bytes(),
                validity: Some(validity(now_ms, credential_ttl_ms)),
            });
        }
        candidates.push(CandidateBindingV1 {
            local_id: index as u32 + 1,
            stable_target_key: binding.clone(),
            source_binding_id: None,
            billing_class: Some(BillingClass::Paid),
            adapter_id: "builtin-openai".into(),
            credential_refs: references,
            credential_destination_ref: format!("connection-option/{source}"),
            upstream_model_id: native_model.clone(),
            native_transport_model: native_model,
            endpoint: target.uri().to_owned(),
            connector_runtime: ConnectorRuntimeKind::BuiltinNative,
            operational_target_digest: CanonicalDigest::of(&target).unwrap(),
            operational_target: target,
            protocol_profile_digest: CanonicalDigest::of(&profiles).unwrap(),
            protocol_profiles: profiles,
            pricing_identity: Some(GatewayCandidatePricingIdentityV1 {
                source_id: source.clone(),
                source_identity_digest: identity.clone(),
                model_configuration_id: model.clone(),
                actual_offer_ref: offer.clone(),
            }),
        });
        let rule = PriceFactRefV1 {
            id: format!("price-{name}"),
            revision,
            digest: CanonicalDigest::of_bytes(format!("price-{name}-{revision}").as_bytes()),
        };
        rules.push(rule.clone());
        prices.push(PriceIndexEntryV1 {
            target: PriceTargetV1 {
                workspace_id: workspace.clone(),
                source_id: source.clone(),
                source_identity_digest: identity,
                model_identity: PriceModelIdentityV1::CatalogModel(model),
                currency: "USD".into(),
                valuation_kind: PriceValuationKindV1::UsageEstimate,
            },
            execution_binding_id: Some(binding.clone()),
            actual_offer_ref: Some(offer),
            reference_model_offer_ref: None,
            catalog_rules: vec![CatalogPriceRuleV2 {
                rule_ref: rule,
                rates: TokenRatesV1::from_legacy(revision * 1_000_000, revision * 2_000_000),
                schedule: None,
            }],
            legacy_overrides: vec![],
            source_override: None,
        });
        sources.push(NativeNetworkSourceV1 {
            network: NativeSourceNetworkRecordV1 {
                schema: NATIVE_SOURCE_NETWORK_SCHEMA_V1.into(),
                source_id: source.clone(),
                lineage_digest: CanonicalDigest::of_bytes(source.as_bytes()),
                network_revision: revision,
                policy: proxy_url
                    .map_or(NativeNetworkPolicyV1::Direct, |url| {
                        NativeNetworkPolicyV1::Manual {
                            proxy_url: url.into(),
                            no_proxy: String::new(),
                        }
                    })
                    .normalized()
                    .unwrap(),
            },
            binding_ids: vec![binding],
        });
    }
    let publication = GatewayPublicationSnapshotV3::seal(
        workspace.as_str(),
        "enterprise-test-authority",
        1,
        revision,
        "enterprise-memory-fixture/v1",
        vec![AliasPlanV1 {
            served_model_id: "enterprise-smoke".into(),
            purpose: "enterprise memory acceptance".into(),
            agent_plan_revision: revision,
            protocols: vec![protocol],
            overall_timeout_ms: 15_000,
            max_attempts: 6,
            routing: None,
            candidates,
        }],
        vec![GrantV1 {
            consumer: None,
            route_protocols: Default::default(),
            grant_id: format!("enterprise-grant-v{revision}"),
            generation: revision,
            bearer_token_sha256: token_sha256(&format!("enterprise-client-v{revision}")),
            protocol,
            routes: [(
                "enterprise-smoke".into(),
                ModelRouteV2::Plan {
                    plan_id: "legacy/enterprise-smoke".into(),
                    alias: "enterprise-smoke".into(),
                    revision,
                    semantic_digest: CanonicalDigest::of_bytes(
                        format!("enterprise-plan-{revision}").as_bytes(),
                    ),
                },
            )]
            .into(),
        }],
    )
    .unwrap();
    let payload = serde_json::to_vec(&publication).unwrap();
    let prices = PriceSnapshot::build(revision, rules, prices).unwrap();
    credentials.sort_by(|left, right| {
        (&left.credential_ref, &left.key_id, left.generation).cmp(&(
            &right.credential_ref,
            &right.key_id,
            right.generation,
        ))
    });
    let mut manifest = v1::BundleManifest {
        key_spending: None,
        version: Some(v1::BundleVersion {
            workspace_id: workspace.to_string(),
            control_epoch: "enterprise-control-a".into(),
            bundle_revision: revision,
            bundle_sha256: vec![],
        }),
        validity: Some(validity(now_ms, 180_000)),
        publication: Some(v1::SnapshotComponent {
            schema_version: publication.schema_version,
            sha256: Sha256::digest(&payload).to_vec(),
            payload,
        }),
        pricing: Some(
            PricingSnapshotV1::from_snapshot(workspace.clone(), &prices)
                .unwrap()
                .encode()
                .unwrap(),
        ),
        native_network: Some(
            NativeNetworkComponentV1 {
                schema_version: NATIVE_NETWORK_SNAPSHOT_SCHEMA_V1.into(),
                workspace_id: workspace,
                sources,
            }
            .encode()
            .unwrap(),
        ),
        credentials,
        write_hmac_key: Some(v1::HmacKey {
            key_epoch: 1,
            key: vec![17; 32],
            validity: Some(validity(now_ms, 600_000)),
        }),
        ..Default::default()
    };
    seal(&mut manifest);
    v1::SyncConfigResponse {
        target_version: manifest.version.clone(),
        configuration: Some(sync_config_response::Configuration::FullBundle(manifest)),
        ..Default::default()
    }
}

pub fn seal(manifest: &mut v1::BundleManifest) {
    let digest = manifest_sha256(manifest);
    manifest.version.as_mut().unwrap().bundle_sha256 = digest.to_vec();
}

pub fn validity(now_ms: u64, ttl_ms: u64) -> v1::Validity {
    v1::Validity {
        issued_at_unix_ms: now_ms.saturating_sub(1_000),
        expires_at_unix_ms: now_ms + ttl_ms,
    }
}
