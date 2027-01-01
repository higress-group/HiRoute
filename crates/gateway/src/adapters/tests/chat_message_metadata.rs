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
fn chat_sampling_preserves_native_values_and_cannot_authorize_cleanup() {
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
    let messages = exact_state_profile(chat, IngressProtocol::Messages);
    assert!(project_candidate_request(&request, &messages).is_err());
    assert!(project_candidate_request_template(&request, &messages).is_err());
}

#[test]
fn chat_sampling_maps_only_valid_controls_to_responses() {
    let chat = IngressProtocol::ChatCompletions;
    let profile = exact_state_profile(chat, IngressProtocol::Responses);
    for fields in [
        json!({"temperature":0}),
        json!({"top_p":1}),
        json!({"temperature":0.3,"top_p":0.95}),
        json!({"temperature":2,"top_p":0}),
    ] {
        let mut body = document();
        body.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        let request = decode_ingress_request(chat, &body).unwrap();
        let direct = project_candidate_request(&request, &profile).unwrap();
        let template = project_candidate_request_template(&request, &profile).unwrap();
        let planned: serde_json::Value = serde_json::from_slice(&template.bytes).unwrap();
        assert_eq!(planned, direct.body);
        for name in ["temperature", "top_p"] {
            assert_eq!(planned.get(name), body.get(name));
        }
        assert!(
            project_candidate_request_template_with_cleanup(&request, &profile, Some(1)).is_err()
        );
        assert_eq!(request.native_body.as_ref(), Some(&body));
    }
    let mut body = document();
    body["temperature"] = json!(0.3);
    body["messages"][1]["vendor"] = json!(true);
    let unknown = decode_ingress_request(chat, &body).unwrap();
    assert!(project_candidate_request_template(&unknown, &profile).is_err());
    body["messages"][1]
        .as_object_mut()
        .unwrap()
        .remove("vendor");
    let mut missing = decode_ingress_request(chat, &body).unwrap();
    missing.native_body = None;
    assert!(project_candidate_request_template(&missing, &profile).is_err());
    for fields in [
        json!({"temperature":-0.1}),
        json!({"temperature":2.1}),
        json!({"temperature":null}),
        json!({"top_p":"0.8"}),
        json!({"top_p":1.01}),
        json!({"temperature":1,"top_p":false}),
        json!({"temperature":0,"extension":true}),
    ] {
        let mut body = document();
        body.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        let request = decode_ingress_request(chat, &body).unwrap();
        assert!(
            project_candidate_request(&request, &profile).is_err(),
            "{fields}"
        );
        assert!(
            project_candidate_request_template(&request, &profile).is_err(),
            "{fields}"
        );
    }
}
