//! Editable capability prefill for an explicit recheck of an existing registered source.

use hiroute_domain::{
    MetadataCanonicalModelV1, MetadataCapabilityStateV1, MetadataEndpointBindingV1,
    MetadataTokenStateV1, ModelMetadataCatalogV1, NativeReasoningCapabilityV1, UpstreamProtocol,
};
use hiroute_integrations::{
    NativeCandidateFactBasisV1, NativeCandidateFactValueV1, NativeModelCapabilityDeclarationV1,
    NativeModelDeclarationV1,
};

const FALLBACK_CONTEXT: u64 = 200_000;
const FALLBACK_OUTPUT: u64 = 32_768;

pub(super) fn registered_product_candidates(
    catalog: &ModelMetadataCatalogV1,
    base_url: &str,
    request_path: &str,
    protocol: UpstreamProtocol,
) -> Vec<NativeModelDeclarationV1> {
    let protocol_name = match protocol {
        UpstreamProtocol::ChatCompletions => "openai-chat",
        UpstreamProtocol::Responses => "openai-responses",
        UpstreamProtocol::Messages => "anthropic-messages",
        UpstreamProtocol::GeminiGenerateContent => "google-generate-content",
    };
    let endpoint = format!(
        "{}/{}",
        base_url.trim_end_matches('/'),
        request_path.trim_start_matches('/')
    );
    let matches_interface = |interface: &hiroute_domain::MetadataProductInterfaceV1| {
        interface.protocol == protocol_name
            && interface
                .base_url
                .as_ref()
                .zip(interface.request_path.as_ref())
                .is_some_and(|(base, path)| {
                    format!(
                        "{}/{}",
                        base.trim_end_matches('/'),
                        path.trim_start_matches('/')
                    ) == endpoint
                })
    };
    let products: Vec<_> = catalog
        .access_products
        .iter()
        .filter(|product| product.interfaces.iter().any(&matches_interface))
        .collect();
    let interfaces: std::collections::BTreeSet<_> = products
        .iter()
        .flat_map(|product| {
            product
                .interfaces
                .iter()
                .filter(|interface| matches_interface(interface))
                .map(move |interface| {
                    (
                        product.product_key.as_str(),
                        interface.interface_key.as_str(),
                    )
                })
        })
        .collect();
    let retired: std::collections::BTreeSet<_> = catalog
        .endpoint_bindings
        .iter()
        .filter(|binding| {
            products
                .iter()
                .any(|product| product.product_key == binding.product_key)
                && matches!(binding.lifecycle.as_deref(), Some("deprecated" | "retired"))
        })
        .map(|binding| binding.upstream_model_id.as_str())
        .collect();
    let mut ids: std::collections::BTreeSet<String> = products
        .iter()
        .flat_map(|product| product.documented_upstream_model_ids.iter().cloned())
        .collect();
    ids.extend(
        catalog
            .endpoint_bindings
            .iter()
            .filter(|binding| {
                binding
                    .interface_candidates
                    .iter()
                    .any(|key| interfaces.contains(&(binding.product_key.as_str(), key.as_str())))
            })
            .map(|binding| binding.upstream_model_id.clone()),
    );
    fn unknown<T>() -> NativeCandidateFactValueV1<T> {
        NativeCandidateFactValueV1 {
            value: None,
            basis: NativeCandidateFactBasisV1::Unknown,
        }
    }
    ids.into_iter()
        .filter(|id| !retired.contains(id.as_str()))
        .map(|id| {
            let display_name = matching_binding(catalog, base_url, request_path, protocol, &id)
                .and_then(|(binding, _)| {
                    catalog
                        .canonical_models
                        .iter()
                        .find(|model| model.model_key == binding.model_key)
                })
                .map(|model| model.display_name.clone())
                .unwrap_or_else(|| id.clone());
            let mut declaration = NativeModelDeclarationV1 {
                upstream_model_id: id,
                display_name,
                catalog_configuration_id: None,
                membership: hiroute_application_api::ComputeModelMembershipV2::UserDeclared,
                capabilities: NativeModelCapabilityDeclarationV1 {
                    tool: unknown(),
                    vision: unknown(),
                    streaming: unknown(),
                    context_tokens: unknown(),
                    max_output_tokens: unknown(),
                    native_reasoning: unknown(),
                },
            };
            fill_unknown_registered_model(
                &mut declaration,
                catalog,
                base_url,
                request_path,
                protocol,
            );
            declaration
        })
        .collect()
}

pub(super) fn fill_unknown_registered_model(
    declaration: &mut NativeModelDeclarationV1,
    catalog: &ModelMetadataCatalogV1,
    base_url: &str,
    request_path: &str,
    protocol: UpstreamProtocol,
) {
    let metadata = matching_binding(
        catalog,
        base_url,
        request_path,
        protocol,
        &declaration.upstream_model_id,
    )
    .and_then(|(binding, product_key)| {
        catalog
            .canonical_models
            .iter()
            .find(|model| model.model_key == binding.model_key)
            .map(|model| (model, binding, product_key))
    });
    let (model, binding, product_key) = match metadata {
        Some((model, binding, product_key)) => (Some(model), Some(binding), Some(product_key)),
        None => (None, None, None),
    };
    let overrides = binding.map(|value| &value.capability_overrides);
    let context = overrides
        .and_then(|value| value.context_tokens)
        .or_else(|| model.and_then(|value| known_limit(&value.context_tokens)))
        .unwrap_or(FALLBACK_CONTEXT);
    fill_unknown(&mut declaration.capabilities.context_tokens, context);
    let effective_context = declaration
        .capabilities
        .context_tokens
        .value
        .unwrap_or(context);
    let output = overrides
        .and_then(|value| value.max_output_tokens)
        .or_else(|| model.and_then(|value| known_limit(&value.max_output_tokens)))
        .unwrap_or(FALLBACK_OUTPUT)
        .min(effective_context);
    fill_unknown(&mut declaration.capabilities.max_output_tokens, output);
    fill_unknown(
        &mut declaration.capabilities.tool,
        overrides
            .and_then(|value| value.tool)
            .unwrap_or_else(|| capability(model, "tool", true)),
    );
    fill_unknown(
        &mut declaration.capabilities.vision,
        overrides
            .and_then(|value| value.vision)
            .unwrap_or_else(|| modality(model, "image_input", false)),
    );
    fill_unknown(
        &mut declaration.capabilities.streaming,
        overrides
            .and_then(|value| value.streaming)
            .unwrap_or_else(|| capability(model, "streaming", true)),
    );
    fill_unknown(
        &mut declaration.capabilities.native_reasoning,
        reasoning(model, product_key),
    );
}

fn matching_binding<'a>(
    catalog: &'a ModelMetadataCatalogV1,
    base_url: &str,
    request_path: &str,
    protocol: UpstreamProtocol,
    upstream_model_id: &str,
) -> Option<(&'a MetadataEndpointBindingV1, &'a str)> {
    let protocol_name = match protocol {
        UpstreamProtocol::ChatCompletions => "openai-chat",
        UpstreamProtocol::Responses => "openai-responses",
        UpstreamProtocol::Messages => "anthropic-messages",
        UpstreamProtocol::GeminiGenerateContent => "google-generate-content",
    };
    let endpoint = format!("{}{}", base_url.trim_end_matches('/'), request_path);
    let interfaces: Vec<_> = catalog
        .access_products
        .iter()
        .flat_map(|product| {
            product
                .interfaces
                .iter()
                .map(move |interface| (product, interface))
        })
        .filter(|(_, interface)| {
            interface.protocol == protocol_name
                && interface
                    .base_url
                    .as_ref()
                    .zip(interface.request_path.as_ref())
                    .is_some_and(|(base, path)| {
                        format!("{}{}", base.trim_end_matches('/'), path) == endpoint
                    })
        })
        .collect();
    let mut matches = catalog.endpoint_bindings.iter().filter(|binding| {
        binding.upstream_model_id == upstream_model_id
            && !matches!(binding.lifecycle.as_deref(), Some("deprecated" | "retired"))
            && interfaces.iter().any(|(product, interface)| {
                product.product_key == binding.product_key
                    && binding
                        .interface_candidates
                        .contains(&interface.interface_key)
            })
    });
    let first = matches.next()?;
    if matches.any(|other| {
        other.model_key != first.model_key
            || other.capability_overrides != first.capability_overrides
    }) {
        return None;
    }
    Some((first, first.product_key.as_str()))
}

fn known_limit(limit: &hiroute_domain::MetadataTokenLimitV1) -> Option<u64> {
    (limit.state == MetadataTokenStateV1::Known)
        .then_some(limit.value)
        .flatten()
}

fn state(value: Option<MetadataCapabilityStateV1>, fallback: bool) -> bool {
    match value {
        Some(MetadataCapabilityStateV1::Supported) => true,
        Some(MetadataCapabilityStateV1::Unsupported) => false,
        _ => fallback,
    }
}

fn capability(model: Option<&MetadataCanonicalModelV1>, key: &str, fallback: bool) -> bool {
    state(
        model.and_then(|value| value.capabilities.get(key).copied()),
        fallback,
    )
}

fn modality(model: Option<&MetadataCanonicalModelV1>, key: &str, fallback: bool) -> bool {
    state(
        model.and_then(|value| value.modalities.get(key).copied()),
        fallback,
    )
}

fn reasoning(
    model: Option<&MetadataCanonicalModelV1>,
    product_key: Option<&str>,
) -> NativeReasoningCapabilityV1 {
    let Some(model) = model else {
        return NativeReasoningCapabilityV1::Toggle {
            parameter: "enable_thinking".into(),
        };
    };
    let hint = &model.reasoning;
    let profiles = hint
        .profiles
        .iter()
        .filter(|profile| profile.as_str() != "ultra")
        .cloned()
        .collect::<Vec<_>>();
    if matches!(
        hint.kind.as_str(),
        "discrete"
            | "discrete-or-budget"
            | "discrete-fixed-on"
            | "toggle-plus-discrete"
            | "adaptive-fixed-on"
    ) && !profiles.is_empty()
        && profiles[0] != "provider-default"
    {
        return NativeReasoningCapabilityV1::Discrete {
            parameter: if hint.kind == "adaptive-fixed-on" {
                "claude_adaptive_effort"
            } else {
                "reasoning_effort"
            }
            .into(),
            default_profile: hint
                .default
                .as_ref()
                .filter(|value| profiles.contains(*value))
                .cloned(),
            profiles,
        };
    }
    match hint.kind.as_str() {
        "unsupported" => NativeReasoningCapabilityV1::Fixed {
            profile: "non-thinking".into(),
        },
        "fixed-on" | "discrete-fixed-on" | "adaptive-fixed-on" => {
            NativeReasoningCapabilityV1::Fixed {
                profile: "provider-default".into(),
            }
        }
        _ => NativeReasoningCapabilityV1::Toggle {
            parameter: if product_key == Some("deepseek-platform") {
                "deepseek_thinking"
            } else {
                "enable_thinking"
            }
            .into(),
        },
    }
}

fn fill_unknown<T>(fact: &mut NativeCandidateFactValueV1<T>, value: T) {
    if fact.basis == NativeCandidateFactBasisV1::Unknown {
        *fact = NativeCandidateFactValueV1 {
            value: Some(value),
            basis: NativeCandidateFactBasisV1::UserDeclared,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_recheck_respects_wire_input_budgets_and_preserves_explicit_values() {
        let catalog = crate::release_catalog::current_fixture_catalog();
        let metadata = catalog.model_metadata();
        let openai = "https://api.openai.com/v1";
        let bailian = "https://dashscope.aliyuncs.com/compatible-mode/v1";
        for (base, protocol, path, id, input, output) in [
            (
                openai,
                UpstreamProtocol::ChatCompletions,
                "/chat/completions",
                "gpt-6.3-astra",
                922_000,
                128_000,
            ),
            (
                openai,
                UpstreamProtocol::Responses,
                "/responses",
                "gpt-6.3-astra",
                922_000,
                128_000,
            ),
            (
                bailian,
                UpstreamProtocol::ChatCompletions,
                "/chat/completions",
                "qwen4-35b-a3b",
                200_000,
                32_768,
            ),
            (
                "https://dashscope.aliyuncs.com/apps/anthropic",
                UpstreamProtocol::Messages,
                "/v1/messages",
                "qwen4-35b-a3b",
                200_000,
                32_768,
            ),
            (
                bailian,
                UpstreamProtocol::Responses,
                "/responses",
                "qwen4-35b-a3b",
                200_000,
                32_768,
            ),
            (
                "https://api.anthropic.com",
                UpstreamProtocol::Messages,
                "/v1/messages",
                "claude-opus-5-6",
                872_000,
                128_000,
            ),
        ] {
            let mut offered = registered_product_candidates(metadata, base, path, protocol)
                .into_iter()
                .find(|m| m.upstream_model_id == id)
                .expect("same-product append declaration");
            let limits = &mut offered.capabilities;
            assert_eq!(
                limits.context_tokens.basis,
                NativeCandidateFactBasisV1::UserDeclared
            );
            assert_eq!(limits.context_tokens.value, Some(input), "{id} {path}");
            assert_eq!(limits.max_output_tokens.value, Some(output));
            limits.context_tokens.value = Some(160_000);
            limits.max_output_tokens.value = Some(8_192);
            let explicit = offered.clone();
            fill_unknown_registered_model(&mut offered, metadata, base, path, protocol);
            assert_eq!(offered, explicit);
        }
        let router = registered_product_candidates(
            metadata,
            "https://openrouter.ai/api/v1",
            "/chat/completions",
            UpstreamProtocol::ChatCompletions,
        );
        assert!(!router.iter().any(|m| matches!(
            m.upstream_model_id.as_str(),
            "anthropic/claude-opus-5.6" | "anthropic/claude-sonnet-5.6"
        )));
    }

    #[test]
    fn bailian_shared_qwen_declaration_reaches_every_native_profile() {
        use crate::control::runtime::candidate_execution::materialize_management_candidate;
        use hiroute_application::compute_management::{
            ComputeManagementCompilationFactV2, ComputeManagementCredentialCompilationV2,
            ComputeManagementEligibilityV2,
        };
        use hiroute_domain::{
            CanonicalDigest, ComputeCredentialSelectionV2, ComputeManagedCapabilitiesV2,
            ComputeManagementFactBasisV2, ComputeManagementFactValueV2,
            ComputeManagementProvenanceV2, ComputeManagementTargetV2, ComputeNativeEndpointV3,
            CredentialRefV1,
        };

        fn declared<T: Clone>(
            fact: &NativeCandidateFactValueV1<T>,
        ) -> ComputeManagementFactValueV2<T> {
            assert_eq!(fact.basis, NativeCandidateFactBasisV1::UserDeclared);
            ComputeManagementFactValueV2 {
                value: fact.value.clone(),
                basis: ComputeManagementFactBasisV2::UserDeclared,
            }
        }

        let catalog = crate::release_catalog::current_fixture_catalog();
        let resolved = catalog
            .resolve_connection_option("bailian.payg.cn.v1")
            .unwrap();
        let endpoints = &resolved.endpoint_profile.protocol_endpoints;
        let chat = endpoints
            .iter()
            .min_by_key(|e| e.stable_preference)
            .unwrap();
        assert_eq!(chat.protocol, UpstreamProtocol::ChatCompletions);
        // A primary switch moves endpoints but keeps the original Chat declaration.
        let prefill = registered_product_candidates(
            catalog.model_metadata(),
            &chat.base_url,
            &chat.request_path,
            chat.protocol,
        )
        .into_iter()
        .find(|model| model.upstream_model_id == "qwen4-35b-a3b")
        .unwrap();
        let interfaces: Vec<_> = endpoints
            .iter()
            .map(|e| ComputeNativeEndpointV3 {
                target: ComputeManagementTargetV2 {
                    scheme: "https".into(),
                    authority: e.base_url.strip_prefix("https://").unwrap().into(),
                    port: 443,
                    request_path: e.request_path.clone(),
                    upstream_protocol: e.protocol,
                    protocol_profile_id: e.adapter_ref.clone(),
                    protocol_profile_revision: e.adapter_revision,
                },
                authentication: e.authentication_semantics.clone().unwrap(),
                recheck: None,
            })
            .collect();
        assert_eq!(interfaces.len(), 3);
        let credential_ref = CredentialRefV1::new(
            "credential/scoped-api",
            "source/source-qwen",
            "hirouted",
            "provider-auth",
            interfaces
                .iter()
                .map(|e| e.target.credential_destination().unwrap()),
            1,
        )
        .unwrap();
        for (index, endpoint) in endpoints.iter().enumerate() {
            for manual in [None, Some(420_000)] {
                let mut model = prefill.clone();
                if let Some(value) = manual {
                    model.capabilities.context_tokens.value = Some(value);
                }
                let before = model.clone();
                fill_unknown_registered_model(
                    &mut model,
                    catalog.model_metadata(),
                    &endpoint.base_url,
                    &endpoint.request_path,
                    endpoint.protocol,
                );
                assert_eq!(model, before);
                let caps = model.capabilities;
                let mut additional_native_endpoints = interfaces.clone();
                let primary = additional_native_endpoints.remove(index);
                let fact = ComputeManagementCompilationFactV2 {
                    source_id: "source-qwen".into(),
                    source_revision: 1,
                    source_lineage_digest: CanonicalDigest::of_bytes(b"qwen-source"),
                    binding_id: "binding/qwen".into(),
                    binding_revision: 1,
                    model_ref: "model/qwen".into(),
                    upstream_model_id: model.upstream_model_id,
                    display_name: model.display_name,
                    catalog_configuration_id: model.catalog_configuration_id,
                    eligibility: ComputeManagementEligibilityV2::UserConfirmed,
                    provenance: ComputeManagementProvenanceV2::UserConfigured {
                        configuration_revision: 1,
                        evidence_digest: CanonicalDigest::of_bytes(b"qwen-declaration"),
                    },
                    target: primary.target,
                    authentication: primary.authentication,
                    additional_native_endpoints,
                    capabilities: ComputeManagedCapabilitiesV2 {
                        tool: declared(&caps.tool),
                        vision: declared(&caps.vision),
                        streaming: declared(&caps.streaming),
                        context_tokens: declared(&caps.context_tokens),
                        max_output_tokens: declared(&caps.max_output_tokens),
                        native_reasoning: declared(&caps.native_reasoning),
                    },
                    default_preferences: Default::default(),
                    capability_evidence_digest: CanonicalDigest::of_bytes(b"qwen-capabilities"),
                    native_reasoning: caps.native_reasoning.value.unwrap(),
                    credential: ComputeManagementCredentialCompilationV2::Native {
                        ordered: vec![ComputeCredentialSelectionV2::Credential {
                            credential_ref: credential_ref.clone(),
                        }],
                    },
                };
                let candidate = materialize_management_candidate(&fact, Some(&catalog)).unwrap();
                candidate.validate().unwrap();
                let input = manual.unwrap_or(200_000);
                assert_eq!(candidate.protocol_profiles.len(), 3);
                for face in endpoints {
                    let profile = candidate
                        .protocol_profiles
                        .iter()
                        .find(|p| p.ingress_protocol == face.protocol)
                        .unwrap();
                    assert_eq!(profile.connector.upstream_protocol, face.protocol);
                    let context = &profile.capability.context;
                    assert_eq!(context.max_input_tokens.exact(), Some(&input));
                    assert_eq!(context.max_output_tokens.exact(), Some(&32_768));
                    assert_eq!(
                        context.max_total_tokens.exact(),
                        Some(&Some(input + 32_768))
                    );
                }
            }
        }
    }

    #[test]
    fn saved_token_plan_append_candidates_are_product_scoped_declarations() {
        let catalog = crate::release_catalog::current_fixture_catalog();
        let candidates = registered_product_candidates(
            catalog.model_metadata(),
            "https://token-plan.cn-beijing.maas.aliyuncs.com/compatible-mode/v1",
            "/chat/completions",
            UpstreamProtocol::ChatCompletions,
        );
        assert!(
            candidates.len() > 1,
            "a saved single model must offer other product models"
        );
        assert!(
            candidates
                .iter()
                .any(|model| model.upstream_model_id == "qwen3.6-plus")
        );
        assert!(
            candidates
                .iter()
                .all(|model| model.catalog_configuration_id.is_none()
                    && model.membership
                        == hiroute_application_api::ComputeModelMembershipV2::UserDeclared
                    && model.capabilities.context_tokens.basis
                        == NativeCandidateFactBasisV1::UserDeclared)
        );
        assert!(
            registered_product_candidates(
                catalog.model_metadata(),
                "https://unrelated.example.test/v1",
                "/chat/completions",
                UpstreamProtocol::ChatCompletions
            )
            .is_empty()
        );
    }
}
