use super::*;
use crate::context_hold::visible_history_with_replay;

fn document() -> serde_json::Value {
    json!({"model":"alias","messages":[
        {"role":"user","content":"Read the value."},
        {"role":"assistant","content":"42"},
        {"role":"user","content":"Add eight."}
    ]})
}

#[test]
fn user_message_annotations_preserve_native_payload_and_canonical_history() {
    let baseline = document();
    let expected = decode_ingress_request(IngressProtocol::ChatCompletions, &baseline).unwrap();
    let expected_history = visible_history_with_replay(&expected, &[7; 32], None)
        .unwrap()
        .measure(None)
        .unwrap();
    for id in ["platform-message-1".to_owned(), "x".repeat(128)] {
        let mut body = baseline.clone();
        body["messages"][0]["message_id"] = json!(id);
        body["messages"][2]["message_id"] = json!("platform-message-2");
        let request = decode_ingress_request(IngressProtocol::ChatCompletions, &body).unwrap();
        assert!(!request.native_only);
        assert_eq!(request.messages, expected.messages);
        let history = visible_history_with_replay(&request, &[7; 32], None)
            .unwrap()
            .measure(None)
            .unwrap();
        assert_eq!(history.complete_digest, expected_history.complete_digest);
        let profile = exact_state_profile(
            IngressProtocol::ChatCompletions,
            IngressProtocol::ChatCompletions,
        );
        assert_eq!(
            project_candidate_request(&request, &profile).unwrap().body["messages"],
            body["messages"]
        );
        assert_eq!(request.native_body.as_ref(), Some(&body));
        body["messages"][2]["content"] = json!("Subtract eight.");
        let changed = decode_ingress_request(IngressProtocol::ChatCompletions, &body).unwrap();
        assert_ne!(
            visible_history_with_replay(&changed, &[7; 32], None)
                .unwrap()
                .measure(None)
                .unwrap()
                .complete_digest,
            history.complete_digest
        );
    }
}

#[test]
fn opaque_message_annotations_never_enable_history_reuse() {
    for id in [
        json!(null),
        json!(1),
        json!({"state":"opaque"}),
        json!(""),
        json!("line\nbreak"),
        json!("x".repeat(129)),
    ] {
        let mut body = document();
        body["messages"][0]["message_id"] = id;
        let request = decode_ingress_request(IngressProtocol::ChatCompletions, &body).unwrap();
        assert!(request.native_only);
        assert!(visible_history_with_replay(&request, &[7; 32], None).is_none());
        assert_eq!(request.native_body.as_ref(), Some(&body));
    }
    for role in ["assistant", "system", "developer", "tool"] {
        let mut body = document();
        body["messages"][0] = json!({"role":role,"content":"42","message_id":"opaque-id"});
        if role == "tool" {
            body["messages"][0]["tool_call_id"] = json!("call-1");
        }
        let request = decode_ingress_request(IngressProtocol::ChatCompletions, &body).unwrap();
        assert!(request.native_only);
        assert!(visible_history_with_replay(&request, &[7; 32], None).is_none());
    }
    let mut body = document();
    body["messages"][0]["message_id"] = json!("platform-message-1");
    body["messages"][0]["unknown_state"] = json!("must stay opaque");
    let request = decode_ingress_request(IngressProtocol::ChatCompletions, &body).unwrap();
    assert!(request.native_only);
    assert!(visible_history_with_replay(&request, &[7; 32], None).is_none());
}

#[test]
fn chat_sampling_stays_native_and_cannot_authorize_cleanup() {
    let chat = IngressProtocol::ChatCompletions;
    let native = exact_state_profile(chat, chat);
    let mut body = document();
    body["temperature"] = json!(0.3);
    body["top_p"] = json!(0.95);
    let request = decode_ingress_request(chat, &body).unwrap();
    assert!(request.native_only);
    let forwarded = project_candidate_request(&request, &native).unwrap().body;
    assert_eq!(forwarded["temperature"], body["temperature"]);
    assert_eq!(forwarded["top_p"], body["top_p"]);
    assert!(visible_history_with_replay(&request, &[7; 32], None).is_none());
    assert!(project_candidate_request_template_with_cleanup(&request, &native, Some(2)).is_err());
    for target in [IngressProtocol::Responses, IngressProtocol::Messages] {
        assert!(project_candidate_request(&request, &exact_state_profile(chat, target)).is_err());
    }
}
