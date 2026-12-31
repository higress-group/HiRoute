use hiroute_domain::{
    ConnectorRuntimeKind, GatewayAuthenticationSemanticsV1, GatewayCandidateProtocolProfileV1,
    GatewayConnectorProfileV1, GatewayCriticalFactV1, GatewayErrorSemanticsV1,
    GatewayHeaderSemanticsV1, GatewayNativeReasoningFieldAssignmentV1,
    GatewayNativeReasoningRenderV1, GatewayNativeReasoningValueV1, GatewayReasoningAccountingV1,
    GatewayReasoningControlKindV1, GatewayReasoningProfileCapabilityV1, ModelDefinitionV1,
    ModelEndpointCapabilityV1, ModelNativeReasoningV1, NativeReasoningCapabilityV1,
    NativeReasoningRenderConventionV1, StoredModelCapabilitiesV1, StoredModelSupportV1,
    StoredNativeReasoningV1, UpstreamProtocol,
};

use super::{ProtocolConnectorFacts, ProtocolFace, protocol_label};

const MAX_MATERIALIZED_BUDGET_PROFILES: u64 = 64;

/// Reuse companion controls only for the saved binding's exact catalog model and wire target.
/// A catalog label attached to another product/address/protocol never grants those controls.
pub(super) fn qualified_native_render_convention(
    fact: &hiroute_application::compute_management::ComputeManagementCompilationFactV2,
    catalog: Option<&hiroute_integrations::TrustedReleaseCatalog>,
) -> Option<NativeReasoningRenderConventionV1> {
    let catalog = catalog?;
    let declared = match fact
        .default_preferences
        .get(&hiroute_domain::ModelDefaultFieldV1::NativeReasoning)
    {
        Some(hiroute_domain::ModelDefaultPreferenceV1::Custom {
            value: hiroute_domain::ModelDefaultValueV1::Reasoning(value),
        }) => Some(value),
        Some(hiroute_domain::ModelDefaultPreferenceV1::Custom { .. }) => None,
        _ => fact.capabilities.native_reasoning.value.as_ref(),
    };
    if let Some(NativeReasoningCapabilityV1::Discrete { parameter, .. }) = declared {
        let unknown = hiroute_domain::ComputeManagementFactValueV2 {
            value: None,
            basis: hiroute_domain::ComputeManagementFactBasisV2::Unknown,
        };
        if let Some(default) = hiroute_integrations::compute::missing_api_reasoning_default(
            catalog,
            &fact.provenance,
            &fact.target,
            &fact.authentication,
            &fact.upstream_model_id,
            &unknown,
            None,
        ) && matches!(&default.capability, NativeReasoningCapabilityV1::Discrete {parameter: expected,..} if expected == parameter)
        {
            return default.render_convention;
        }
    }
    let id = fact.catalog_configuration_id.as_deref()?;
    let native = catalog
        .native_reasoning()
        .iter()
        .find(|n| n.model_configuration_id == id)?;
    let convention = native.native_render_convention?;
    if native.capability != fact.native_reasoning
        || native
            .validate_for_protocol(fact.target.upstream_protocol)
            .is_err()
    {
        return None;
    }
    let exact = catalog
        .model_data()
        .model_endpoint_capabilities
        .iter()
        .any(|cap| {
            if cap.model_configuration_id != id
                || cap.upstream_model_id != fact.upstream_model_id
                || cap.upstream_protocol != fact.target.upstream_protocol
                || cap.required_adapter_ref != fact.target.protocol_profile_id
                || cap.required_adapter_revision != fact.target.protocol_profile_revision
            {
                return false;
            }
            catalog.registry().endpoint_profiles.iter().any(|profile| {
                profile.endpoint_profile_id == cap.endpoint_profile_id
                    && profile.revision == cap.endpoint_profile_revision
                    && profile.connector_id == cap.connector_id
                    && profile.connector_revision == cap.connector_revision
                    && profile.protocol_endpoints.iter().any(|endpoint| {
                        endpoint.protocol_endpoint_id == cap.protocol_endpoint_id
                            && endpoint.protocol == fact.target.upstream_protocol
                            && endpoint.authentication_semantics.as_ref()
                                == Some(&fact.authentication)
                            && fact.target.scheme == "https"
                            && fact.target.port == 443
                            && endpoint.base_url.strip_prefix("https://")
                                == Some(fact.target.authority.as_str())
                            && endpoint.request_path == fact.target.request_path
                    })
            })
        });
    exact.then_some(convention)
}

pub(super) fn protocol_profiles(
    connector: &ProtocolConnectorFacts,
    model: &ModelDefinitionV1,
    capability: &ModelEndpointCapabilityV1,
    reasoning: &ModelNativeReasoningV1,
    native_transport_model: &str,
    runtime_kind: ConnectorRuntimeKind,
    protocol_faces: &[ProtocolFace],
) -> Option<Vec<GatewayCandidateProtocolProfileV1>> {
    let mut profiles = Vec::new();
    for ingress in [
        UpstreamProtocol::Responses,
        UpstreamProtocol::ChatCompletions,
        UpstreamProtocol::Messages,
    ] {
        // Only consider faces prepared for this exact source, model and credential pool.
        // A native wire match must also be able to render this binding's reasoning controls.
        let native = protocol_faces
            .iter()
            .filter(|face| face.protocol == ingress);
        let conversions = protocol_faces.iter().filter(|face| {
            face.protocol != ingress
                && match runtime_kind {
                    ConnectorRuntimeKind::BuiltinNative => true,
                    ConnectorRuntimeKind::CpaBridge => {
                        ingress == UpstreamProtocol::Messages
                            && face.protocol == UpstreamProtocol::Responses
                    }
                }
        });
        let Some((face, reasoning_profiles)) = native.chain(conversions).find_map(|face| {
            let profiles = match runtime_kind {
                ConnectorRuntimeKind::CpaBridge => {
                    cpa_reasoning_profiles(reasoning, capability.upstream_protocol, face.protocol)
                }
                ConnectorRuntimeKind::BuiltinNative => reasoning_profiles(reasoning, face.protocol),
            }?;
            (!profiles.is_empty()).then_some((face, profiles))
        }) else {
            continue;
        };
        let upstream_protocol = face.protocol;
        let preferred_profile = match &reasoning.capability {
            NativeReasoningCapabilityV1::Discrete {
                default_profile: Some(profile),
                ..
            } => Some(profile.as_str()),
            _ => None,
        };
        let Some(selected_reasoning_profile_id) = reasoning_profiles
            .iter()
            .find(|profile| Some(profile.profile_id.as_str()) == preferred_profile)
            .or_else(|| reasoning_profiles.first())
            .map(|profile| profile.profile_id.clone())
        else {
            continue;
        };
        profiles.push(GatewayCandidateProtocolProfileV1 {
            follow_request_reasoning: false,
            schema_version: "hiroute.candidate-protocol-profile/v1".into(),
            native_target: face.native_target.clone(),
            path_id: format!(
                "{}-to-{}-{}",
                protocol_label(ingress),
                protocol_label(upstream_protocol),
                capability.capability_id
            ),
            ingress_protocol: ingress,
            adapter_revision: format!(
                "{}@{}",
                face.adapter_ref
                    .as_deref()
                    .unwrap_or(&capability.required_adapter_ref),
                face.adapter_revision
                    .unwrap_or(capability.required_adapter_revision)
            ),
            serializer_revision: "hiroute-target-json/v1".into(),
            decoder_revision: "hiroute-native-response/v1".into(),
            capability: StoredModelCapabilitiesV1 {
                capability_id: capability.capability_id.clone(),
                capability_revision: capability.revision.to_string(),
                model_configuration_id: capability.model_configuration_id.clone(),
                native_model: native_transport_model.to_owned(),
                model_support: StoredModelSupportV1 {
                    tools: GatewayCriticalFactV1::Exact(
                        face.tool_override.unwrap_or(model.capabilities.tool),
                    ),
                    vision: GatewayCriticalFactV1::Exact(model.capabilities.vision),
                },
                max_input_tokens: GatewayCriticalFactV1::Exact(model.capabilities.context_tokens),
                max_output_tokens: GatewayCriticalFactV1::Exact(
                    model.capabilities.max_output_tokens,
                ),
                max_total_tokens: GatewayCriticalFactV1::Exact(
                    model
                        .capabilities
                        .context_tokens
                        .checked_add(model.capabilities.max_output_tokens),
                ),
                native_streaming: GatewayCriticalFactV1::Exact(model.capabilities.streaming),
                reasoning_profiles: reasoning_profiles
                    .iter()
                    .map(StoredNativeReasoningV1::freeze)
                    .collect(),
                selected_reasoning_profile_id,
            }
            .compile(upstream_protocol),
            connector: GatewayConnectorProfileV1 {
                schema_version: "hiroute.connector-profile/v1".into(),
                provider_id: connector.provider_id.clone(),
                endpoint_id: connector.endpoint_id.clone(),
                entitlement_id: connector.entitlement_id.clone(),
                connector_id: connector.connector_id.clone(),
                connector_revision: connector.connector_revision.clone(),
                upstream_protocol,
                request_path: face.request_path.clone(),
                authentication: GatewayCriticalFactV1::Exact(face.authentication.clone()),
                headers: GatewayCriticalFactV1::Exact(GatewayHeaderSemanticsV1 {
                    content_type: "application/json".into(),
                    required_headers: face.required_headers.clone(),
                    forbidden_forward_headers: forbidden_headers(&face.authentication),
                }),
                errors: GatewayCriticalFactV1::Exact(GatewayErrorSemanticsV1 {
                    http_status_typed: true,
                    sse_error_typed: true,
                    retry_after_header: Some("retry-after".into()),
                }),
            },
        });
    }
    (!profiles.is_empty()).then_some(profiles)
}

fn forbidden_headers(authentication: &GatewayAuthenticationSemanticsV1) -> Vec<String> {
    let mut headers = vec!["authorization".into(), "x-api-key".into()];
    if let GatewayAuthenticationSemanticsV1::ApiKeyHeader { header } = authentication
        && !headers.iter().any(|current| current == header)
    {
        headers.push(header.clone());
    }
    headers
}

pub(super) fn reasoning_profiles(
    native: &ModelNativeReasoningV1,
    protocol: UpstreamProtocol,
) -> Option<Vec<GatewayReasoningProfileCapabilityV1>> {
    native.validate_for_protocol(protocol).ok()?;
    let capability = &native.capability;
    if matches!(capability, NativeReasoningCapabilityV1::Discrete { parameter, .. }
        if parameter == "claude_adaptive_effort" && protocol != UpstreamProtocol::Messages)
    {
        return None;
    }
    let make = |profile_id: String,
                control_kind: GatewayReasoningControlKindV1,
                render: GatewayNativeReasoningRenderV1| {
        GatewayReasoningProfileCapabilityV1 {
            profile_id,
            control_kind,
            render,
            accounting: GatewayReasoningAccountingV1::WithinOutputCap,
            additional_reservation_tokens: 0,
        }
    };
    let mut values = match capability {
        NativeReasoningCapabilityV1::Fixed { profile } => vec![make(
            profile.clone(),
            GatewayReasoningControlKindV1::Fixed,
            GatewayNativeReasoningRenderV1::NoControlParameter,
        )],
        NativeReasoningCapabilityV1::Toggle { parameter } => [false, true]
            .into_iter()
            .map(|enabled| {
                make(
                    if enabled { "enabled" } else { "disabled" }.into(),
                    GatewayReasoningControlKindV1::Toggle,
                    GatewayNativeReasoningRenderV1::ExactFields {
                        protocol,
                        fields: toggle_fields(parameter, enabled, protocol),
                    },
                )
            })
            .collect(),
        NativeReasoningCapabilityV1::Discrete {
            parameter,
            profiles,
            ..
        } => profiles
            .iter()
            .map(|profile| {
                make(
                    profile.clone(),
                    GatewayReasoningControlKindV1::Discrete,
                    GatewayNativeReasoningRenderV1::ExactFields {
                        protocol,
                        fields: if parameter == "claude_adaptive_effort"
                            && protocol == UpstreamProtocol::Messages
                        {
                            vec![
                                field(
                                    "output_config.effort",
                                    GatewayNativeReasoningValueV1::String(profile.clone()),
                                    protocol,
                                ),
                                field(
                                    "thinking.type",
                                    GatewayNativeReasoningValueV1::String("adaptive".into()),
                                    protocol,
                                ),
                            ]
                        } else if parameter == "reasoning_effort"
                            && protocol == UpstreamProtocol::Messages
                        {
                            vec![
                                field(
                                    "output_config.effort",
                                    GatewayNativeReasoningValueV1::String(profile.clone()),
                                    protocol,
                                ),
                                field(
                                    "thinking.type",
                                    GatewayNativeReasoningValueV1::String("enabled".into()),
                                    protocol,
                                ),
                            ]
                        } else {
                            vec![field(
                                parameter,
                                GatewayNativeReasoningValueV1::String(profile.clone()),
                                protocol,
                            )]
                        },
                    },
                )
            })
            .collect(),
        NativeReasoningCapabilityV1::Budget {
            parameter,
            minimum_tokens,
            maximum_tokens,
            step_tokens,
        } => {
            if protocol == UpstreamProtocol::Responses {
                return None;
            }
            let count = u64::from((maximum_tokens - minimum_tokens) / step_tokens) + 1;
            if count > MAX_MATERIALIZED_BUDGET_PROFILES {
                return None;
            }
            (*minimum_tokens..=*maximum_tokens)
                .step_by(*step_tokens as usize)
                .map(|tokens| {
                    let value = u64::from(tokens);
                    make(
                        format!("budget-{tokens}"),
                        GatewayReasoningControlKindV1::Budget,
                        GatewayNativeReasoningRenderV1::ExactBudget {
                            protocol,
                            fields: {
                                let mut fields = vec![field(
                                    parameter,
                                    GatewayNativeReasoningValueV1::U64(value),
                                    protocol,
                                )];
                                if protocol == UpstreamProtocol::Messages {
                                    fields.push(field(
                                        "thinking.type",
                                        GatewayNativeReasoningValueV1::String("enabled".into()),
                                        protocol,
                                    ));
                                }
                                fields
                            },
                            budget_path: parameter_path(parameter, protocol),
                            selected_tokens: value,
                            min_tokens: u64::from(*minimum_tokens),
                            max_tokens: u64::from(*maximum_tokens),
                            step_tokens: u64::from(*step_tokens),
                        },
                    )
                })
                .collect()
        }
    };
    if native.native_render_convention
        == Some(NativeReasoningRenderConventionV1::ClaudeAdaptiveEffortMessages)
    {
        for profile in &mut values {
            let GatewayNativeReasoningRenderV1::ExactFields { fields, .. } = &mut profile.render
            else {
                return None;
            };
            fields.push(field(
                "thinking.type",
                GatewayNativeReasoningValueV1::String("adaptive".into()),
                protocol,
            ));
        }
    }
    if native.native_render_convention == Some(NativeReasoningRenderConventionV1::ZhipuThinkingChat)
    {
        for profile in &mut values {
            let GatewayNativeReasoningRenderV1::ExactFields { fields, .. } = &mut profile.render
            else {
                return None;
            };
            fields.push(field(
                "thinking.type",
                GatewayNativeReasoningValueV1::String("enabled".into()),
                protocol,
            ));
            fields.push(field(
                "thinking.clear_thinking",
                GatewayNativeReasoningValueV1::Bool(false),
                protocol,
            ));
        }
    }
    Some(values)
}

pub(super) fn cpa_reasoning_profiles(
    native: &ModelNativeReasoningV1,
    registered_protocol: UpstreamProtocol,
    face_protocol: UpstreamProtocol,
) -> Option<Vec<GatewayReasoningProfileCapabilityV1>> {
    native.validate_for_protocol(registered_protocol).ok()?;
    if face_protocol != UpstreamProtocol::Messages
        || registered_protocol == UpstreamProtocol::Messages
    {
        return reasoning_profiles(native, face_protocol);
    }
    let NativeReasoningCapabilityV1::Discrete { profiles, .. } = &native.capability else {
        return None;
    };
    Some(
        profiles
            .iter()
            .map(|profile| GatewayReasoningProfileCapabilityV1 {
                profile_id: profile.clone(),
                control_kind: GatewayReasoningControlKindV1::Discrete,
                render: GatewayNativeReasoningRenderV1::ExactFields {
                    protocol: UpstreamProtocol::Messages,
                    fields: vec![
                        field(
                            "output_config.effort",
                            GatewayNativeReasoningValueV1::String(profile.clone()),
                            UpstreamProtocol::Messages,
                        ),
                        field(
                            "thinking.type",
                            GatewayNativeReasoningValueV1::String("adaptive".into()),
                            UpstreamProtocol::Messages,
                        ),
                    ],
                },
                accounting: GatewayReasoningAccountingV1::WithinOutputCap,
                additional_reservation_tokens: 0,
            })
            .collect(),
    )
}

pub(super) fn field(
    parameter: &str,
    value: GatewayNativeReasoningValueV1,
    protocol: UpstreamProtocol,
) -> GatewayNativeReasoningFieldAssignmentV1 {
    GatewayNativeReasoningFieldAssignmentV1 {
        path: parameter_path(parameter, protocol),
        value,
    }
}

pub(super) fn parameter_path(parameter: &str, protocol: UpstreamProtocol) -> Vec<String> {
    GatewayNativeReasoningFieldAssignmentV1::parameter_path(parameter, protocol)
}

fn toggle_fields(
    parameter: &str,
    enabled: bool,
    protocol: UpstreamProtocol,
) -> Vec<GatewayNativeReasoningFieldAssignmentV1> {
    match protocol {
        UpstreamProtocol::Responses => vec![field(
            "reasoning.effort",
            GatewayNativeReasoningValueV1::String(if enabled { "low" } else { "none" }.into()),
            protocol,
        )],
        UpstreamProtocol::Messages => {
            let mut fields = vec![field(
                "thinking.type",
                GatewayNativeReasoningValueV1::String(
                    if enabled { "enabled" } else { "disabled" }.into(),
                ),
                protocol,
            )];
            if enabled {
                fields.push(field(
                    "thinking.budget_tokens",
                    GatewayNativeReasoningValueV1::U64(1024),
                    protocol,
                ));
            }
            fields
        }
        UpstreamProtocol::ChatCompletions if parameter == "deepseek_thinking" => vec![field(
            "thinking.type",
            GatewayNativeReasoningValueV1::String(
                if enabled { "enabled" } else { "disabled" }.into(),
            ),
            protocol,
        )],
        UpstreamProtocol::ChatCompletions => vec![field(
            parameter,
            GatewayNativeReasoningValueV1::Bool(enabled),
            protocol,
        )],
        // Gemini thinking controls are model-family-dependent (2.5 thinkingBudget
        // vs 3.x thinkingLevel); no generic toggle value is correct for both, so
        // the toggle renders nothing until metadata-owned conventions qualify it.
        UpstreamProtocol::GeminiGenerateContent => vec![],
    }
}
