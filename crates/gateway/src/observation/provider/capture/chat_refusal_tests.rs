use super::*;
use crate::agent_turn_history::boundary::BoundaryCapture;
use crate::server::core_runtime::profiles::fixed_reasoning;
use serde_json::{Value, json};

// Pass the same model output through native forwarding and accepted-frame capture.
fn capture(stream: bool, refusal: Option<Value>) -> CanonicalFrameDelivery {
    let chat = IngressProtocol::ChatCompletions;
    let profile = Arc::new(CandidateProtocolProfile::exact_portable_path(
        chat,
        chat,
        "physical",
        fixed_reasoning("fixed"),
    ));
    let projection = ToolIdProjection::new(chat);
    let mut projector = NativeResponseProjector::new_for_observation(
        &profile,
        stream,
        "alias".into(),
        None,
        projection.clone(),
    )
    .unwrap();
    let mut tracker =
        CanonicalResponseTracker::new(profile, projection, None, stream, "alias".into());
    let mut call = json!({
        "id":"call-1", "type":"function",
        "function":{"name":"lookup","arguments":"{\"n\":7}"}
    });
    if stream {
        call["index"] = json!(0);
    }
    let mut message = json!({"role":"assistant","content":"","tool_calls":[call]});
    if let Some(value) = refusal {
        message["refusal"] = value;
    }
    let response = |choice: Value| json!({"id":"response","model":"physical","choices":[choice]});
    let wire = if stream {
        let first = response(json!({"index":0,"delta":message,"finish_reason":null}));
        let last = response(json!({"index":0,"delta":{},"finish_reason":"tool_calls"}));
        format!("data: {first}\n\ndata: {last}\n\ndata: [DONE]\n\n").into_bytes()
    } else {
        serde_json::to_vec(&response(
            json!({"index":0,"message":message,"finish_reason":"tool_calls"}),
        ))
        .unwrap()
    };
    let mut delivery = CanonicalFrameDelivery::default();
    tracker.observe(CapturedNativeEvent::Head(200)).unwrap();
    tracker
        .observe(CapturedNativeEvent::Body(wire.clone()))
        .unwrap();
    tracker.observe(CapturedNativeEvent::EndStream).unwrap();
    for unit in projector.feed(&wire, true).unwrap() {
        delivery.merge(
            tracker
                .correlate_accepted_output(&unit.bytes, false)
                .unwrap(),
        );
    }
    delivery.merge(tracker.correlate_accepted_output(&[], true).unwrap());
    delivery
}

fn check_chat_refusal(stream: bool) {
    for (refusal, real) in [
        (None, false),
        (Some(Value::Null), false),
        (Some(json!("")), false),
        (Some(json!(" ")), true),
        (Some(json!("declined")), true),
    ] {
        let delivery = capture(stream, refusal.clone());
        let mut boundary = BoundaryCapture::default();
        for event in &delivery.events {
            boundary.accept(&event.event);
        }
        assert!(
            delivery
                .events
                .iter()
                .any(|e| matches!(e.event, ModelEvent::ToolCallFinished { .. }))
        );
        assert_eq!(boundary.evidence().is_some(), !real, "refusal={refusal:?}");
        assert_eq!(
            delivery
                .events
                .iter()
                .any(|e| matches!(e.event, ModelEvent::RefusalFinished { .. })),
            real,
            "refusal={refusal:?}"
        );
    }
}

#[test]
fn chat_empty_refusal_preserves_streamed_tool_boundary() {
    check_chat_refusal(true);
}

#[test]
fn chat_empty_refusal_preserves_nonstream_tool_boundary() {
    check_chat_refusal(false);
}
