//! Source-owned default intent. Historical source and V2 operation bytes stay unchanged.
use super::*;
use std::{collections::BTreeMap, ops::Deref};

pub const COMPUTE_MANAGEMENT_CHANGE_SCHEMA_V3: &str = "hiroute.compute-management-change/v3";
pub const COMPUTE_MANAGEMENT_MUTATION_SCHEMA_V3: &str = "hiroute.compute-management-mutation/v3";

#[derive(
    schemars::JsonSchema, Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ModelDefaultFieldV1 {
    Tool,
    Vision,
    Streaming,
    ContextTokens,
    MaxOutputTokens,
    NativeReasoning,
}

#[derive(schemars::JsonSchema, Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OfficialModelLocatorV1 {
    pub model_configuration_id: String,
    pub upstream_model_id: String,
    pub connector_id: String,
    pub endpoint_profile_id: String,
    pub protocol_endpoint_id: String,
}
#[derive(schemars::JsonSchema, Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "intent", rename_all = "snake_case", deny_unknown_fields)]
pub enum ModelDefaultPreferenceV1 {
    Custom { value: ModelDefaultValueV1 },
    FollowMetadata,
    // Retained source choices and sealed Operations keep their original bytes.
    PreserveSaved,
    FollowOfficial { locator: OfficialModelLocatorV1 },
}
#[derive(schemars::JsonSchema, Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(untagged)]
pub enum ModelDefaultValueV1 {
    Boolean(bool),
    Tokens(u64),
    Reasoning(NativeReasoningCapabilityV1),
    Unknown(()),
}
pub type SourceDefaultPreferencesV1 =
    BTreeMap<String, BTreeMap<ModelDefaultFieldV1, ModelDefaultPreferenceV1>>;

pub fn validate_source_default_preferences(
    source: Option<&ComputeManagementSourceV2>,
    preferences: &SourceDefaultPreferencesV1,
) -> Result<(), ComputeManagementErrorV2> {
    if preferences.len() > 4096 {
        return Err(ComputeManagementErrorV2::InvalidMutation);
    }
    for (binding, fields) in preferences {
        let model = source
            .and_then(|s| s.models.iter().find(|m| &m.binding_id == binding))
            .ok_or(ComputeManagementErrorV2::InvalidModel)?;
        if fields.is_empty() {
            return Err(ComputeManagementErrorV2::InvalidMutation);
        }
        for (field, policy) in fields {
            if let ModelDefaultPreferenceV1::Custom { value } = policy {
                let valid = match (field, value) {
                    (_, ModelDefaultValueV1::Unknown(())) => true,
                    (
                        ModelDefaultFieldV1::Tool
                        | ModelDefaultFieldV1::Vision
                        | ModelDefaultFieldV1::Streaming,
                        ModelDefaultValueV1::Boolean(_),
                    ) => true,
                    (
                        ModelDefaultFieldV1::ContextTokens | ModelDefaultFieldV1::MaxOutputTokens,
                        ModelDefaultValueV1::Tokens(value),
                    ) => *value > 0,
                    (
                        ModelDefaultFieldV1::NativeReasoning,
                        ModelDefaultValueV1::Reasoning(value),
                    ) => value.validate().is_ok(),
                    _ => false,
                };
                if !valid {
                    return Err(ComputeManagementErrorV2::InvalidCapability);
                }
            }
            if let ModelDefaultPreferenceV1::FollowOfficial { locator } = policy {
                let basis = match field {
                    ModelDefaultFieldV1::Tool => model.capabilities.tool.basis,
                    ModelDefaultFieldV1::Vision => model.capabilities.vision.basis,
                    ModelDefaultFieldV1::Streaming => model.capabilities.streaming.basis,
                    ModelDefaultFieldV1::ContextTokens => model.capabilities.context_tokens.basis,
                    ModelDefaultFieldV1::MaxOutputTokens => {
                        model.capabilities.max_output_tokens.basis
                    }
                    ModelDefaultFieldV1::NativeReasoning => {
                        model.capabilities.native_reasoning.basis
                    }
                };
                if basis == ComputeManagementFactBasisV2::ConnectorVerified {
                    return Err(ComputeManagementErrorV2::InvalidCapability);
                }
                for id in [
                    &locator.model_configuration_id,
                    &locator.upstream_model_id,
                    &locator.connector_id,
                    &locator.endpoint_profile_id,
                    &locator.protocol_endpoint_id,
                ] {
                    validate_identifier(id)?;
                }
                if model.catalog_configuration_id.as_ref() != Some(&locator.model_configuration_id)
                    || model.upstream_model_id != locator.upstream_model_id
                {
                    return Err(ComputeManagementErrorV2::InvalidModel);
                }
            }
        }
    }
    Ok(())
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ComputeManagementMutationV3 {
    pub schema: String,
    pub source_mutation: ComputeManagementMutationV2,
    pub preferences_before: SourceDefaultPreferencesV1,
    pub preferences_after: SourceDefaultPreferencesV1,
    pub change_spec_digest: CanonicalDigest,
}
impl ComputeManagementMutationV3 {
    pub fn validate(&self, spec: &ChangeSpecV1) -> Result<(), ComputeManagementErrorV2> {
        if self.schema != COMPUTE_MANAGEMENT_MUTATION_SCHEMA_V3
            || spec
                .desired_state
                .get("schema")
                .and_then(serde_json::Value::as_str)
                != Some(COMPUTE_MANAGEMENT_CHANGE_SCHEMA_V3)
            || CanonicalDigest::of(spec).map_err(|_| ComputeManagementErrorV2::InvalidDigest)?
                != self.change_spec_digest
            || spec.desired_state.get("default_preferences")
                != Some(
                    &serde_json::to_value(&self.preferences_after)
                        .map_err(|_| ComputeManagementErrorV2::InvalidMutation)?,
                )
        {
            return Err(ComputeManagementErrorV2::InvalidMutation);
        }
        // Verify the original V2 proof against its original desired state, never a rewritten source.
        let mut original = spec.clone();
        original.desired_state = spec
            .desired_state
            .get("change")
            .cloned()
            .ok_or(ComputeManagementErrorV2::InvalidMutation)?;
        self.source_mutation.validate_shape(&original)?;
        validate_source_default_preferences(
            self.source_mutation.expected(),
            &self.preferences_before,
        )?;
        validate_source_default_preferences(self.source_mutation.desired(), &self.preferences_after)
    }
}

/// Version selection is explicit. V2 retains its original serialization and digest validation.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(untagged)]
pub enum ComputeManagementMutation {
    V6(ComputeManagementMutationV6),
    V5(ComputeManagementMutationV5),
    V4(crate::ComputeManagementMutationV4),
    V3(ComputeManagementMutationV3),
    V2(ComputeManagementMutationV2),
}
impl Deref for ComputeManagementMutation {
    type Target = ComputeManagementMutationV2;
    fn deref(&self) -> &Self::Target {
        match self {
            Self::V6(value) => &value.source_mutation,
            Self::V5(value) => &value.source_mutation,
            Self::V4(value) => &value.source_mutation,
            Self::V2(value) => value,
            Self::V3(value) => &value.source_mutation,
        }
    }
}
impl ComputeManagementMutation {
    pub fn validate_for_spec(&self, spec: &ChangeSpecV1) -> Result<(), ComputeManagementErrorV2> {
        match self {
            Self::V6(value) => value.validate(spec),
            Self::V2(value) => value.validate_shape(spec),
            Self::V3(value) => value.validate(spec),
            Self::V5(value) => value.validate(spec),
            Self::V4(value) => value.validate(spec),
        }
    }

    pub fn api_link_change(
        &self,
    ) -> Option<(
        &Option<ComputeSubscriptionApiLinkV1>,
        &Option<ComputeSubscriptionApiLinkV1>,
    )> {
        match self {
            Self::V6(value) => value.source_mutation.api_link_change(),
            Self::V5(value) => Some((&value.api_link_before, &value.api_link_after)),
            _ => None,
        }
    }

    pub fn preferences(
        &self,
    ) -> Option<(&SourceDefaultPreferencesV1, &SourceDefaultPreferencesV1)> {
        match self {
            Self::V6(value) => value.source_mutation.preferences(),
            Self::V5(value) => value.source_mutation.preferences(),
            Self::V4(v) => v.source_mutation.preferences(),
            Self::V2(_) => None,
            Self::V3(v) => Some((&v.preferences_before, &v.preferences_after)),
        }
    }

    pub fn key_budgets(&self) -> Option<&KeyBudgetMutationV1> {
        match self {
            Self::V6(value) => Some(&value.budgets),
            _ => None,
        }
    }

    pub fn network(&self) -> Option<&crate::NativeNetworkMutationV1> {
        match self {
            Self::V6(v) => v.source_mutation.network(),
            Self::V4(v) => Some(&v.network),
            Self::V2(_) | Self::V3(_) | Self::V5(_) => None,
        }
    }
}

/// Shared storage-independent transition. SQLite and enterprise PostgreSQL keep
/// changed model declarations conservative without inventing new default policy.
pub fn management_defaults_after(
    mutation: &ComputeManagementMutation,
    before: &SourceDefaultPreferencesV1,
) -> SourceDefaultPreferencesV1 {
    if let Some((_, after)) = mutation.preferences() {
        return after.clone();
    }
    let mut values = before.clone();
    values.retain(|binding, _| {
        mutation
            .desired()
            .is_some_and(|s| s.models.iter().any(|m| &m.binding_id == binding))
    });
    // V2 did not express a reset. Explicitly changed declarations cannot inherit a V3 default.
    for model in mutation.desired().into_iter().flat_map(|s| &s.models) {
        let old = mutation
            .expected()
            .and_then(|s| s.models.iter().find(|m| m.binding_id == model.binding_id));
        if let Some(fields) = values.get_mut(&model.binding_id) {
            use crate::{ModelDefaultFieldV1::*, ModelDefaultPreferenceV1::PreserveSaved};
            macro_rules! changed {
                ($field:ident, $key:ident) => {
                    if old.is_none_or(|old| old.capabilities.$field != model.capabilities.$field) {
                        fields.insert($key, PreserveSaved);
                    }
                };
            }
            changed!(tool, Tool);
            changed!(vision, Vision);
            changed!(streaming, Streaming);
            changed!(context_tokens, ContextTokens);
            changed!(max_output_tokens, MaxOutputTokens);
            changed!(native_reasoning, NativeReasoning);
        }
    }
    values
}
