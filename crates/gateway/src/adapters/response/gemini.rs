//! Gemini `generateContent` response decoding.
//!
//! Wire facts: SSE chunks and unary bodies share the `GenerateContentResponse`
//! shape. There is no `[DONE]` sentinel and no SSE event typing — terminal
//! evidence is the candidate `finishReason` in the final chunk, so EOF without
//! it can never prove completion. Function calls arrive complete in one part;
//! text and thought parts are ordered fragments of one candidate content.

use std::collections::BTreeMap;
use std::collections::VecDeque;

use serde_json::Value;

use crate::server::core_runtime::model_ir::{
    FinishReason, ModelError, ModelIrError, ModelStreamEventV1, ToolKindV1,
};

use super::super::gemini::{map_finish_reason, map_usage, parse_error_envelope};
use super::super::ProtocolAdapterError;
use super::wire::{checked_object, optional_str, parse_data};
use super::DecoderCore;

#[derive(Clone, Debug, Default)]
pub(super) struct GeminiState {
    next_index: u32,
    open_text: Option<u32>,
    open_thought: Option<u32>,
    call_ordinals: BTreeMap<String, u32>,
    started: bool,
}

impl GeminiState {
    fn fresh_index(&mut self) -> u32 {
        let index = self.next_index;
        self.next_index += 1;
        index
    }

    fn text_index(&mut self) -> u32 {
        match self.open_text {
            Some(index) => index,
            None => {
                let index = self.fresh_index();
                self.open_text = Some(index);
                index
            }
        }
    }

    fn thought_index(&mut self) -> u32 {
        match self.open_thought {
            Some(index) => index,
            None => {
                let index = self.fresh_index();
                self.open_thought = Some(index);
                index
            }
        }
    }

    fn close_all(&mut self) {
        self.open_text = None;
        self.open_thought = None;
    }
}

/// Decodes one SSE data frame carrying a complete GenerateContentResponse
/// chunk. Gemini emits no event-type field; event typing must be absent.
pub(super) fn decode_sse(
    core: &mut DecoderCore,
    state: &mut GeminiState,
    event_type: Option<&str>,
    data: &[u8],
    output: &mut VecDeque<ModelStreamEventV1>,
) -> Result<(), ProtocolAdapterError> {
    if event_type.is_some() {
        return Err(ModelIrError::InvalidResponseLifecycle(
            "Gemini SSE frames carry no event type".into(),
        )
        .into());
    }
    if data == b"[DONE]" {
        return Err(ModelIrError::InvalidResponseLifecycle(
            "Gemini streams have no [DONE] sentinel".into(),
        )
        .into());
    }
    let value = parse_data(data)?;
    decode_chunk(core, state, &value, output)
}

/// Decodes one unary GenerateContentResponse body.
pub(super) fn decode_nonstream(
    core: &mut DecoderCore,
    value: &Value,
    output: &mut VecDeque<ModelStreamEventV1>,
) -> Result<(), ProtocolAdapterError> {
    let mut state = GeminiState::default();
    decode_chunk(core, &mut state, value, output)
}

fn decode_chunk(
    core: &mut DecoderCore,
    state: &mut GeminiState,
    value: &Value,
    output: &mut VecDeque<ModelStreamEventV1>,
) -> Result<(), ProtocolAdapterError> {
    let object = checked_object(value)?;
    if object.contains_key("error") {
        let (code, message, status) =
            parse_error_envelope(value).ok_or(ModelIrError::InvalidField("error"))?;
        return core.fail(
            ModelError {
                status: code,
                code: status,
                message,
                retryable: None,
            },
            output,
        );
    }
    if !state.started {
        if let (Some(id), Some(model)) = (
            optional_str(object, "responseId")?,
            optional_str(object, "modelVersion")?,
        ) {
            core.start_response(id.into(), model.into(), output)?;
            state.started = true;
        }
    }
    if let Some(feedback) = object.get("promptFeedback") {
        decode_prompt_feedback(core, feedback, output)?;
    }
    // Usage applies before candidate processing: terminal completion seals the
    // accumulator, and Gemini carries usageMetadata in the same final chunk as
    // the candidate finishReason, so usage must land before any completion.
    if let Some(usage) = object.get("usageMetadata") {
        core.usage(map_usage(usage), output)?;
    }
    if let Some(candidates) = object.get("candidates") {
        let candidates = candidates
            .as_array()
            .ok_or(ModelIrError::InvalidField("candidates"))?;
        if candidates.len() > 1 {
            return Err(ModelIrError::InvalidResponseLifecycle(
                "Gemini multi-candidate responses are outside the canonical model".into(),
            )
            .into());
        }
        for candidate in candidates {
            decode_candidate(core, state, candidate, output)?;
        }
    }
    Ok(())
}

fn decode_prompt_feedback(
    core: &mut DecoderCore,
    feedback: &Value,
    output: &mut VecDeque<ModelStreamEventV1>,
) -> Result<(), ProtocolAdapterError> {
    let Some(block) = feedback.get("blockReason").and_then(Value::as_str) else {
        return Ok(());
    };
    if block.is_empty() || block == "BLOCK_REASON_UNSPECIFIED" {
        return Ok(());
    }
    // Prompt-level blocking returns zero candidates: a classified refusal
    // terminal with no visible content.
    core.finish_reason(FinishReason::Refusal, output)?;
    core.complete(output)
}

fn decode_candidate(
    core: &mut DecoderCore,
    state: &mut GeminiState,
    candidate: &Value,
    output: &mut VecDeque<ModelStreamEventV1>,
) -> Result<(), ProtocolAdapterError> {
    let object = checked_object(candidate)?;
    if let Some(content) = object.get("content").filter(|c| !c.is_null()) {
        let content = checked_object(content)?;
        if let Some(parts) = content.get("parts") {
            let parts = parts
                .as_array()
                .ok_or(ModelIrError::InvalidField("content.parts"))?;
            decode_parts(core, state, parts, output)?;
        }
    }
    if let Some(reason) = object.get("finishReason").and_then(Value::as_str) {
        if !reason.is_empty() && reason != "FINISH_REASON_UNSPECIFIED" {
            state.close_all();
            core.finish_reason(map_finish_reason(Some(reason)), output)?;
            core.complete(output)?;
        }
    }
    Ok(())
}

fn decode_parts(
    core: &mut DecoderCore,
    state: &mut GeminiState,
    parts: &[Value],
    output: &mut VecDeque<ModelStreamEventV1>,
) -> Result<(), ProtocolAdapterError> {
    for part in parts {
        let part = checked_object(part)?;
        if let Some(call) = part.get("functionCall") {
            state.close_all();
            decode_function_call(core, state, call, output)?;
            continue;
        }
        let is_thought = part.get("thought").and_then(Value::as_bool) == Some(true);
        if let Some(text) = part.get("text").and_then(Value::as_str) {
            if is_thought {
                state.open_text = None;
                let index = state.thought_index();
                if !text.is_empty() {
                    core.reasoning_delta(index, text.into(), output)?;
                }
            } else {
                state.open_thought = None;
                let index = state.text_index();
                if !text.is_empty() {
                    core.text_delta(index, text.into(), output)?;
                }
            }
        }
        if part.get("thoughtSignature").and_then(Value::as_str).is_some() {
            // The whole part is preserved exactly so native replay can re-emit
            // thought parts byte-faithfully; the signature alone is insufficient
            // evidence because it binds to the part it signs.
            core.provider_state(
                crate::server::request_plan::IngressProtocol::GeminiGenerateContent,
                super::super::gemini::GEMINI_THOUGHT_STATE_KIND,
                Value::Object(part.clone()),
                state.open_thought.or(state.open_text),
                output,
            )?;
        }
    }
    Ok(())
}

fn decode_function_call(
    core: &mut DecoderCore,
    state: &mut GeminiState,
    call: &Value,
    output: &mut VecDeque<ModelStreamEventV1>,
) -> Result<(), ProtocolAdapterError> {
    let call = checked_object(call)?;
    let name = call
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .ok_or(ModelIrError::InvalidField("functionCall.name"))?;
    let args = match call.get("args") {
        None | Some(Value::Null) => "{}".to_owned(),
        Some(value) if value.is_object() => serde_json::to_string(value)
            .map_err(|error| ModelIrError::InvalidJson(error.to_string()))?,
        Some(_) => return Err(ModelIrError::InvalidField("functionCall.args").into()),
    };
    let ordinal = state.call_ordinals.entry(name.to_owned()).or_insert(0);
    *ordinal += 1;
    let native_id = format!("gemini-call-{name}-{}", *ordinal);
    let index = state.fresh_index();
    core.tool_delta(
        index,
        native_id.clone(),
        ToolKindV1::Function,
        None,
        name.to_owned(),
        args,
        output,
    )?;
    core.finish_tool(
        index,
        native_id,
        ToolKindV1::Function,
        None,
        name.to_owned(),
        output,
    )
}
