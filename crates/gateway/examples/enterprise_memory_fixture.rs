//! Produce synthetic shared-wire responses for the real-process acceptance harness.
use base64::Engine;
use hiroute_control_protocol::v1::{self, sync_config_response};
use hiroute_gateway::server::publication::{
    AliasComplexityClassifierV1, AliasCostPolicyV1, AliasGroupIdV1, AliasModelGroupV1,
    AliasRequestOwnedRouteV1, AliasRoutingV1, GatewayPublicationSnapshotV3,
};
use hiroute_gateway::server::remote::bundle::fixture;
use sha2::{Digest, Sha256};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    if args.len() != 5 {
        return Err("expected MODE REVISION NOW_MS CREDENTIAL_TTL_MS PROXY_OR_DASH".into());
    }
    let revision = args[1].parse()?;
    let now_ms = args[2].parse()?;
    let credential_ttl_ms = args[3].parse()?;
    let proxy = (args[4] != "-").then_some(args[4].as_str());
    let identity_rotation = matches!(
        args[0].as_str(),
        "identity-rotate" | "identity-epoch-only" | "classified-reasoning-rotate"
    );
    let mut response = fixture::full_response(
        if identity_rotation { 1 } else { revision },
        now_ms,
        credential_ttl_ms,
        proxy,
    );
    let Some(sync_config_response::Configuration::FullBundle(manifest)) =
        response.configuration.as_mut()
    else {
        unreachable!()
    };
    match args[0].as_str() {
        "full" => {}
        "classified-custom"
        | "classified-reasoning"
        | "classified-reasoning-rotate"
        | "reasoning" => {
            let component = manifest.publication.as_mut().unwrap();
            let mut publication: GatewayPublicationSnapshotV3 =
                serde_json::from_slice(&component.payload)?;
            if args[0] != "reasoning" {
                let endpoint = std::env::var("T25_CLASSIFIER_URL")?;
                publication.aliases[0].routing = Some(AliasRoutingV1 {
                    agent_plan_id: "legacy/enterprise-smoke".into(),
                    plan_display_name: None,
                    codex_parallel_tool_calls: None,
                    request_owned: AliasRequestOwnedRouteV1::Classified {
                        native_protocol: None,
                        judgment: None,
                        reselect_on_user_message: true,
                        classifier: AliasComplexityClassifierV1 {
                            revision: "t25-classifier/v1".into(),
                            mode: hiroute_domain::ComplexityClassifierModeV1::DecisionService {
                                service: Box::new(hiroute_domain::DecisionServiceV1 {
                                    id: "t25-decision".into(),
                                    revision: 1,
                                    name: "T25 history acceptance".into(),
                                    connection: hiroute_domain::DecisionConnectionV1::Custom {
                                        endpoint,
                                        timeout_ms:
                                            hiroute_domain::DEFAULT_REST_CLASSIFIER_TIMEOUT_MS,
                                        auth_header: None,
                                    },
                                }),
                            },
                            user_keywords: vec![],
                        },
                        simple_groups: vec![AliasGroupIdV1::Economy],
                        complex_groups: vec![AliasGroupIdV1::Primary],
                    },
                    groups: vec![
                        AliasModelGroupV1 {
                            group_id: AliasGroupIdV1::Economy,
                            candidate_local_ids: vec![1],
                        },
                        AliasModelGroupV1 {
                            group_id: AliasGroupIdV1::Primary,
                            candidate_local_ids: vec![2],
                        },
                    ],
                });
            }
            if matches!(
                args[0].as_str(),
                "reasoning" | "classified-reasoning" | "classified-reasoning-rotate"
            ) {
                enable_reasoning(&mut publication)?;
            }
            publication.payload_digest = publication.canonical_digest()?;
            publication.validate()?;
            component.payload = serde_json::to_vec(&publication)?;
            component.sha256 = Sha256::digest(&component.payload).to_vec();
        }
        "quota" | "quota-decision" => {
            let component = manifest.publication.as_mut().unwrap();
            let mut publication: GatewayPublicationSnapshotV3 =
                serde_json::from_slice(&component.payload)?;
            let workspace = hiroute_domain::WorkspaceId::default();
            let original = hiroute_control_protocol::snapshots::PricingSnapshotV1::decode(
                manifest.pricing.as_ref().unwrap(),
                &workspace,
            )?;
            let mut entries = original.entries().cloned().collect::<Vec<_>>();
            for entry in &mut entries {
                for rule in &mut entry.catalog_rules {
                    rule.rates.cache_read =
                        hiroute_domain::TokenRateV1::known(revision * 1_000_000);
                    rule.rates.cache_write =
                        hiroute_domain::TokenRateV1::known(revision * 1_000_000);
                }
            }
            let prices = hiroute_application::prices::PriceSnapshot::build(
                original.generation_ref().configuration_revision,
                original.generation_ref().catalog_refs.clone(),
                entries,
            )?;
            manifest.pricing = Some(
                hiroute_control_protocol::snapshots::PricingSnapshotV1::from_snapshot(
                    workspace, &prices,
                )?
                .encode()?,
            );
            let mut budgets = Vec::new();
            let mut bindings = Vec::new();
            // Small exact model bounds keep the business acceptance ledger readable.
            for candidate in &mut publication.aliases[0].candidates {
                for profile in &mut candidate.protocol_profiles {
                    profile.capability.context.max_input_tokens =
                        hiroute_domain::GatewayCriticalFactV1::Exact(4096);
                    profile.capability.context.max_output_tokens =
                        hiroute_domain::GatewayCriticalFactV1::Exact(10);
                }
                candidate.protocol_profile_digest =
                    hiroute_domain::CanonicalDigest::of(&candidate.protocol_profiles)?;
            }
            for (index, source) in ["source-primary", "source-fallback"]
                .into_iter()
                .enumerate()
            {
                let budget_id = format!("quota/{source}");
                let budget = hiroute_control_protocol::snapshots::KeySpendingBudgetV1 {
                    definition: hiroute_domain::KeyBudgetDefinitionV1 {
                        budget_id: budget_id.clone(),
                        revision: 1,
                        display_name: "Synthetic acceptance quota".into(),
                        policy: hiroute_domain::KeyBudgetPolicyV1 {
                            currency: "USD".into(),
                            amount_micros: std::env::var("T29_BALANCE")
                                .ok()
                                .and_then(|value| value.parse().ok())
                                .unwrap_or(4116),
                            renewal: None,
                        },
                    },
                    budget_epoch: 1,
                    period_id: std::env::var("T29_PERIOD")
                        .unwrap_or_else(|_| "t29-fixed-period".into()),
                    expires_at_unix_ms: now_ms + 180_000,
                };
                for credential in &manifest.credentials {
                    if credential.key_id.starts_with(if index == 0 {
                        "key-primary"
                    } else {
                        "key-fallback"
                    }) {
                        bindings.push(hiroute_control_protocol::snapshots::KeySpendingBindingV1 {
                            key_id: credential.key_id.clone(),
                            generation: credential.generation,
                            source_id: source.into(),
                            budget_id: budget_id.clone(),
                        });
                    }
                }
                budgets.push(budget);
            }
            if args[0] == "quota-decision" {
                use hiroute_domain::*;
                let lineage = CanonicalDigest::of_bytes(b"source-primary");
                let service: DecisionServiceV2 = serde_json::from_value(serde_json::json!({
                    "schema":"hiroute.decision-service/v2","id":"t29-decision","revision":1,"name":"Quota decision acceptance",
                    "connection":{"kind":"native","provider":"openai","wire_protocol":"openai_decisions","model":"quota-decision","endpoint":"https://t08-primary.invalid/v1/decisions","timeout_ms":10000,
                    "authentication":{"kind":"shared_source","source_id":"source-primary","source_lineage_digest":lineage}}
                }))?;
                let binding = DecisionCredentialBindingV1::for_service(&service)?.unwrap();
                manifest.credentials.push(v1::CredentialLease {
                    credential_ref: "credential/decision".into(),
                    key_id: "key-decision-a".into(),
                    generation: 1,
                    authorization_header: "authorization".into(),
                    authorization_value: b"Bearer enterprise-decision-a-v1".to_vec(),
                    validity: Some(fixture::validity(now_ms, credential_ttl_ms)),
                });
                manifest.credentials.sort_by(|a, b| {
                    (&a.credential_ref, &a.key_id, a.generation).cmp(&(
                        &b.credential_ref,
                        &b.key_id,
                        b.generation,
                    ))
                });
                manifest.decision_source_credentials = vec![v1::DecisionSourceCredentials {
                    source_id: "source-primary".into(),
                    source_lineage_digest: lineage.to_string(),
                    credential_refs: vec!["credential/decision".into()],
                }];
                bindings = vec![hiroute_control_protocol::snapshots::KeySpendingBindingV1 {
                    key_id: "key-decision-a".into(),
                    generation: 1,
                    source_id: "source-primary".into(),
                    budget_id: "quota/source-primary".into(),
                }];
                let model = CanonicalDigest::of(&(
                    &binding.endpoint,
                    binding.wire_protocol,
                    &binding.model,
                ))?;
                let mut entries = prices.entries().cloned().collect::<Vec<_>>();
                let mut entry = entries[0].clone();
                entry.execution_binding_id = None;
                entry.target.source_id = "source-primary".into();
                entry.target.source_identity_digest = lineage;
                entry.target.model_identity =
                    PriceModelIdentityV1::LocalModel(format!("decision/{}", &model.as_str()[7..]));
                entry.catalog_rules[0].rates.output = TokenRateV1::known(0);
                entry.catalog_rules[0].rule_ref = PriceFactRefV1 {
                    id: "price-decision".into(),
                    revision: 1,
                    digest: CanonicalDigest::of(&entry.catalog_rules[0].rates)?,
                };
                let mut refs = prices.generation_ref().catalog_refs.clone();
                refs.push(entry.catalog_rules[0].rule_ref.clone());
                entries.push(entry);
                let prices = hiroute_application::prices::PriceSnapshot::build(1, refs, entries)?;
                manifest.pricing = Some(
                    hiroute_control_protocol::snapshots::PricingSnapshotV1::from_snapshot(
                        WorkspaceId::default(),
                        &prices,
                    )?
                    .encode()?,
                );
                publication.aliases[0].routing = Some(AliasRoutingV1 {
                    agent_plan_id: "legacy/enterprise-smoke".into(),
                    plan_display_name: None,
                    codex_parallel_tool_calls: None,
                    request_owned: AliasRequestOwnedRouteV1::Classified {
                        native_protocol: None,
                        judgment: Some(JudgmentSettingsV1::default()),
                        reselect_on_user_message: true,
                        classifier: AliasComplexityClassifierV1 {
                            revision: "t29-decision/v1".into(),
                            mode: ComplexityClassifierModeV1::DecisionServiceV2 {
                                service: Box::new(service),
                            },
                            user_keywords: vec![],
                        },
                        simple_groups: vec![AliasGroupIdV1::Economy],
                        complex_groups: vec![AliasGroupIdV1::Primary],
                    },
                    groups: vec![
                        AliasModelGroupV1 {
                            group_id: AliasGroupIdV1::Economy,
                            candidate_local_ids: vec![1],
                        },
                        AliasModelGroupV1 {
                            group_id: AliasGroupIdV1::Primary,
                            candidate_local_ids: vec![2],
                        },
                    ],
                });
            } else {
                publication.aliases[0].routing = Some(AliasRoutingV1 {
                    agent_plan_id: "legacy/enterprise-smoke".into(),
                    plan_display_name: None,
                    codex_parallel_tool_calls: None,
                    request_owned: AliasRequestOwnedRouteV1::Ordered {
                        cost_policy: AliasCostPolicyV1::ApiEquivalent,
                        ordered_groups: vec![AliasGroupIdV1::Custom],
                    },
                    groups: vec![AliasModelGroupV1 {
                        group_id: AliasGroupIdV1::Custom,
                        candidate_local_ids: vec![1, 2],
                    }],
                });
            }
            publication.payload_digest = publication.canonical_digest()?;
            component.payload = serde_json::to_vec(&publication)?;
            component.sha256 = Sha256::digest(&component.payload).to_vec();
            if let Ok(path) = std::env::var("T29_QUOTA_SEED_RECEIPT") {
                let rows = budgets.iter().map(|budget| Ok(serde_json::json!({
                    "address":budget.ledger_address("personal/default","enterprise-control-a"),
                    "policy":budget.ledger_policy_digest()?.as_str(), "balance_micros":budget.definition.policy.amount_micros,
                    "budget":budget,
                }))).collect::<Result<Vec<_>,hiroute_domain::CanonicalDigestError>>()?;
                std::fs::write(path, serde_json::to_vec_pretty(&rows)?)?;
            }
            manifest.key_spending = Some(
                hiroute_control_protocol::snapshots::KeySpendingSnapshotV1 {
                    schema_version:
                        hiroute_control_protocol::snapshots::KEY_SPENDING_SNAPSHOT_SCHEMA_V1.into(),
                    budgets,
                    bindings,
                }
                .encode()?,
            );
        }
        "context-hold" => {
            let component = manifest.publication.as_mut().unwrap();
            let mut publication: GatewayPublicationSnapshotV3 =
                serde_json::from_slice(&component.payload)?;
            publication.aliases[0].routing = Some(AliasRoutingV1 {
                agent_plan_id: "legacy/enterprise-smoke".into(),
                plan_display_name: None,
                codex_parallel_tool_calls: None,
                request_owned: AliasRequestOwnedRouteV1::Ordered {
                    cost_policy: AliasCostPolicyV1::ApiEquivalent,
                    ordered_groups: vec![AliasGroupIdV1::Custom],
                },
                groups: vec![AliasModelGroupV1 {
                    group_id: AliasGroupIdV1::Custom,
                    candidate_local_ids: vec![1, 2],
                }],
            });
            publication.payload_digest = publication.canonical_digest()?;
            component.payload = serde_json::to_vec(&publication)?;
            component.sha256 = Sha256::digest(&component.payload).to_vec();
        }
        "missing-credential" => {
            manifest.credentials.pop();
        }
        "bad-component" => {
            manifest.pricing.as_mut().unwrap().payload.push(b' ');
        }
        "unchanged" => {}
        "identity-rotate" | "identity-epoch-only" => {
            manifest.version.as_mut().unwrap().bundle_revision = revision;
            manifest.write_hmac_key.as_mut().unwrap().key_epoch = 2;
            if args[0] == "identity-rotate" {
                manifest.write_hmac_key.as_mut().unwrap().key = vec![34; 32];
            }
            manifest.previous_read_hmac_key = Some(v1::HmacKey {
                key_epoch: 1,
                key: vec![17; 32],
                validity: Some(fixture::validity(now_ms, 20_000)),
            });
        }
        _ => return Err("unknown fixture mode".into()),
    }
    if args[0] == "classified-reasoning-rotate" {
        if !(2..=15).contains(&revision) {
            return Err("rotation fixture supports epochs 2 through 15".into());
        }
        manifest.version.as_mut().unwrap().bundle_revision = revision;
        manifest.write_hmac_key.as_mut().unwrap().key_epoch = revision;
        manifest.write_hmac_key.as_mut().unwrap().key = vec![(17 * revision) as u8; 32];
        manifest.previous_read_hmac_key = Some(v1::HmacKey {
            key_epoch: revision - 1,
            key: vec![(17 * (revision - 1)) as u8; 32],
            validity: Some(fixture::validity(now_ms, 20_000)),
        });
    }
    fixture::seal(manifest);
    let version = manifest.version.clone();
    if args[0] == "unchanged" {
        response.configuration = Some(sync_config_response::Configuration::Unchanged(
            v1::UnchangedBundle {
                version: version.clone(),
                validity: Some(fixture::validity(now_ms, 300_000)),
            },
        ));
    }
    response.target_version = version;
    if args[0].starts_with("quota") {
        use hiroute_gateway::server::remote::bundle::{BundleClock, BundleInstaller, ClockSample};
        struct Clock(u64);
        impl BundleClock for Clock {
            fn sample(&self) -> ClockSample {
                ClockSample {
                    unix_ms: self.0,
                    monotonic: std::time::Instant::now(),
                }
            }
        }
        let installer = BundleInstaller::new(
            hiroute_domain::WorkspaceId::default(),
            std::sync::Arc::new(Clock(now_ms)),
            hiroute_domain::NativeProxyEnvironmentV1::from_variables("quota-fixture".into(), []),
        )?;
        installer.apply_verified_response(&response)?;
    }
    let bytes = hiroute_control_protocol::bundles::encode_sync_response(&response);
    println!(
        "{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    );
    Ok(())
}

fn enable_reasoning(
    publication: &mut GatewayPublicationSnapshotV3,
) -> Result<(), Box<dyn std::error::Error>> {
    use hiroute_gateway::server::core_runtime::profiles::{
        CandidateProtocolProfile, Fidelity, NativeProviderStateEmission,
    };
    for candidate in &mut publication.aliases[0].candidates {
        for profile in &mut candidate.protocol_profiles {
            let mut native: CandidateProtocolProfile =
                serde_json::from_value(serde_json::to_value(&*profile)?)?;
            native.capability.native_provider_state = NativeProviderStateEmission::Native;
            native.capability.request.provider_state = Fidelity::Exact;
            native.capability.response.provider_state = Fidelity::Exact;
            *profile = serde_json::from_value(serde_json::to_value(native)?)?;
        }
        candidate.protocol_profile_digest =
            hiroute_domain::CanonicalDigest::of(&candidate.protocol_profiles)?;
    }
    Ok(())
}
