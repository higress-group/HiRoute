use serde_json::{Map, Value, json};

use crate::content_ref::{ContentValueExt, JsonValueExt};
use crate::replay::ReplayStore;
use crate::responses_reasoning::ReasoningReplayProjection;
use crate::server::core_runtime::model_ir::*;
use crate::server::core_runtime::profiles::{
    CandidateContextDemand, CandidateProtocolProfile, ContextProjectionError, ContextProjector,
    NativeReasoningRender, NativeReasoningValue, ReasoningProfileCapability,
};
use crate::server::request_plan::IngressProtocol;

use super::{ChatToolProjection, ProtocolAdapterError, RequestProjectionLoss};

mod history;
use history::validate_message_shapes;
mod native;
mod reader;
mod reasoning;
use reasoning::render_reasoning;
mod template;
mod template_json;
mod tools;
pub use reader::sequential_attempt_body;
pub(crate) use reader::sequential_replay_body;
#[cfg(test)]
pub(crate) use template::project_candidate_request_template_with_cleanup;
pub use template::{PreparedNativeTemplate, project_candidate_request_template};
pub(crate) use template::{
    PreparedReplayTemplate, ReplacementEncoding, RequestedReplacement,
    prepare_replay_json_template, project_candidate_request_template_with_history,
};
use tools::{insert_chat_tools, insert_gemini_tools, insert_messages_tools, insert_responses_tools};

#[derive(Clone, Debug, PartialEq)]
pub struct PreparedNativeRequest {
    pub protocol: IngressProtocol,
    pub path: String,
    pub body: Value,
    pub bytes: Vec<u8>,
    pub context: Option<CandidateContextDemand>,
    pub capability_id: String,
    pub connector_id: String,
    pub adapter_revision: String,
    pub serializer_revision: String,
    pub decoder_revision: String,
    pub reasoning_profile_id: String,
    pub(crate) chat_tool_projection: Option<ChatToolProjection>,
    pub(crate) function_encoding_projection: super::FunctionEncodingProjection,
    pub(crate) request_projection_loss: RequestProjectionLoss,
}

/// Validates every critical profile fact and serializes one candidate without
/// acquiring credentials, resolving DNS or opening a connection.
pub fn project_candidate_request(
    request: &ModelRequestIRV1,
    profile: &CandidateProtocolProfile,
) -> Result<PreparedNativeRequest, ProtocolAdapterError> {
    if template::request_has_content_refs(request) {
        return Err(ProtocolAdapterError::Serialization(
            "ContentRef requires the sequential native-request encoder".into(),
        ));
    }
    let requirements = request.requirements();
    let reasoning = profile.validate(&requirements)?;
    let native = request.native_body.is_some()
        && request.ingress_protocol == profile.capability.upstream_protocol;
    let request_projection_loss = if native {
        RequestProjectionLoss::default()
    } else {
        validate_message_shapes(request, profile.capability.upstream_protocol)?
    };
    let chat_tool_projection =
        if !native && profile.capability.upstream_protocol == IngressProtocol::ChatCompletions {
            let projection = ChatToolProjection::for_request(request, None)?;
            projection.named_choice(&request.tool_choice)?;
            Some(projection)
        } else {
            None
        };
    let body = if native {
        native::controls(request, profile, reasoning)?
    } else {
        match profile.capability.upstream_protocol {
            IngressProtocol::Responses => serialize_responses(request, profile, reasoning, None)?,
            IngressProtocol::ChatCompletions => serialize_chat(
                request,
                profile,
                reasoning,
                chat_tool_projection
                    .as_ref()
                    .expect("Chat projection was constructed"),
                None,
            )?,
            IngressProtocol::Messages => {
                serialize_messages(request, profile, reasoning, None, None)?
            }
            IngressProtocol::GeminiGenerateContent => {
                serialize_gemini(request, profile, reasoning, None)?
            }
        }
    };
    let (mut body, function_encoding_projection, _) = native::project(
        request,
        profile,
        body,
        None,
        ReasoningReplayProjection::default(),
        true,
    )?;
    native::protect_projected_controls(request, profile, reasoning, &mut body)?;
    let bytes = serde_json::to_vec(&crate::content_ref::borrowed_wire_value(&body))
        .map_err(|error| ProtocolAdapterError::Serialization(error.to_string()))?;
    let body = serde_json::from_slice(&bytes)
        .map_err(|error| ProtocolAdapterError::Serialization(error.to_string()))?;
    let context = ContextProjector::project(
        &bytes,
        &profile
            .capability
            .context
            .with_requested_output(request.requested_max_output_tokens),
        reasoning,
    )?;
    let path = super::gemini::wire_request_path(
        profile.capability.upstream_protocol,
        &profile.connector.request_path,
        &profile.capability.native_model,
        request.stream,
    )?;
    Ok(PreparedNativeRequest {
        protocol: profile.capability.upstream_protocol,
        path,
        body,
        bytes,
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
    })
}

fn serialize_responses(
    request: &ModelRequestIRV1,
    profile: &CandidateProtocolProfile,
    reasoning: &ReasoningProfileCapability,
    omit_reasoning_prefix: Option<usize>,
) -> Result<Value, ProtocolAdapterError> {
    let mut body = Map::new();
    if let Some(options) = &request.responses_options {
        if let Some(store) = options.store {
            body.insert("store".into(), Value::Bool(store));
        }
        if let Some(include) = &options.include {
            body.insert(
                "include".into(),
                crate::content_ref::literal_wire_value(&serde_json::to_value(include).map_err(
                    |_| ProtocolAdapterError::Serialization("Responses include".into()),
                )?),
            );
        }
        if let Some(prompt_cache_key) = &options.prompt_cache_key {
            body.insert(
                "prompt_cache_key".into(),
                crate::content_ref::literal_wire_value(prompt_cache_key),
            );
        }
        if let Some(client_metadata) = &options.client_metadata {
            body.insert(
                "client_metadata".into(),
                crate::content_ref::literal_wire_value(
                    &serde_json::to_value(client_metadata).map_err(|_| {
                        ProtocolAdapterError::Serialization("Responses client metadata".into())
                    })?,
                ),
            );
        }
        if options.reasoning_summary.is_some() || options.reasoning_context.is_some() {
            let mut native = Map::new();
            if let Some(summary) = &options.reasoning_summary {
                native.insert(
                    "summary".into(),
                    crate::content_ref::literal_wire_value(summary),
                );
            }
            if let Some(context) = &options.reasoning_context {
                native.insert(
                    "context".into(),
                    crate::content_ref::literal_wire_value(context),
                );
            }
            body.insert("reasoning".into(), Value::Object(native));
        }
    }
    body.insert(
        "model".into(),
        Value::String(profile.capability.native_model.clone()),
    );
    body.insert("stream".into(), Value::Bool(request.stream));
    if !request.instructions.is_empty() {
        let text = instruction_text(&request.instructions, false)?;
        body.insert("instructions".into(), Value::String(text));
    }
    let mut input = Vec::new();
    for (message_index, message) in request.messages.iter().enumerate() {
        if let Some(search) = request.responses_search_history.get(&message_index) {
            let mut search = search.clone();
            search.id = native_tool_id(request, profile, &search.id)?;
            let mut item = search.wire_value();
            // Typed search identities and actions contain literal client data,
            // never Replay references. Keep the item shape available to the
            // common metadata producer below.
            for field in ["id", "action"] {
                if let Some(value) = item.get_mut(field) {
                    *value = crate::content_ref::literal_wire_value(value);
                }
            }
            input.push(with_responses_item_fields(
                request,
                message_index,
                false,
                false,
                item,
            )?);
            continue;
        }
        if omit_reasoning_prefix.is_some_and(|end| message_index < end)
            && request
                .responses_reasoning_history
                .contains_key(&message_index)
        {
            continue;
        }
        if message.content.is_empty()
            && let Some(history) = request.responses_reasoning_history.get(&message_index)
        {
            if message.role != MessageRole::Assistant
                || history.encrypted_content == ResponsesReasoningEncryptedContentV1::Opaque
            {
                return Err(ProtocolAdapterError::ClientUnrepresentable(
                    "Responses reasoning history shape is inconsistent".into(),
                ));
            }
            let mut item = responses_reasoning_native_fields(history);
            item["type"] = json!("reasoning");
            match history.encrypted_content {
                ResponsesReasoningEncryptedContentV1::Absent => {}
                ResponsesReasoningEncryptedContentV1::Null => {
                    item["encrypted_content"] = Value::Null;
                }
                ResponsesReasoningEncryptedContentV1::Empty => {
                    item["encrypted_content"] = Value::String(String::new());
                }
                ResponsesReasoningEncryptedContentV1::Opaque => unreachable!(),
            }
            input.push(with_responses_item_fields(
                request,
                message_index,
                true,
                false,
                item,
            )?);
            continue;
        }
        let mut message_content = Vec::new();
        for (part_index, part) in message.content.iter().enumerate() {
            match part {
                ContentPart::Text { text } => message_content.push((part_index, json!({
                    "type": if message.role == MessageRole::Assistant { "output_text" } else { "input_text" },
                    "text": text.wire_value(),
                }))),
                ContentPart::Image { source } => message_content.push((part_index, json!({
                    "type": "input_image",
                    "image_url": render_image_url(source),
                }))),
                ContentPart::ToolCall {
                    encrypted_function_args,
                    logical_id,
                    tool_kind,
                    namespace,
                    name,
                    arguments,
                    raw_arguments,
                } => {
                    flush_responses_message(
                        &mut input,
                        request,
                        message_index,
                        message,
                        &mut message_content,
                    )?;
                    let native_arguments = match tool_kind {
                        ToolKindV1::Function => match raw_arguments {
                            Some(raw) => raw.wire_value(),
                            None => compact_json(arguments)?,
                        },
                        ToolKindV1::Custom => arguments
                            .wire_value()
                            .as_str()
                            .ok_or_else(|| {
                                ProtocolAdapterError::ClientUnrepresentable(
                                    "custom tool input must be a freeform string".into(),
                                )
                            })?
                            .to_owned(),
                    };
                    let mut item = json!({
                        "type": match tool_kind { ToolKindV1::Function => "function_call", ToolKindV1::Custom => "custom_tool_call" },
                        "call_id": crate::content_ref::literal_wire_value(&native_tool_id(request, profile, logical_id)?),
                        "name": crate::content_ref::literal_wire_value(name),
                    });
                    item[match tool_kind {
                        ToolKindV1::Function => "arguments",
                        ToolKindV1::Custom => "input",
                    }] = Value::String(native_arguments);
                    if let Some(namespace) = namespace {
                        item["namespace"] = crate::content_ref::literal_wire_value(namespace);
                    }
                    if let Some(encoding) = encrypted_function_args { item["encrypted_function_args"] = crate::content_ref::literal_wire_value(encoding); }
                    input.push(with_responses_item_fields(
                        request,
                        message_index,
                        true,
                        false,
                        item,
                    )?);
                }
                ContentPart::ToolResult {
                    logical_id,
                    tool_kind,
                    output,
                    ..
                } => {
                    flush_responses_message(
                        &mut input,
                        request,
                        message_index,
                        message,
                        &mut message_content,
                    )?;
                    input.push(with_responses_item_fields(
                        request,
                        message_index,
                        true,
                        false,
                        json!({
                            "type": match tool_kind { ToolKindV1::Function => "function_call_output", ToolKindV1::Custom => "custom_tool_call_output" },
                            "call_id": crate::content_ref::literal_wire_value(&native_tool_id(request, profile, logical_id)?),
                            "output": render_tool_output(output)?,
                        }),
                    )?);
                }
                ContentPart::ProviderState { state } => {
                    if omit_reasoning_prefix.is_some_and(|end| message_index < end) { continue; }
                    flush_responses_message(
                        &mut input,
                        request,
                        message_index,
                        message,
                        &mut message_content,
                    )?;
                    if state.kind != "encrypted_content" {
                        if let Some(text) = reasoning_text(state) {
                            input.push(json!({"type":"reasoning","summary":[{"type":"summary_text","text":text.wire_value()}]}));
                        }
                        continue;
                    }
                    if message.role != MessageRole::Assistant
                        || !(state
                            .value
                            .as_str()
                            .is_some_and(|value| !value.is_empty())
                            || state
                                .value
                                .content_ref()
                                .is_some_and(|content| content.byte_len() > 2))
                    {
                        return Err(ProtocolAdapterError::ClientUnrepresentable(
                            "Responses reasoning continuation state is not exact".into(),
                        ));
                    }
                    let history = request.responses_reasoning_history.get(&message_index);
                    if history.is_some_and(|history| {
                        history.encrypted_content
                            != ResponsesReasoningEncryptedContentV1::Opaque
                    }) {
                        return Err(ProtocolAdapterError::ClientUnrepresentable(
                            "Responses reasoning history shape is inconsistent".into(),
                        ));
                    }
                    let mut item = history.map_or_else(
                        || json!({"summary":[],"content":null}),
                        responses_reasoning_native_fields,
                    );
                    item["type"] = json!("reasoning");
                    item["encrypted_content"] = state.value.wire_value();
                    input.push(with_responses_item_fields(
                        request,
                        message_index,
                        true,
                        false,
                        item,
                    )?);
                }
            }
        }
        flush_responses_message(
            &mut input,
            request,
            message_index,
            message,
            &mut message_content,
        )?;
    }
    for state in &request.provider_state {
        if !matches!(state.kind.as_str(), "previous_response_id" | "conversation") {
            return Err(ProtocolAdapterError::ClientUnrepresentable(
                "Responses provider-state kind is not representable".into(),
            ));
        }
        if body
            .insert(state.kind.clone(), state.value.wire_value())
            .is_some()
        {
            return Err(ProtocolAdapterError::ClientUnrepresentable(
                "Responses provider-state key collides with request fields".into(),
            ));
        }
    }
    body.insert("input".into(), Value::Array(input));
    insert_responses_tools(&mut body, request)?;
    render_reasoning(&mut body, reasoning, profile)?;
    if let Some(cap) = candidate_max_output(request, profile) {
        body.insert("max_output_tokens".into(), Value::from(cap));
    }
    Ok(Value::Object(body))
}

fn responses_reasoning_native_fields(history: &ResponsesReasoningHistoryV1) -> Value {
    Value::Object(
        history
            .native_fields
            .iter()
            .map(|(key, value)| (key.clone(), value.wire_value()))
            .collect(),
    )
}

fn flush_responses_message(
    input: &mut Vec<Value>,
    request: &ModelRequestIRV1,
    message_index: usize,
    message: &CanonicalMessage,
    content: &mut Vec<(usize, Value)>,
) -> Result<(), ProtocolAdapterError> {
    if content.is_empty() {
        return Ok(());
    }
    if let Some(parts) = request.responses_annotations.get(&message_index) {
        for (original_index, part) in content.iter_mut() {
            if let Some(annotations) = parts.get(original_index) {
                part["annotations"] = crate::content_ref::literal_wire_value(
                    &serde_json::to_value(annotations)
                        .map_err(|_| ProtocolAdapterError::Serialization("annotations".into()))?,
                );
            }
        }
    }
    let mut object = Map::new();
    object.insert("type".into(), Value::String("message".into()));
    object.insert(
        "role".into(),
        Value::String(role_label(&message.role).into()),
    );
    object.insert(
        "content".into(),
        Value::Array(content.drain(..).map(|(_, value)| value).collect()),
    );
    if let Some(name) = &message.name {
        object.insert("name".into(), Value::String(name.clone()));
    }
    input.push(with_responses_item_fields(
        request,
        message_index,
        true,
        true,
        Value::Object(object),
    )?);
    Ok(())
}

fn with_responses_item_fields(
    request: &ModelRequestIRV1,
    index: usize,
    preserve_client_item_id: bool,
    allow_phase: bool,
    mut item: Value,
) -> Result<Value, ProtocolAdapterError> {
    if preserve_client_item_id && let Some(id) = request.responses_item_ids.get(&index) {
        item["id"] = crate::content_ref::literal_wire_value(id);
    }
    if let Some(status) = request.responses_item_statuses.get(&index) {
        let item_type = item.get("type").and_then(Value::as_str);
        if status != "completed"
            && !(item_type == Some("function_call_output")
                && matches!(status.as_str(), "incomplete" | "in_progress"))
        {
            return Err(ModelIrError::InvalidField("Responses input item status").into());
        }
        item["status"] = crate::content_ref::literal_wire_value(status);
    }
    if let Some(metadata) = request.responses_internal_chat_message_metadata.get(&index) {
        item["internal_chat_message_metadata_passthrough"] = crate::content_ref::literal_wire_value(
            &serde_json::to_value(metadata).map_err(|_| {
                ProtocolAdapterError::Serialization(
                    "Responses internal chat message metadata".into(),
                )
            })?,
        );
    }
    if let Some(phase) = request.responses_message_phases.get(&index) {
        if !allow_phase {
            return Err(ProtocolAdapterError::ClientUnrepresentable(
                "Responses message phase belongs to a non-message item".into(),
            ));
        }
        item["phase"] = serde_json::to_value(phase)
            .map_err(|_| ProtocolAdapterError::Serialization("Responses message phase".into()))?;
    }
    Ok(item)
}

fn responses_reasoning_texts(
    history: &ResponsesReasoningHistoryV1,
) -> impl Iterator<Item = &Value> {
    ["summary", "content"]
        .into_iter()
        .filter_map(|key| history.native_fields.get(key).and_then(Value::as_array))
        .flatten()
        .filter_map(|part| part.get("text"))
}

fn serialize_chat(
    request: &ModelRequestIRV1,
    profile: &CandidateProtocolProfile,
    reasoning: &ReasoningProfileCapability,
    tool_projection: &ChatToolProjection,
    omit_reasoning_prefix: Option<usize>,
) -> Result<Value, ProtocolAdapterError> {
    let mut messages = Vec::new();
    for instruction in &request.instructions {
        messages.push(json!({
            "role": instruction_role_label(&instruction.role),
            "content": content_text_only(&instruction.content)?,
        }));
    }
    for (message_index, message) in request.messages.iter().enumerate() {
        if let Some(history) = request.responses_reasoning_history.get(&message_index) {
            if !omit_reasoning_prefix.is_some_and(|end| message_index < end) {
                for text in responses_reasoning_texts(history) {
                    messages
                        .push(json!({"role":"assistant", "reasoning_content":text.wire_value()}));
                }
            }
            continue;
        }
        let mut base_content = Vec::new();
        let mut tool_calls = Vec::new();
        let mut provider_state = Vec::new();
        for part in &message.content {
            match part {
                ContentPart::Text { text } => base_content.push(json!({
                    "type": "text",
                    "text": text.wire_value(),
                })),
                ContentPart::Image { source } => base_content.push(json!({
                    "type": "image_url",
                    "image_url": {"url": render_image_url(source)},
                })),
                ContentPart::ToolCall {
                    encrypted_function_args,
                    logical_id,
                    tool_kind,
                    namespace,
                    name,
                    arguments,
                    raw_arguments,
                } => {
                    if encrypted_function_args
                        .as_ref()
                        .is_some_and(|paths| !paths.is_empty())
                    {
                        return Err(ModelIrError::ProviderStateNotPortable.into());
                    }
                    let emitted_name =
                        tool_projection.emitted_for(*tool_kind, namespace.as_deref(), name)?;
                    let identity = tool_projection
                        .resolve_emitted(emitted_name)
                        .expect("emitted name came from this projection");
                    let chat_arguments = if let Some(raw) = raw_arguments {
                        raw.wire_value()
                    } else {
                        let parsed = ChatToolProjection::chat_arguments(identity, arguments)?;
                        compact_json(&parsed)?
                    };
                    tool_calls.push(json!({
                        "id": crate::content_ref::literal_wire_value(&native_tool_id(request, profile, logical_id)?),
                        "type": "function",
                        "function": {"name": crate::content_ref::literal_wire_value(emitted_name), "arguments": chat_arguments},
                    }));
                }
                ContentPart::ToolResult {
                    logical_id, output, ..
                } => {
                    if message.role != MessageRole::User {
                        return Err(ProtocolAdapterError::ClientUnrepresentable(
                            "Chat Tool result must belong to a user message".into(),
                        ));
                    }
                    // Messages batches tool results in one user turn. Chat needs
                    // one tool message per result, with any intervening user content
                    // emitted before this result instead of reordered to the end.
                    if !base_content.is_empty() {
                        let mut content = json!({
                            "role": "user",
                            "content": collapse_chat_content(std::mem::take(&mut base_content)),
                        });
                        if let Some(name) = &message.name {
                            content["name"] = Value::String(name.clone());
                        }
                        messages.push(content);
                    }
                    let mut object = Map::new();
                    object.insert("role".into(), Value::String("tool".into()));
                    object.insert(
                        "tool_call_id".into(),
                        crate::content_ref::literal_wire_value(&native_tool_id(
                            request, profile, logical_id,
                        )?),
                    );
                    object.insert("content".into(), render_tool_output(output)?);
                    if let Some(name) = &message.name {
                        object.insert("name".into(), Value::String(name.clone()));
                    }
                    messages.push(Value::Object(object));
                }
                ContentPart::ProviderState { state } => {
                    if omit_reasoning_prefix.is_some_and(|end| message_index < end) {
                        continue;
                    }
                    if message.role != MessageRole::Assistant {
                        return Err(ProtocolAdapterError::ClientUnrepresentable(
                            "Chat provider-state value is not exact reasoning_content".into(),
                        ));
                    }
                    if let Some(text) = reasoning_text(state) {
                        provider_state.push(text.wire_value());
                    }
                }
            }
        }
        if !base_content.is_empty() || !tool_calls.is_empty() || !provider_state.is_empty() {
            let mut object = Map::new();
            object.insert(
                "role".into(),
                Value::String(role_label(&message.role).into()),
            );
            if let Some(name) = &message.name {
                object.insert("name".into(), Value::String(name.clone()));
            }
            if !base_content.is_empty() {
                object.insert("content".into(), collapse_chat_content(base_content));
            }
            if !tool_calls.is_empty() {
                object.insert("tool_calls".into(), Value::Array(tool_calls));
            }
            // Chat has a single reasoning_content field per message. Preserve
            // multiple native thinking blocks as ordered assistant items rather
            // than overwriting one field or materializing large Replay strings.
            if let Some(last) = provider_state.pop() {
                for text in provider_state {
                    messages.push(json!({"role":"assistant","reasoning_content":text}));
                }
                object.insert("reasoning_content".into(), last);
            }
            if object.len() == 2
                && object.get("role").and_then(Value::as_str) == Some("assistant")
                && object.get("tool_calls").is_some_and(Value::is_array)
                && let Some(previous) = messages.last_mut().and_then(Value::as_object_mut)
                && previous.len() == 2
                && previous.get("role").and_then(Value::as_str) == Some("assistant")
                && let Some(previous_calls) =
                    previous.get_mut("tool_calls").and_then(Value::as_array_mut)
            {
                previous_calls.extend(
                    object
                        .remove("tool_calls")
                        .and_then(|calls| calls.as_array().cloned())
                        .expect("tool-only Chat message has an array of calls"),
                );
                continue;
            }
            messages.push(Value::Object(object));
        }
    }
    if !request.provider_state.is_empty() {
        return Err(ProtocolAdapterError::ClientUnrepresentable(
            "Chat has no request-level provider-state field".into(),
        ));
    }
    let mut body = Map::new();
    if let Some(options) = &request.responses_options {
        if let Some(store) = options.store {
            body.insert("store".into(), Value::Bool(store));
        }
        if let Some(key) = &options.prompt_cache_key {
            body.insert(
                "prompt_cache_key".into(),
                crate::content_ref::literal_wire_value(key),
            );
        }
    }
    body.insert(
        "model".into(),
        Value::String(profile.capability.native_model.clone()),
    );
    body.insert("stream".into(), Value::Bool(request.stream));
    body.insert("messages".into(), Value::Array(messages));
    if request.stream {
        body.insert("stream_options".into(), json!({"include_usage": true}));
    }
    insert_chat_tools(&mut body, request, tool_projection)?;
    render_reasoning(&mut body, reasoning, profile)?;
    if let Some(cap) = candidate_max_output(request, profile) {
        body.insert("max_completion_tokens".into(), Value::from(cap));
    }
    Ok(Value::Object(body))
}

fn serialize_messages(
    request: &ModelRequestIRV1,
    profile: &CandidateProtocolProfile,
    reasoning: &ReasoningProfileCapability,
    omit_reasoning_prefix: Option<usize>,
    replay: Option<&ReplayStore>,
) -> Result<Value, ProtocolAdapterError> {
    let mut body = Map::new();
    body.insert(
        "model".into(),
        Value::String(profile.capability.native_model.clone()),
    );
    body.insert("stream".into(), Value::Bool(request.stream));
    body.insert(
        "max_tokens".into(),
        Value::from(
            candidate_max_output(request, profile)
                .ok_or(ContextProjectionError::UnknownLimit("Messages max_tokens"))?,
        ),
    );
    if !request.instructions.is_empty() {
        body.insert(
            "system".into(),
            Value::String(instruction_text(&request.instructions, true)?),
        );
    }
    let mut messages = Vec::new();
    for (message_index, message) in request.messages.iter().enumerate() {
        if message.name.is_some() {
            return Err(ProtocolAdapterError::ClientUnrepresentable(
                "Messages cannot preserve message names".into(),
            ));
        }
        let mut content = Vec::new();
        for part in &message.content {
            match part {
                ContentPart::Text { text } => {
                    content.push(json!({"type": "text", "text": text.wire_value()}));
                }
                ContentPart::Image { source } => content.push(match source {
                    ImageSource::Url { url } => {
                        json!({"type": "image", "source": {"type": "url", "url": url}})
                    }
                    ImageSource::Base64 { media_type, data } => json!({
                        "type": "image",
                        "source": {"type": "base64", "media_type": crate::content_ref::literal_wire_value(media_type), "data": data.wire_value()},
                    }),
                }),
                ContentPart::ToolCall {
                    encrypted_function_args,
                    logical_id,
                    tool_kind,
                    namespace,
                    name,
                    arguments,
                    raw_arguments,
                } => {
                    if *tool_kind != ToolKindV1::Function {
                        return Err(ProtocolAdapterError::ClientUnrepresentable(
                            "Messages cannot express custom tool calls".into(),
                        ));
                    }
                    if encrypted_function_args.as_ref().is_some_and(|paths| !paths.is_empty()) { return Err(ModelIrError::ProviderStateNotPortable.into()); }
                    reject_namespace(namespace, IngressProtocol::Messages)?;
                    if raw_arguments.is_some() {
                        return Err(ProtocolAdapterError::ClientUnrepresentable(
                            "Messages tool input requires valid JSON".into(),
                        ));
                    }
                    content.push(json!({
                        "type": "tool_use",
                        "id": crate::content_ref::literal_wire_value(&native_tool_id(request, profile, logical_id)?),
                        "name": crate::content_ref::literal_wire_value(name),
                        "input": arguments.wire_value(),
                    }));
                }
                ContentPart::ToolResult {
                    logical_id,
                    tool_kind,
                    output,
                    status,
                } => {
                    if *tool_kind != ToolKindV1::Function {
                        return Err(ProtocolAdapterError::ClientUnrepresentable(
                            "Messages cannot express custom tool results".into(),
                        ));
                    }
                    let mut tool_result = json!({
                        "type": "tool_result",
                        "tool_use_id": crate::content_ref::literal_wire_value(&native_tool_id(request, profile, logical_id)?),
                        "content": render_tool_output(output)?,
                    });
                    if *status == ToolResultStatusV1::Failed {
                        tool_result["is_error"] = Value::Bool(true);
                    }
                    content.push(tool_result);
                }
                ContentPart::ProviderState { state } => {
                    if omit_reasoning_prefix.is_some_and(|end| message_index < end) { continue; }
                    if !matches!(state.kind.as_str(), "thinking" | "redacted_thinking") { continue; }
                    if state.value.content_ref().is_none()
                            && state.value.get("type").and_then(Value::as_str)
                                != Some(state.kind.as_str())
                    {
                        return Err(ProtocolAdapterError::ClientUnrepresentable(
                            "Messages provider-state block is not exact".into(),
                        ));
                    }
                    content.push(state.value.wire_value());
                }
            }
        }
        if !content.is_empty() {
            messages.push(json!({
                "role": role_label_messages(&message.role)?,
                "content": content,
            }));
        }
    }
    if !request.provider_state.is_empty() {
        return Err(ProtocolAdapterError::ClientUnrepresentable(
            "Messages has no request-level provider-state field".into(),
        ));
    }
    body.insert("messages".into(), Value::Array(messages));
    insert_messages_tools(&mut body, request, replay)?;
    render_reasoning(&mut body, reasoning, profile)?;
    Ok(Value::Object(body))
}

/// Resolves the exact function name of one canonical tool call identity from
/// the request's own history. Gemini `functionResponse` parts carry no
/// transport call ID, so the name is the only correlation evidence; inventing
/// or dropping it would corrupt the roundtrip.
fn gemini_function_name_for_result<'a>(
    request: &'a ModelRequestIRV1,
    logical_id: &str,
) -> Result<&'a str, ProtocolAdapterError> {
    let mut matches = request
        .messages
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|part| match part {
            ContentPart::ToolCall {
                logical_id: call_id,
                name,
                ..
            } if call_id == logical_id => Some(name.as_str()),
            _ => None,
        });
    let Some(name) = matches.next() else {
        return Err(ProtocolAdapterError::ClientUnrepresentable(
            "Gemini functionResponse has no matching functionCall in the canonical history".into(),
        ));
    };
    if matches.next().is_some() {
        return Err(ProtocolAdapterError::ClientUnrepresentable(
            "Gemini functionResponse correlation is ambiguous across repeated call identities".into(),
        ));
    }
    Ok(name)
}

pub(super) fn serialize_gemini(
    request: &ModelRequestIRV1,
    profile: &CandidateProtocolProfile,
    reasoning: &ReasoningProfileCapability,
    omit_reasoning_prefix: Option<usize>,
) -> Result<Value, ProtocolAdapterError> {
    // Model identity is path authority and streaming selects the endpoint
    // action; neither enters the Gemini body.
    let mut body = Map::new();
    let max_output = candidate_max_output(request, profile)
        .ok_or(ContextProjectionError::UnknownLimit("Gemini maxOutputTokens"))?;
    body.insert(
        "generationConfig".into(),
        json!({"maxOutputTokens": max_output}),
    );
    if !request.instructions.is_empty() {
        body.insert(
            "systemInstruction".into(),
            json!({"parts": [{"text": instruction_text(&request.instructions, false)?}]}),
        );
    }
    let mut contents = Vec::new();
    for (message_index, message) in request.messages.iter().enumerate() {
        if message.name.is_some() {
            return Err(ProtocolAdapterError::ClientUnrepresentable(
                "Gemini cannot preserve message names".into(),
            ));
        }
        let mut parts = Vec::new();
        for part in &message.content {
            if let ContentPart::ToolResult {
                logical_id,
                output,
                status,
                ..
            } = part
            {
                let name = gemini_function_name_for_result(request, logical_id)?;
                parts.push(super::gemini::render_tool_result_gemini(
                    name, output, *status,
                )?);
                continue;
            }
            if matches!(part, ContentPart::ProviderState { .. })
                && omit_reasoning_prefix.is_some_and(|end| message_index < end)
            {
                continue;
            }
            parts.extend(super::gemini::render_part_gemini(part)?);
        }
        if !parts.is_empty() {
            contents.push(json!({
                "role": super::gemini::role_label_gemini(&message.role)?,
                "parts": parts,
            }));
        }
    }
    if contents.is_empty() {
        return Err(ProtocolAdapterError::ClientUnrepresentable(
            "Gemini generateContent requires at least one content".into(),
        ));
    }
    if !request.provider_state.is_empty() {
        return Err(ProtocolAdapterError::ClientUnrepresentable(
            "Gemini has no request-level provider-state field".into(),
        ));
    }
    body.insert("contents".into(), Value::Array(contents));
    insert_gemini_tools(&mut body, request)?;
    render_reasoning(&mut body, reasoning, profile)?;
    Ok(Value::Object(body))
}

fn validate_responses_options(
    options: Option<&ResponsesRequestOptionsV1>,
    target: IngressProtocol,
) -> Result<(), ProtocolAdapterError> {
    let Some(options) = options else {
        return Ok(());
    };
    if target == IngressProtocol::Responses {
        return Ok(());
    }
    // These controls share an explicit Chat wire representation. All other
    // Responses options remain native; do not treat an empty value as absent.
    use hiroute_diagnostics::event::RequestProjectionReason as Reason;
    for (reason, unsupported) in [
        (
            Reason::ResponsesStoreUnsupported,
            options
                .store
                .is_some_and(|store| store || target != IngressProtocol::ChatCompletions),
        ),
        (
            Reason::ResponsesPromptCacheKeyUnsupported,
            options.prompt_cache_key.is_some() && target != IngressProtocol::ChatCompletions,
        ),
        (
            Reason::ResponsesIncludeUnsupported,
            options.include.is_some(),
        ),
        (
            Reason::ResponsesClientMetadataUnsupported,
            options.client_metadata.is_some(),
        ),
        (
            Reason::ResponsesReasoningSummaryUnsupported,
            options.reasoning_summary.is_some(),
        ),
        (
            Reason::ResponsesReasoningContextUnsupported,
            options.reasoning_context.is_some(),
        ),
    ] {
        if unsupported {
            return Err(ProtocolAdapterError::RequestUnrepresentable {
                reason,
                message_index: None,
            });
        }
    }
    Ok(())
}

fn candidate_max_output(
    request: &ModelRequestIRV1,
    profile: &CandidateProtocolProfile,
) -> Option<u64> {
    match (
        request.requested_max_output_tokens,
        profile
            .capability
            .context
            .max_output_tokens
            .exact()
            .copied(),
    ) {
        (Some(client), Some(configured)) => Some(client.min(configured)),
        (client, configured) => client.or(configured),
    }
}

fn instruction_text(
    instructions: &[CanonicalInstruction],
    messages_target: bool,
) -> Result<String, ProtocolAdapterError> {
    let mut output = Vec::new();
    for instruction in instructions {
        if instruction.role == InstructionRole::Developer {
            return Err(ProtocolAdapterError::ClientUnrepresentable(
                if messages_target {
                    "Messages cannot preserve a distinct developer instruction"
                } else {
                    "Responses cannot preserve a distinct developer instruction in instructions"
                }
                .into(),
            ));
        }
        output.push(content_text_only(&instruction.content)?);
    }
    Ok(output.join("\n"))
}

fn content_text_only(content: &[ContentPart]) -> Result<String, ProtocolAdapterError> {
    let mut output = String::new();
    for part in content {
        let ContentPart::Text { text } = part else {
            return Err(ProtocolAdapterError::ClientUnrepresentable(
                "instruction content is not text".into(),
            ));
        };
        output.push_str(&text.wire_value());
    }
    Ok(output)
}

fn compact_json(value: &Value) -> Result<String, ProtocolAdapterError> {
    if let Some(content) = value.content_ref() {
        return Ok(content.wire_marker());
    }
    serde_json::to_string(value)
        .map_err(|error| ProtocolAdapterError::Serialization(error.to_string()))
}

fn render_tool_output(output: &ToolOutput) -> Result<Value, ProtocolAdapterError> {
    match output {
        ToolOutput::Text(value) => Ok(Value::String(value.wire_value())),
        ToolOutput::Json(value) => Ok(Value::String(match value.content_ref() {
            Some(content) => content.wire_marker(),
            None => canonical_json(value)?,
        })),
    }
}

fn canonical_json(value: &Value) -> Result<String, ProtocolAdapterError> {
    fn ordered(value: &Value) -> Value {
        match value {
            Value::Array(values) => Value::Array(values.iter().map(ordered).collect()),
            Value::Object(object) => {
                let mut keys = object.keys().collect::<Vec<_>>();
                keys.sort_unstable();
                let mut output = Map::new();
                for key in keys {
                    output.insert(key.clone(), ordered(&object[key]));
                }
                Value::Object(output)
            }
            value => value.clone(),
        }
    }

    serde_json::to_string(&ordered(value))
        .map_err(|error| ProtocolAdapterError::Serialization(error.to_string()))
}

fn render_image_url(source: &ImageSource) -> String {
    match source {
        ImageSource::Url { url } => url.clone(),
        ImageSource::Base64 { media_type, data } => {
            format!("data:{media_type};base64,{data}")
        }
    }
}

/// Opaque protocol-specific fields have no cross-protocol alias.
fn reasoning_text(state: &OpaqueProviderState) -> Option<&Value> {
    match state.kind.as_str() {
        "reasoning_content" => Some(&state.value),
        "thinking" => state.value.get("thinking"),
        _ => None,
    }
}

fn native_tool_id(
    request: &ModelRequestIRV1,
    profile: &CandidateProtocolProfile,
    id: &str,
) -> Result<String, ProtocolAdapterError> {
    Ok(super::continuation::project_tool_id(
        id,
        request.ingress_protocol,
        profile.capability.upstream_protocol,
    )?)
}

fn reject_namespace(
    namespace: &Option<String>,
    protocol: IngressProtocol,
) -> Result<(), ProtocolAdapterError> {
    if namespace.is_some() {
        Err(ProtocolAdapterError::ClientUnrepresentable(format!(
            "namespace Tool identity is not representable by {protocol:?}"
        )))
    } else {
        Ok(())
    }
}

fn collapse_chat_content(content: Vec<Value>) -> Value {
    if content.len() == 1 && content[0]["type"] == "text" {
        content[0]["text"].clone()
    } else {
        Value::Array(content)
    }
}

fn role_label(role: &MessageRole) -> &'static str {
    match role {
        MessageRole::User => "user",
        MessageRole::Assistant => "assistant",
        MessageRole::System => "system",
        MessageRole::Developer => "developer",
    }
}

fn instruction_role_label(role: &InstructionRole) -> &'static str {
    match role {
        InstructionRole::System => "system",
        InstructionRole::Developer => "developer",
    }
}

fn role_label_messages(role: &MessageRole) -> Result<&'static str, ProtocolAdapterError> {
    match role {
        MessageRole::User => Ok("user"),
        MessageRole::Assistant => Ok("assistant"),
        MessageRole::System | MessageRole::Developer => {
            Err(ProtocolAdapterError::ClientUnrepresentable(
                "Messages cannot preserve a distinct Responses input system/developer role or its position".into(),
            ))
        }
    }
}

// Protect only the occurrences owned by configured control producers, after
// protocol normalization has finished inspecting their ordinary JSON values.
fn protect_control_literals(body: &mut Value, controls: &Value) {
    match controls {
        Value::Object(fields) => {
            for (key, control) in fields {
                if let Some(value) = body.get_mut(key) {
                    protect_control_literals(value, control);
                }
            }
        }
        Value::String(_) => *body = crate::content_ref::literal_wire_value(body),
        _ => {}
    }
}
