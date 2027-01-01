use super::*;

#[test]
fn reads_only_assistant_text_and_reported_usage() {
    let response = json!({
        "model":"reported","output":[
            {"type":"reasoning","content":[{"type":"output_text","text":"hidden"}]},
            {"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}
        ],"usage":{"input_tokens":0,"output_tokens":3}
    });
    let reply = parse_reply(&response, UpstreamProtocol::Responses, None).unwrap();
    assert_eq!(
        serde_json::to_value(reply).unwrap(),
        json!({"reply":"ok","model":"reported","inputTokens":0,"outputTokens":3})
    );
    let chat = json!({"choices":[{"message":{"role":"assistant","content":"hello"}}],"usage":{"prompt_tokens":4,"completion_tokens":1}});
    let reply = parse_reply(&chat, UpstreamProtocol::ChatCompletions, None).unwrap();
    assert_eq!(
        (reply.input_tokens, reply.output_tokens),
        (Some(4), Some(1))
    );
    let messages = json!({"role":"assistant","content":[{"type":"thinking","text":"hidden"},{"type":"text","text":"a"},{"type":"text","text":"b"}]});
    let reply = parse_reply(&messages, UpstreamProtocol::Messages, None).unwrap();
    assert_eq!(reply.reply, "ab");
    assert!(reply.input_tokens.is_none() && reply.output_tokens.is_none());
}

#[test]
fn rejects_failed_empty_and_credential_echoes() {
    for value in [
        json!({"error":{"message":"raw failure"}}),
        json!({"role":"assistant","content":[{"type":"text","text":"  "}]}),
        json!({"role":"assistant","content":[{"type":"text","text":"echo secret-value"}]}),
        json!({"role":"assistant","model":"secret-value","content":[{"type":"text","text":"answer"}]}),
        json!({"role":"user","content":[{"type":"text","text":"echo"}]}),
    ] {
        assert!(parse_reply(&value, UpstreamProtocol::Messages, Some(b"secret-value")).is_err());
    }
}
