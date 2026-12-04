use std::collections::BTreeMap;
use std::sync::Arc;

use crate::content_ref::{
    ContentRef, ContentValueExt, JsonValueExt, MARKER_PREFIX, data_uri_payload_ref,
};
use crate::replay::ReplayStore;
use crate::responses_reasoning::ReasoningReplayProjection;
use crate::server::core_runtime::model_ir::{
    ContentPart, ImageSource, ModelRequestIRV1, ToolKindV1, ToolOutput,
};
use crate::server::core_runtime::profiles::{
    CandidateContextDemand, CandidateProtocolProfile, ContextProjector,
};
use crate::server::request_plan::IngressProtocol;

use super::{
    ChatToolProjection, ProtocolAdapterError, serialize_chat, serialize_gemini,
    serialize_messages, serialize_responses, validate_message_shapes,
};

#[derive(Clone, Debug)]
pub struct PreparedNativeTemplate {
    pub protocol: IngressProtocol,
    pub path: String,
    pub(crate) bytes: Arc<[u8]>,
    pub(crate) replacements: Arc<[TemplateReplacement]>,
    pub wire_len: usize,
    pub context: Option<CandidateContextDemand>,
    pub capability_id: String,
    pub connector_id: String,
    pub adapter_revision: String,
    pub serializer_revision: String,
    pub decoder_revision: String,
    pub reasoning_profile_id: String,
    pub(crate) chat_tool_projection: Option<ChatToolProjection>,
    pub(crate) function_encoding_projection: super::super::FunctionEncodingProjection,
    pub(crate) request_projection_loss: super::RequestProjectionLoss,
    pub(crate) reasoning_history_removed: usize,
}

/// Structural JSON plus replay-backed substitutions shared by provider and
/// classifier requests. The template itself stays bounded by request shape;
/// referenced content is read only by the sequential body encoder.
#[derive(Clone, Debug)]
pub(crate) struct PreparedReplayTemplate {
    pub(crate) bytes: Arc<[u8]>,
    pub(crate) replacements: Arc<[TemplateReplacement]>,
    pub(crate) wire_len: usize,
}

#[derive(Clone, Debug)]
pub(crate) struct TemplateReplacement {
    pub start: usize,
    pub end: usize,
    pub content: ContentRef,
    pub encoding: ReplacementEncoding,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ReplacementEncoding {
    JsonString,
    RawJson,
    /// The replay bytes are one complete JSON value embedded inside a JSON
    /// object that is itself serialized into an outer JSON string.
    RawJsonInJsonString,
}

impl PreparedNativeTemplate {
    pub(crate) fn retained_bytes(&self) -> Option<usize> {
        [
            self.bytes.len(),
            self.replacements
                .len()
                .checked_mul(std::mem::size_of::<TemplateReplacement>())?,
            self.path.capacity(),
            self.capability_id.capacity(),
            self.connector_id.capacity(),
            self.adapter_revision.capacity(),
            self.serializer_revision.capacity(),
            self.decoder_revision.capacity(),
            self.reasoning_profile_id.capacity(),
            match &self.chat_tool_projection {
                Some(projection) => projection.retained_bytes()?,
                None => 0,
            },
            4 * std::mem::size_of::<usize>(),
            std::mem::size_of::<super::RequestProjectionLoss>(),
        ]
        .into_iter()
        .try_fold(0_usize, usize::checked_add)
    }
}

impl PreparedReplayTemplate {
    pub(crate) fn retained_bytes(&self) -> Option<usize> {
        self.replacements
            .len()
            .checked_mul(std::mem::size_of::<TemplateReplacement>())?
            .checked_add(self.bytes.len())
            .and_then(|bytes| bytes.checked_add(3 * std::mem::size_of::<usize>()))
    }

    pub(crate) fn release_storage(&mut self) {
        self.bytes = Arc::from([]);
        self.replacements = Arc::from([]);
    }
}

/// Produces a bounded structural JSON template. Large strings remain markers
/// whose exact escaped lengths are already carried by `ContentRef`; no content
/// bytes are read while Planner computes candidate context demand.
pub fn project_candidate_request_template(
    request: &ModelRequestIRV1,
    profile: &CandidateProtocolProfile,
) -> Result<PreparedNativeTemplate, ProtocolAdapterError> {
    project_candidate_request_template_with_history(
        request,
        profile,
        None,
        ReasoningReplayProjection::default(),
        None,
    )
}

#[cfg(test)]
pub(crate) fn project_candidate_request_template_with_cleanup(
    request: &ModelRequestIRV1,
    profile: &CandidateProtocolProfile,
    omit_reasoning_prefix: Option<usize>,
) -> Result<PreparedNativeTemplate, ProtocolAdapterError> {
    project_candidate_request_template_with_history(
        request,
        profile,
        omit_reasoning_prefix,
        ReasoningReplayProjection::default(),
        None,
    )
}

pub(crate) fn project_candidate_request_template_with_history(
    request: &ModelRequestIRV1,
    profile: &CandidateProtocolProfile,
    omit_reasoning_prefix: Option<usize>,
    reasoning_replay: ReasoningReplayProjection<'_>,
    replay: Option<&ReplayStore>,
) -> Result<PreparedNativeTemplate, ProtocolAdapterError> {
    let requirements = request.requirements();
    let reasoning = profile.validate(&requirements)?;
    let native = request.native_body.is_some()
        && request.ingress_protocol == profile.capability.upstream_protocol;
    let reasoning_replay = if native && request.ingress_protocol == IngressProtocol::Responses {
        reasoning_replay
    } else {
        ReasoningReplayProjection::default()
    };
    let request_projection_loss = if native {
        super::RequestProjectionLoss::default()
    } else {
        validate_message_shapes(request, profile.capability.upstream_protocol)?
    };
    let chat_tool_projection =
        if !native && profile.capability.upstream_protocol == IngressProtocol::ChatCompletions {
            let projection = ChatToolProjection::for_request(request, replay)?;
            projection.named_choice(&request.tool_choice)?;
            Some(projection)
        } else {
            None
        };
    let body = if native {
        super::native::controls(request, profile, reasoning)?
    } else {
        match profile.capability.upstream_protocol {
            IngressProtocol::Responses => {
                serialize_responses(request, profile, reasoning, omit_reasoning_prefix)?
            }
            IngressProtocol::ChatCompletions => serialize_chat(
                request,
                profile,
                reasoning,
                chat_tool_projection
                    .as_ref()
                    .expect("Chat projection was constructed"),
                omit_reasoning_prefix,
            )?,
            IngressProtocol::Messages => {
                serialize_messages(request, profile, reasoning, omit_reasoning_prefix, replay)?
            }
            IngressProtocol::GeminiGenerateContent => {
                serialize_gemini(request, profile, reasoning, omit_reasoning_prefix)?
            }
        }
    };
    let (mut body, function_encoding_projection, reasoning_history_removed) =
        super::native::project(
            request,
            profile,
            body,
            omit_reasoning_prefix,
            reasoning_replay,
            false,
        )?;
    super::native::protect_projected_controls(request, profile, reasoning, &mut body)?;
    let mut refs = if native {
        let mut refs = Vec::new();
        collect_nested_json_refs(&body, &mut refs);
        refs
    } else {
        request_content_refs(
            request,
            profile.capability.upstream_protocol,
            omit_reasoning_prefix,
        )
    };
    if !native && let Some(tools) = body.get("tools") {
        collect_nested_json_refs(tools, &mut refs);
    }
    if request.ingress_protocol == IngressProtocol::Messages
        && request.ingress_protocol != profile.capability.upstream_protocol
    {
        let format = match profile.capability.upstream_protocol {
            IngressProtocol::Responses => body.pointer("/text/format"),
            IngressProtocol::ChatCompletions => body.get("response_format"),
            IngressProtocol::Messages => None,
            IngressProtocol::GeminiGenerateContent => {
                body.pointer("/generationConfig/responseSchema")
            }
        };
        if let Some(format) = format {
            collect_nested_json_refs(format, &mut refs);
        }
    }
    let replay_template =
        prepare_replay_json_template(&crate::content_ref::borrowed_wire_value(&body), refs)?;
    let wire_len = replay_template.wire_len;
    let PreparedReplayTemplate {
        bytes,
        replacements,
        ..
    } = replay_template;
    let context = ContextProjector::project_serialized_len(
        wire_len as u64,
        &profile
            .capability
            .context
            .with_requested_output(request.requested_max_output_tokens),
        reasoning,
    )?;
    Ok(PreparedNativeTemplate {
        protocol: profile.capability.upstream_protocol,
        path: super::super::gemini::wire_request_path(
            profile.capability.upstream_protocol,
            &profile.connector.request_path,
            &profile.capability.native_model,
            request.stream,
        )?,
        bytes,
        replacements,
        wire_len,
        context,
        capability_id: profile.capability.capability_id.clone(),
        connector_id: profile.connector.connector_id.clone(),
        adapter_revision: profile.adapter_revision.clone(),
        serializer_revision: profile.serializer_revision.clone(),
        decoder_revision: profile.decoder_revision.clone(),
        reasoning_profile_id: reasoning.profile_id.clone(),
        chat_tool_projection,
        function_encoding_projection,
        request_projection_loss,
        reasoning_history_removed,
    })
}

pub(crate) fn prepare_replay_json_template<T: serde::Serialize + ?Sized>(
    body: &T,
    refs: impl IntoIterator<Item = RequestedReplacement>,
) -> Result<PreparedReplayTemplate, ProtocolAdapterError> {
    let bytes = serde_json::to_vec(body)
        .map_err(|error| ProtocolAdapterError::Serialization(error.to_string()))?;
    let mut expected = BTreeMap::<ContentRef, (ReplacementEncoding, usize)>::new();
    for requested in refs {
        match expected.entry(requested.content) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert((requested.encoding, 1));
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                let (encoding, count) = entry.get_mut();
                if *encoding != requested.encoding {
                    return Err(ProtocolAdapterError::Serialization(
                        "ContentRef is requested with conflicting encodings".into(),
                    ));
                }
                *count = count.checked_add(1).ok_or_else(|| {
                    ProtocolAdapterError::Serialization(
                        "ContentRef replacement count overflow".into(),
                    )
                })?;
            }
        }
    }
    let mut replacements = Vec::with_capacity(expected.len());
    // serde owns the JSON bytes. Only value strings may contain references;
    // object keys are literal structure even when they equal a registered marker.
    for value in super::template_json::value_strings(&bytes) {
        let mut cursor = value.start;
        while let Some(relative) =
            find_subslice(&bytes[cursor..value.end], MARKER_PREFIX.as_bytes())
        {
            let marker_start = cursor + relative;
            let suffix_start = marker_start + MARKER_PREFIX.len();
            let suffix =
                find_subslice(&bytes[suffix_start..value.end], b"__").ok_or_else(|| {
                    ProtocolAdapterError::Serialization(
                        "ContentRef marker is not terminated".into(),
                    )
                })?;
            let marker_end = suffix_start + suffix + 2;
            let marker = std::str::from_utf8(&bytes[marker_start..marker_end]).map_err(|_| {
                ProtocolAdapterError::Serialization("ContentRef marker is not ASCII".into())
            })?;
            let content = ContentRef::from_wire_marker(marker).ok_or_else(|| {
                ProtocolAdapterError::Serialization("ContentRef marker is malformed".into())
            })?;
            let (encoding, count) = expected.get_mut(&content).ok_or_else(|| {
                ProtocolAdapterError::Serialization(
                    "ContentRef marker collides with inline content".into(),
                )
            })?;
            if *count == 0 {
                return Err(ProtocolAdapterError::Serialization(
                    "ContentRef marker occurs more often than requested".into(),
                ));
            }
            *count -= 1;
            let encoding = *encoding;
            let (start, end) = match encoding {
                ReplacementEncoding::JsonString => (marker_start, marker_end),
                ReplacementEncoding::RawJson => {
                    if marker_start == 0
                        || marker_end >= bytes.len()
                        || bytes[marker_start - 1] != b'"'
                        || bytes[marker_end] != b'"'
                    {
                        return Err(ProtocolAdapterError::Serialization(
                            "raw ContentRef is not a complete JSON string placeholder".into(),
                        ));
                    }
                    (marker_start - 1, marker_end + 1)
                }
                ReplacementEncoding::RawJsonInJsonString => {
                    if marker_start < 2
                        || marker_end + 1 >= bytes.len()
                        || &bytes[marker_start - 2..marker_start] != b"\\\""
                        || &bytes[marker_end..marker_end + 2] != b"\\\""
                    {
                        return Err(ProtocolAdapterError::Serialization(
                        "nested raw ContentRef is not a complete escaped JSON string placeholder"
                            .into(),
                    ));
                    }
                    (marker_start - 2, marker_end + 2)
                }
            };
            replacements.push(TemplateReplacement {
                start,
                end,
                content,
                encoding,
            });
            cursor = marker_end;
        }
    }
    if expected.values().any(|(_, count)| *count != 0) {
        return Err(ProtocolAdapterError::Serialization(
            "ContentRef marker is missing from the native template".into(),
        ));
    }
    if replacements
        .windows(2)
        .any(|pair| pair[0].end > pair[1].start)
    {
        return Err(ProtocolAdapterError::Serialization(
            "ContentRef template replacements overlap".into(),
        ));
    }
    let wire_len = replacements
        .iter()
        .try_fold(bytes.len() as u64, |length, replacement| {
            length
                .checked_sub((replacement.end - replacement.start) as u64)
                .and_then(|value| {
                    value.checked_add(match replacement.encoding {
                        ReplacementEncoding::JsonString
                        | ReplacementEncoding::RawJsonInJsonString => {
                            replacement.content.json_escaped_len()
                        }
                        ReplacementEncoding::RawJson => replacement.content.byte_len(),
                    })
                })
        })
        .and_then(|value| usize::try_from(value).ok())
        .ok_or_else(|| {
            ProtocolAdapterError::Serialization("native request length overflow".into())
        })?;
    Ok(PreparedReplayTemplate {
        bytes: bytes.into(),
        replacements: replacements.into(),
        wire_len,
    })
}

pub(super) fn request_has_content_refs(request: &ModelRequestIRV1) -> bool {
    if let Some(body) = &request.native_body {
        let mut refs = Vec::new();
        collect_nested_json_refs(body, &mut refs);
        if !refs.is_empty() {
            return true;
        }
    }
    !request_content_refs(request, request.ingress_protocol, None).is_empty()
        || {
            let mut refs = Vec::new();
            collect_declared_tool_refs(request, &mut refs);
            !refs.is_empty()
        }
        || request
            .requested_reasoning
            .native_value
            .as_ref()
            .and_then(JsonValueExt::content_ref)
            .is_some()
}

#[derive(Clone, Debug)]
pub(crate) struct RequestedReplacement {
    pub(crate) content: ContentRef,
    pub(crate) encoding: ReplacementEncoding,
}

fn request_content_refs(
    request: &ModelRequestIRV1,
    target: IngressProtocol,
    omit_reasoning_prefix: Option<usize>,
) -> Vec<RequestedReplacement> {
    let mut refs = Vec::new();
    for instruction in &request.instructions {
        for part in &instruction.content {
            collect_part_refs(part, target, &mut refs);
        }
    }
    for (index, message) in request.messages.iter().enumerate() {
        collect_string_ref(message.name.as_deref(), &mut refs);
        for part in &message.content {
            if let ContentPart::ProviderState { state } = part {
                if omit_reasoning_prefix.is_some_and(|end| index < end) {
                    continue;
                }
                match target {
                    IngressProtocol::Responses if state.kind == "encrypted_content" => {
                        collect_nested_json_refs(&state.value, &mut refs)
                    }
                    IngressProtocol::Messages
                        if matches!(state.kind.as_str(), "thinking" | "redacted_thinking") =>
                    {
                        collect_nested_json_refs(&state.value, &mut refs)
                    }
                    IngressProtocol::Responses | IngressProtocol::ChatCompletions => {
                        if let Some(text) = super::reasoning_text(state) {
                            collect_nested_json_refs(text, &mut refs);
                        }
                    }
                    _ => {}
                }
            } else {
                collect_part_refs(part, target, &mut refs);
            }
        }
    }
    for (index, history) in &request.responses_reasoning_history {
        if omit_reasoning_prefix.is_some_and(|end| *index < end) {
            continue;
        }
        match target {
            IngressProtocol::Responses => {
                for value in history.native_fields.values() {
                    collect_nested_json_refs(value, &mut refs);
                }
            }
            IngressProtocol::ChatCompletions => {
                for value in super::responses_reasoning_texts(history) {
                    collect_nested_json_refs(value, &mut refs);
                }
            }
            IngressProtocol::Messages | IngressProtocol::GeminiGenerateContent => {}
        }
    }
    for state in &request.provider_state {
        collect_nested_json_refs(&state.value, &mut refs);
    }
    refs
}

fn collect_declared_tool_refs(request: &ModelRequestIRV1, refs: &mut Vec<RequestedReplacement>) {
    for tool in request.tools.iter().chain(
        request
            .tool_namespaces
            .iter()
            .flat_map(|namespace| &namespace.tools),
    ) {
        collect_string_ref(tool.description.as_deref(), refs);
        if let Some(schema) = &tool.input_schema {
            collect_nested_json_refs(schema, refs);
        }
        if let Some(format) = &tool.format {
            collect_nested_json_refs(format, refs);
        }
    }
    for namespace in &request.tool_namespaces {
        collect_string_ref(namespace.description.as_deref(), refs);
    }
}

fn collect_part_refs(
    part: &ContentPart,
    target: IngressProtocol,
    refs: &mut Vec<RequestedReplacement>,
) {
    match part {
        ContentPart::Text { text } => collect_string_ref(Some(text), refs),
        ContentPart::Image {
            source: ImageSource::Url { url },
        } => collect_string_ref(Some(url), refs),
        ContentPart::Image {
            source: ImageSource::Base64 { data, .. },
        } => collect_string_ref(Some(data), refs),
        ContentPart::ToolCall {
            tool_kind,
            arguments,
            raw_arguments,
            ..
        } => {
            if let Some(raw) = raw_arguments {
                collect_string_ref(Some(raw), refs);
                return;
            }
            collect_json_ref(
                arguments,
                match (tool_kind, target) {
                    (ToolKindV1::Custom, IngressProtocol::Responses) => {
                        ReplacementEncoding::RawJson
                    }
                    (ToolKindV1::Custom, IngressProtocol::ChatCompletions) => {
                        ReplacementEncoding::RawJsonInJsonString
                    }
                    (_, IngressProtocol::Messages) => ReplacementEncoding::RawJson,
                    _ => ReplacementEncoding::JsonString,
                },
                refs,
            );
        }
        ContentPart::ToolResult {
            output: ToolOutput::Text(value),
            ..
        } => collect_string_ref(Some(value), refs),
        ContentPart::ToolResult {
            output: ToolOutput::Json(value),
            ..
        } => collect_json_ref(value, ReplacementEncoding::JsonString, refs),
        ContentPart::ProviderState { state } => {
            collect_nested_json_refs(&state.value, refs);
        }
    }
}

fn collect_string_ref(value: Option<&str>, refs: &mut Vec<RequestedReplacement>) {
    if let Some(content) =
        value.and_then(|value| value.content_ref().or_else(|| data_uri_payload_ref(value)))
    {
        refs.push(RequestedReplacement {
            content,
            encoding: ReplacementEncoding::JsonString,
        });
    }
}

fn collect_json_ref(
    value: &serde_json::Value,
    encoding: ReplacementEncoding,
    refs: &mut Vec<RequestedReplacement>,
) {
    if let Some(content) = value.content_ref() {
        refs.push(RequestedReplacement { content, encoding });
    }
}

fn collect_nested_json_refs(value: &serde_json::Value, refs: &mut Vec<RequestedReplacement>) {
    if crate::content_ref::is_wire_literal(value) {
        return;
    }
    if crate::content_ref::is_wire_string_parts(value) {
        if let Some(parts) = value[crate::content_ref::WIRE_STRING_PARTS_KEY].as_array() {
            for part in parts {
                collect_nested_json_refs(part, refs);
            }
        }
        return;
    }
    if value.content_ref().is_some() {
        collect_json_ref(value, ReplacementEncoding::RawJson, refs);
        return;
    }
    match value {
        serde_json::Value::String(value) => collect_string_ref(Some(value), refs),
        serde_json::Value::Array(values) => {
            for value in values {
                collect_nested_json_refs(value, refs);
            }
        }
        serde_json::Value::Object(values) => {
            for value in values.values() {
                collect_nested_json_refs(value, refs);
            }
        }
        _ => {}
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}
