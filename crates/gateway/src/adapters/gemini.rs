//! Gemini `generateContent` / `streamGenerateContent` wire mapping.
//!
//! Pure conversion between the canonical IR and Gemini wire JSON. Integration
//! with candidate profiles, credential authority and transport lives in the
//! owning adapter dispatch sites; this module owns only exact wire semantics.
//!
//! Wire facts (https://ai.google.dev/api/generate-content):
//! - roles are `user`/`model`; system instructions are a top-level Content.
//! - function calls/results are parts without transport IDs; roundtrip
//!   identity is positional and by function name.
//! - thinking parts carry `thought: true` and may carry an opaque
//!   `thoughtSignature` required for multi-turn function-calling replay.
//! - terminal evidence is the candidate `finishReason`; prompt-level blocking
//!   is `promptFeedback.blockReason` with zero candidates.

use serde_json::{Map, Value, json};

use crate::content_ref::{ContentValueExt, JsonValueExt};
use crate::server::core_runtime::model_ir::{
    ContentPart, FinishReason, ImageSource, MessageRole, ModelUsage, ToolResultStatusV1,
};

use crate::server::request_plan::IngressProtocol;

use super::ProtocolAdapterError;

/// Provider-state kind carrying one exact Gemini part object so native replay
/// can re-emit `thought`/`thoughtSignature` fields byte-faithfully. Conversion
/// to other protocols treats it as opaque, non-portable state.
pub const GEMINI_THOUGHT_STATE_KIND: &str = "gemini_thought_part";

/// Maps a Gemini candidate finishReason string to the canonical reason.
/// Unknown or absent values never become Stop: they stay explicit `Other`.
pub fn map_finish_reason(reason: Option<&str>) -> FinishReason {
    match reason {
        Some("STOP") => FinishReason::Stop,
        Some("MAX_TOKENS") => FinishReason::Length,
        Some(
            "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII"
            | "IMAGE_SAFETY" | "IMAGE_PROHIBITED_CONTENT" | "IMAGE_RECITATION",
        ) => FinishReason::Refusal,
        Some(other) => FinishReason::Other(other.into()),
        None => FinishReason::Other("finish_reason_absent".into()),
    }
}

/// Maps Gemini usageMetadata onto canonical usage. `toolUsePromptTokenCount`
/// is part of the prompt-side total already reported inside promptTokenCount
/// per the API contract, so it is not double-counted; thoughts count as
/// reasoning tokens.
pub fn map_usage(metadata: &Value) -> ModelUsage {
    let get = |key: &str| metadata.get(key).and_then(Value::as_u64);
    ModelUsage {
        input_tokens: get("promptTokenCount"),
        output_tokens: get("candidatesTokenCount"),
        cache_read_tokens: get("cachedContentTokenCount"),
        cache_write_tokens: None,
        reasoning_tokens: get("thoughtsTokenCount"),
    }
}

/// Canonical role for one IR message, or an exactness error. Gemini contents
/// have no system/developer role; instructions are a separate top-level field.
pub fn role_label_gemini(role: &MessageRole) -> Result<&'static str, ProtocolAdapterError> {
    match role {
        MessageRole::User => Ok("user"),
        MessageRole::Assistant => Ok("model"),
        MessageRole::System | MessageRole::Developer => Err(
            ProtocolAdapterError::ClientUnrepresentable(
                "Gemini contents cannot preserve a system/developer message role or its position; use the instruction channel".into(),
            ),
        ),
    }
}

/// Renders one canonical assistant/user message content part into Gemini
/// parts. Tool results only appear in user content; callers own ordering.
pub fn render_part_gemini(part: &ContentPart) -> Result<Vec<Value>, ProtocolAdapterError> {
    match part {
        ContentPart::Text { text } => Ok(vec![json!({"text": text.wire_value()})]),
        ContentPart::Image { source } => match source {
            ImageSource::Base64 { media_type, data } => Ok(vec![json!({
                "inlineData": {"mimeType": media_type, "data": data.wire_value()},
            })]),
            ImageSource::Url { .. } => Err(ProtocolAdapterError::ClientUnrepresentable(
                "Gemini fileData requires an exact mime type that a bare image URL does not carry".into(),
            )),
        },
        ContentPart::ToolCall {
            tool_kind, name, arguments, raw_arguments, ..
        } => {
            if *tool_kind != crate::server::core_runtime::model_ir::ToolKindV1::Function {
                return Err(ProtocolAdapterError::ClientUnrepresentable(
                    "Gemini cannot express custom tool calls".into(),
                ));
            }
            if raw_arguments.is_some() {
                return Err(ProtocolAdapterError::ClientUnrepresentable(
                    "Gemini functionCall args require valid JSON".into(),
                ));
            }
            let args = match arguments {
                Value::Null => json!({}),
                other => other.clone(),
            };
            if !args.is_object() {
                return Err(ProtocolAdapterError::ClientUnrepresentable(
                    "Gemini functionCall args must be a JSON object".into(),
                ));
            }
            Ok(vec![json!({
                "functionCall": {"name": crate::content_ref::literal_wire_value(name), "args": args},
            })])
        }
        ContentPart::ToolResult { .. } => {
            // Gemini functionResponse parts require the function name, which the
            // canonical result part does not carry: identity lives in logical_id
            // and the continuation/tool-id map. Result rendering therefore belongs
            // to the caller, which resolves the exact function name first. See
            // render_tool_result_gemini.
            Err(ProtocolAdapterError::ClientUnrepresentable(
                "tool results must be rendered through render_tool_result_gemini with the resolved function name".into(),
            ))
        }
        ContentPart::ProviderState { state } => {
            if state.kind == GEMINI_THOUGHT_STATE_KIND {
                Ok(vec![state.value.wire_value()])
            } else {
                Err(ProtocolAdapterError::ClientUnrepresentable(format!(
                    "provider state kind {} is not representable in Gemini contents",
                    state.kind
                )))
            }
        }
    }
}

/// Renders one canonical tool result with its resolved exact function name.
/// Gemini `functionResponse` parts carry no transport call ID: `name` is the
/// only correlation evidence, so the caller must resolve it from the
/// continuation/tool-id map rather than inventing one.
pub fn render_tool_result_gemini(
    function_name: &str,
    output: &crate::server::core_runtime::model_ir::ToolOutput,
    status: ToolResultStatusV1,
) -> Result<Value, ProtocolAdapterError> {
    if function_name.trim().is_empty() {
        return Err(ProtocolAdapterError::Serialization(
            "Gemini functionResponse requires a non-empty function name".into(),
        ));
    }
    let mut response = match output {
        crate::server::core_runtime::model_ir::ToolOutput::Json(value) => {
            match value.content_ref() {
                Some(content) => json!({"output": content.wire_marker()}),
                None if value.is_object() => value.clone(),
                None => json!({"output": value}),
            }
        }
        crate::server::core_runtime::model_ir::ToolOutput::Text(text) => {
            json!({"output": text.wire_value()})
        }
    };
    if status == ToolResultStatusV1::Failed {
        if let Some(object) = response.as_object_mut() {
            object.insert("error".into(), Value::Bool(true));
        }
    }
    if !response.is_object() {
        return Err(ProtocolAdapterError::Serialization(
            "Gemini functionResponse response must remain a JSON object".into(),
        ));
    }
    Ok(json!({
        "functionResponse": {"name": function_name, "response": response},
    }))
}

/// Parses the error envelope `{error: {code, message, status}}`.
pub fn parse_error_envelope(body: &Value) -> Option<(Option<u16>, Option<String>, Option<String>)> {
    let error = body.get("error")?;
    let code = error.get("code").and_then(Value::as_u64).map(|c| c as u16);
    let message = error.get("message").and_then(Value::as_str).map(str::to_string);
    let status = error.get("status").and_then(Value::as_str).map(str::to_string);
    Some((code, message.or(status.clone()), status))
}

#[allow(dead_code)]
fn empty_object() -> Value {
    Value::Object(Map::new())
}


/// Resolves the per-request wire path for one candidate. Non-Gemini
/// protocols keep their static pinned path untouched; Gemini expands the
/// pinned template with the frozen model identity and the closed streaming
/// derivation. Invalid templates or model identities are exactness errors,
/// never silently passed through.
pub fn wire_request_path(
    protocol: IngressProtocol,
    template: &str,
    model: &str,
    stream: bool,
) -> Result<String, ProtocolAdapterError> {
    if protocol != IngressProtocol::GeminiGenerateContent {
        return Ok(template.to_owned());
    }
    expand_gemini_request_path(template, model, stream).ok_or_else(|| {
        ProtocolAdapterError::ClientUnrepresentable(
            "Gemini request-path template or model identity failed validation".into(),
        )
    })
}

/// The canonical authority path for one candidate protocol, or the static
/// pinned path for non-Gemini protocols. Used wherever lease, operational or
/// credential identity must compare exact paths.
pub fn authority_request_path(protocol: IngressProtocol, template: &str, model: &str) -> Option<String> {
    if protocol != IngressProtocol::GeminiGenerateContent {
        return Some(template.to_owned());
    }
    expand_gemini_authority_path(template, model)
}

/// The single template slot in a pinned Gemini request path.
pub const GEMINI_MODEL_SLOT: &str = "{model}";

const GEMINI_UNARY_ACTION: &str = ":generateContent";
const GEMINI_STREAM_ACTION: &str = ":streamGenerateContent";

/// Validates one pinned Gemini request-path template. The template is the
/// pinned authority fact: exactly one `{model}` slot, no other braces, static
/// segments inside the executable-endpoint byte rules, and the unary action as
/// the canonical terminal action. Streaming is never pinned; it is a closed
/// mechanical derivation applied per request.
pub fn valid_gemini_path_template(template: &str) -> bool {
    // Single authority: the domain registry validation owns the template rule so
    // ingestion-time and execution-time validation can never drift apart.
    hiroute_domain::valid_gemini_path_template(template)
}

/// Validates one frozen Gemini model identity for path substitution. Model
/// values are candidate authority, but they cross a trust boundary into a URL
/// path segment, so they are validated against the documented Gemini model-id
/// shape rather than trusted blindly. Slashes, percent signs, colons and
/// control characters are rejected so no path traversal, smuggling or
/// re-encoding ambiguity is possible.
pub fn valid_gemini_path_model(model: &str) -> bool {
    !model.is_empty()
        && model.len() <= 128
        && model.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
        })
}

fn expand_template(template: &str, model: &str) -> Option<String> {
    if !valid_gemini_path_template(template) || !valid_gemini_path_model(model) {
        return None;
    }
    Some(template.replacen(GEMINI_MODEL_SLOT, model, 1))
}

/// The canonical authority path for one candidate: the pinned template with
/// the frozen model substituted and the unary action. Lease, operational-target
/// and credential comparisons all use this exact string; the streaming
/// derivation below never enters authority identity.
pub fn expand_gemini_authority_path(template: &str, model: &str) -> Option<String> {
    expand_template(template, model)
}

/// The per-request wire path for one attempt. Streaming selects the stream
/// action and the documented `alt=sse` query; both are closed constants, never
/// influenced by request content. The unary form carries no query because
/// pinned paths never contain query evidence.
pub fn expand_gemini_request_path(template: &str, model: &str, stream: bool) -> Option<String> {
    let expanded = expand_template(template, model)?;
    if !stream {
        return Some(expanded);
    }
    let base = expanded.strip_suffix(GEMINI_UNARY_ACTION)?;
    Some(format!("{base}{GEMINI_STREAM_ACTION}?alt=sse"))
}

/// Compares one concrete wire path against the canonical authority path,
/// admitting exactly the closed streaming derivation. Any other deviation —
/// different model, foreign action, injected query — fails the comparison.
pub fn gemini_path_matches_authority(canonical: &str, wire_path: &str) -> bool {
    if wire_path == canonical {
        return true;
    }
    let Some(base) = canonical.strip_suffix(GEMINI_UNARY_ACTION) else {
        return false;
    };
    let stream_form = format!("{base}{GEMINI_STREAM_ACTION}");
    wire_path == stream_form
        || wire_path == format!("{stream_form}?alt=sse")
}

#[cfg(test)]

mod tests {
    use super::*;
    use crate::server::core_runtime::model_ir::FinishReason;

    #[test]
    fn finish_reason_mapping_is_exact_and_conservative() {
        assert_eq!(map_finish_reason(Some("STOP")), FinishReason::Stop);
        assert_eq!(map_finish_reason(Some("MAX_TOKENS")), FinishReason::Length);
        assert_eq!(map_finish_reason(Some("SAFETY")), FinishReason::Refusal);
        assert_eq!(
            map_finish_reason(Some("RECITATION")),
            FinishReason::Refusal
        );
        assert_eq!(
            map_finish_reason(Some("BLOCKLIST")),
            FinishReason::Refusal
        );
        assert_eq!(
            map_finish_reason(Some("PROHIBITED_CONTENT")),
            FinishReason::Refusal
        );
        assert_eq!(
            map_finish_reason(Some("MALFORMED_FUNCTION_CALL")),
            FinishReason::Other("MALFORMED_FUNCTION_CALL".into())
        );
        assert_eq!(
            map_finish_reason(Some("MISSING_THOUGHT_SIGNATURE")),
            FinishReason::Other("MISSING_THOUGHT_SIGNATURE".into())
        );
        assert_eq!(
            map_finish_reason(None),
            FinishReason::Other("finish_reason_absent".into())
        );
        // Unknown future values stay explicit, never silent Stop.
        assert_eq!(
            map_finish_reason(Some("NEW_FUTURE_REASON")),
            FinishReason::Other("NEW_FUTURE_REASON".into())
        );
    }

    #[test]
    fn usage_mapping_splits_cache_and_thoughts() {
        let metadata = json!({
            "promptTokenCount": 100,
            "candidatesTokenCount": 20,
            "cachedContentTokenCount": 40,
            "thoughtsTokenCount": 7,
            "totalTokenCount": 127,
        });
        let usage = map_usage(&metadata);
        assert_eq!(usage.input_tokens, Some(100));
        assert_eq!(usage.output_tokens, Some(20));
        assert_eq!(usage.cache_read_tokens, Some(40));
        assert_eq!(usage.reasoning_tokens, Some(7));
        assert_eq!(usage.cache_write_tokens, None);
    }

    #[test]
    fn error_envelope_parses_google_shape() {
        let body = json!({"error": {"code": 400, "message": "bad", "status": "INVALID_ARGUMENT"}});
        let (code, message, status) = parse_error_envelope(&body).expect("envelope");
        assert_eq!(code, Some(400));
        assert_eq!(message.as_deref(), Some("bad"));
        assert_eq!(status.as_deref(), Some("INVALID_ARGUMENT"));
    }

    #[test]
    fn system_role_is_unrepresentable_in_contents() {
        assert!(role_label_gemini(&MessageRole::System).is_err());
        assert_eq!(role_label_gemini(&MessageRole::User).unwrap(), "user");
        assert_eq!(role_label_gemini(&MessageRole::Assistant).unwrap(), "model");
    }

    #[test]
    fn image_url_is_rejected_as_inexact() {
        let part = ContentPart::Image {
            source: ImageSource::Url {
                url: crate::content_ref::ContentValue::from("https://x/y.png"),
            },
        };
        assert!(render_part_gemini(&part).is_err());
    }

    #[test]
    fn path_template_validation_is_closed() {
        assert!(valid_gemini_path_template(
            "/v1beta/models/{model}:generateContent"
        ));
        assert!(!valid_gemini_path_template("/v1beta/models/{model}"));
        assert!(!valid_gemini_path_template(
            "/v1beta/models/{model}:streamGenerateContent"
        ));
        assert!(!valid_gemini_path_template(
            "/v1beta/models/{model}/{model}:generateContent"
        ));
        assert!(!valid_gemini_path_template(
            "/v1beta/models/{model}:generateContent?alt=sse"
        ));
        assert!(!valid_gemini_path_template(
            "/v1beta/models/{model}%00:generateContent"
        ));
        assert!(!valid_gemini_path_template("/v1beta/models/:generateContent"));
    }

    #[test]
    fn path_model_validation_rejects_injection() {
        assert!(valid_gemini_path_model("gemini-2.5-pro"));
        assert!(valid_gemini_path_model("gemini-3-pro-preview"));
        assert!(!valid_gemini_path_model(""));
        assert!(!valid_gemini_path_model("../admin"));
        assert!(!valid_gemini_path_model("a/b"));
        assert!(!valid_gemini_path_model("a%2fb"));
        assert!(!valid_gemini_path_model("a:streamGenerateContent"));
        assert!(!valid_gemini_path_model("a?key=1"));
    }

    #[test]
    fn request_path_expansion_is_exact() {
        let template = "/v1beta/models/{model}:generateContent";
        assert_eq!(
            expand_gemini_request_path(template, "gemini-2.5-pro", false).as_deref(),
            Some("/v1beta/models/gemini-2.5-pro:generateContent")
        );
        assert_eq!(
            expand_gemini_request_path(template, "gemini-2.5-pro", true).as_deref(),
            Some("/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse")
        );
        assert!(expand_gemini_request_path(template, "bad/model", false).is_none());
    }

    #[test]
    fn authority_matching_admits_only_the_closed_stream_derivation() {
        let canonical = "/v1beta/models/gemini-2.5-pro:generateContent";
        assert!(gemini_path_matches_authority(canonical, canonical));
        assert!(gemini_path_matches_authority(
            canonical,
            "/v1beta/models/gemini-2.5-pro:streamGenerateContent"
        ));
        assert!(gemini_path_matches_authority(
            canonical,
            "/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse"
        ));
        assert!(!gemini_path_matches_authority(
            canonical,
            "/v1beta/models/gemini-2.5-flash:generateContent"
        ));
        assert!(!gemini_path_matches_authority(
            canonical,
            "/v1beta/models/gemini-2.5-pro:generateContent?key=leak"
        ));
        assert!(!gemini_path_matches_authority(
            canonical,
            "/v1beta/models/gemini-2.5-pro:batchGenerateContent"
        ));
    }
}

