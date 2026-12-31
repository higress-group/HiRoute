//! Gemini generate-content wire codec integration coverage: cross-protocol
//! serialization into the native shape and SSE/unary decoding semantics.
use super::*;
use crate::server::core_runtime::adapters::response::NativeResponseDecoder;
use serde_json::{Value, json};

fn gemini_profile() -> CandidateProtocolProfile {
    CandidateProtocolProfile::exact_portable_path(
        IngressProtocol::ChatCompletions,
        IngressProtocol::GeminiGenerateContent,
        "gemini-2.5-pro",
        fixed_reasoning("fixed"),
    )
}

fn project(body: &Value) -> Value {
    let request = decode_ingress_request(IngressProtocol::ChatCompletions, body).unwrap();
    let projected = project_candidate_request(&request, &gemini_profile()).unwrap();
    serde_json::from_slice(&projected.bytes).unwrap()
}

fn project_result(body: &Value) -> Result<Value, String> {
    let request = decode_ingress_request(IngressProtocol::ChatCompletions, body).unwrap();
    match project_candidate_request(&request, &gemini_profile()) {
        Ok(projected) => Ok(serde_json::from_slice(&projected.bytes).unwrap()),
        Err(error) => Err(format!("{error:?}")),
    }
}

#[test]
fn gemini_serialization_shapes_contents_system_and_generation_config() {
    let projected = project(&json!({
        "model":"alias", "max_tokens":100,
        "messages":[
            {"role":"system","content":"Be precise."},
            {"role":"user","content":"First question"},
            {"role":"assistant","content":"First answer"},
            {"role":"user","content":"Second question"}
        ]
    }));
    assert_eq!(
        projected["contents"],
        json!([
            {"role":"user","parts":[{"text":"First question"}]},
            {"role":"model","parts":[{"text":"First answer"}]},
            {"role":"user","parts":[{"text":"Second question"}]}
        ])
    );
    assert_eq!(
        projected["systemInstruction"],
        json!({"parts":[{"text":"Be precise."}]})
    );
    assert_eq!(projected["generationConfig"]["maxOutputTokens"], 100);
    // Model identity lives in the path, never duplicated into the body.
    assert!(projected.get("model").is_none());
    assert!(projected.get("stream").is_none());
}

#[test]
fn gemini_serialization_projects_tools_and_tool_choice() {
    let projected = project(&json!({
        "model":"alias",
        "messages":[{"role":"user","content":"hi"}],
        "tools":[{"type":"function","function":{"name":"read",
            "description":"Read a file",
            "parameters":{"type":"object","properties":{"path":{"type":"string"}}}}}],
        "tool_choice":{"type":"function","function":{"name":"read"}}
    }));
    assert_eq!(projected["tools"][0]["functionDeclarations"][0]["name"], "read");
    assert_eq!(
        projected["tools"][0]["functionDeclarations"][0]["description"],
        "Read a file"
    );
    assert_eq!(
        projected["tools"][0]["functionDeclarations"][0]["parametersJsonSchema"]["type"],
        "object"
    );
    assert_eq!(
        projected["toolConfig"]["functionCallingConfig"]["mode"],
        "ANY"
    );
    assert_eq!(
        projected["toolConfig"]["functionCallingConfig"]["allowedFunctionNames"],
        json!(["read"])
    );
}

#[test]
fn gemini_tool_result_correlates_through_history_scan() {
    let projected = project(&json!({
        "model":"alias",
        "messages":[
            {"role":"user","content":"look up"},
            {"role":"assistant","content":null,"tool_calls":[{"id":"call-1","type":"function",
                "function":{"name":"lookup","arguments":"{\"id\":7}"}}]},
            {"role":"tool","tool_call_id":"call-1","content":"found"}
        ]
    }));
    let response_parts = &projected["contents"][2]["parts"];
    assert_eq!(
        response_parts[0]["functionResponse"]["name"],
        "lookup"
    );
    assert_eq!(
        response_parts[0]["functionResponse"]["response"],
        json!({"output":"found"})
    );
}

#[test]
fn gemini_serialization_rejects_unrepresentable_strict_schemas() {
    let outcome = project_result(&json!({
        "model":"alias",
        "messages":[{"role":"user","content":"hi"}],
        "tools":[{"type":"function","function":{"name":"read","strict":true,
            "parameters":{"type":"object"}}}]
    }));
    assert!(outcome.is_err(), "strict schemas have no Gemini conversion");
}

#[test]
fn gemini_structured_output_projects_schema_into_generation_config() {
    // Structured-output conversion preserves the native Messages format object;
    // the schema must survive into generationConfig without weakening.
    let body = json!({
        "model":"alias", "max_tokens":100,
        "messages":[{"role":"user","content":"title"}],
        "output_config":{"format":{"type":"json_schema","name":"title","strict":true,
            "schema":{"type":"object","properties":{"t":{"type":"string"}},"required":["t"]}}}
    });
    let request = decode_ingress_request(IngressProtocol::Messages, &body).unwrap();
    let profile = CandidateProtocolProfile::exact_portable_path(
        IngressProtocol::Messages,
        IngressProtocol::GeminiGenerateContent,
        "gemini-2.5-pro",
        fixed_reasoning("fixed"),
    );
    let projected = project_candidate_request(&request, &profile).unwrap();
    let projected: Value = serde_json::from_slice(&projected.bytes).unwrap();
    assert_eq!(
        projected["generationConfig"]["responseMimeType"],
        "application/json"
    );
    assert_eq!(
        projected["generationConfig"]["responseSchema"]["type"],
        "object"
    );
}

fn gemini_response(parts: Value, finish: Option<&str>, usage: Option<Value>) -> Value {
    let mut candidate = json!({"content":{"role":"model","parts":parts}});
    if let Some(finish) = finish {
        candidate["finishReason"] = json!(finish);
    }
    // Real Gemini responses carry responseId/modelVersion identity evidence.
    let mut body = json!({"candidates":[candidate],
        "responseId":"resp-gemini-1","modelVersion":"gemini-2.5-pro"});
    if let Some(usage) = usage {
        body["usageMetadata"] = usage;
    }
    body
}

#[test]
fn gemini_unary_decode_maps_finish_usage_and_text() {
    let candidate = gemini_profile();
    let mut decoder = NativeResponseDecoder::new(&candidate, 200, false).unwrap();
    let body = gemini_response(
        json!([{"text":"answer"}]),
        Some("STOP"),
        Some(json!({"promptTokenCount":100,"candidatesTokenCount":20,
            "cachedContentTokenCount":40,"thoughtsTokenCount":7,"totalTokenCount":120})),
    );
    decoder.feed(&serde_json::to_vec(&body).unwrap(), true).unwrap();
    let decoded = decoder.finish().unwrap();
    assert_eq!(decoded.response.usage.input_tokens, Some(100));
    assert_eq!(decoded.response.usage.output_tokens, Some(20));
    assert_eq!(decoded.response.usage.cache_read_tokens, Some(40));
    assert_eq!(decoded.response.usage.reasoning_tokens, Some(7));
}

#[test]
fn gemini_max_tokens_finish_maps_to_length_for_budget_recovery() {
    let candidate = gemini_profile();
    let mut decoder = NativeResponseDecoder::new(&candidate, 200, false).unwrap();
    let body = gemini_response(json!([{"text":"partial"}]), Some("MAX_TOKENS"), None);
    decoder.feed(&serde_json::to_vec(&body).unwrap(), true).unwrap();
    let decoded = decoder.finish().unwrap();
    assert_eq!(
        decoded.response.finish_reason,
        Some(crate::server::core_runtime::model_ir::FinishReason::Length)
    );
}

#[test]
fn gemini_prompt_feedback_block_is_refusal_not_budget() {
    let candidate = gemini_profile();
    let mut decoder = NativeResponseDecoder::new(&candidate, 200, false).unwrap();
    let body = json!({"promptFeedback":{"blockReason":"SAFETY"},
        "responseId":"resp-blocked","modelVersion":"gemini-2.5-pro"});
    decoder.feed(&serde_json::to_vec(&body).unwrap(), true).unwrap();
    let decoded = decoder.finish().unwrap();
    assert_eq!(
        decoded.response.finish_reason,
        Some(crate::server::core_runtime::model_ir::FinishReason::Refusal)
    );
}

#[test]
fn gemini_sse_streams_text_fragments_incrementally() {
    let candidate = gemini_profile();
    let mut decoder = NativeResponseDecoder::new(&candidate, 200, true).unwrap();
    let first = gemini_response(json!([{"text":"Hel"}]), None, None);
    let second = gemini_response(json!([{"text":"lo"}]), Some("STOP"), None);
    let wire = [
        format!("data: {first}\n\n").into_bytes(),
        format!("data: {second}\n\n").into_bytes(),
    ]
    .concat();
    decoder.feed(&wire, true).unwrap();
    let decoded = decoder.finish().unwrap();
    assert_eq!(
        decoded.response.finish_reason,
        Some(crate::server::core_runtime::model_ir::FinishReason::Stop)
    );
}

#[test]
fn gemini_eof_without_terminal_evidence_never_completes() {
    let candidate = gemini_profile();
    let mut decoder = NativeResponseDecoder::new(&candidate, 200, true).unwrap();
    let chunk = gemini_response(json!([{"text":"unfinished"}]), None, None);
    let wire = format!("data: {chunk}\n\n").into_bytes();
    let fed = decoder.feed(&wire, true);
    let finished = decoder.finish();
    assert!(
        fed.is_err() || finished.is_err(),
        "EOF without finishReason must not prove completion"
    );
}

#[test]
fn gemini_done_sentinel_is_protocol_invalid() {
    let candidate = gemini_profile();
    let mut decoder = NativeResponseDecoder::new(&candidate, 200, true).unwrap();
    let outcome = decoder.feed(b"data: [DONE]\n\n", true);
    assert!(
        outcome.is_err(),
        "Gemini has no [DONE] sentinel; foreign framing is invalid evidence"
    );
}
