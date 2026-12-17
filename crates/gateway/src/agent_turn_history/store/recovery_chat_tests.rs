use super::*;
use crate::server::core_runtime::{
    model_ir::{ResponseItemStatus, ToolKindV1},
    profiles::{CandidateProtocolProfile, fixed_reasoning},
};
use serde_json::{Value, json};

#[test]
fn chat_tool_results_continue_only_the_exact_delivered_batch() {
    check_chat_tool_results("");
}

#[test]
fn chat_tool_results_preserve_complete_reasoning_and_preamble() {
    check_chat_tool_results("Checking now.");
}

fn check_chat_tool_results(preamble: &str) {
    let chat = IngressProtocol::ChatCompletions;
    let mut body = json!({"model":"route","messages":[{"role":"user","content":"original input"}]});
    let f = Fixture::with_request(adapters::decode_ingress_request(chat, &body).unwrap());
    let profile = CandidateProtocolProfile::exact_portable_path(
        chat,
        chat,
        "physical",
        fixed_reasoning("fixed"),
    );
    let mut events = vec![ModelEvent::ReasoningDelta {
        index: 0,
        text: "planning".into(),
    }];
    if !preamble.is_empty() {
        events.push(ModelEvent::TextDelta {
            index: 1,
            text: preamble.into(),
        });
    }
    let mut calls = vec![];
    for index in 1..=2 {
        let id = format!("call-{index}");
        let arguments = json!({"n": index});
        calls.push(json!({
            "id":id, "type":"function",
            "function":{"name":"lookup","arguments":arguments.to_string()}
        }));
        events.push(ModelEvent::ToolCallStarted {
            index: index + 1,
            logical_id: id.clone(),
            native_id: id.clone(),
            tool_kind: ToolKindV1::Function,
            namespace: None,
            name: "lookup".into(),
            owner: Box::new(profile.exact_provider_path().unwrap()),
            item_id: None,
        });
        events.push(ModelEvent::ToolCallFinished {
            index: index + 1,
            logical_id: id,
            tool_kind: ToolKindV1::Function,
            namespace: None,
            name: "lookup".into(),
            arguments,
            encrypted_function_args: None,
            status: ResponseItemStatus::Completed,
        });
    }
    let events = events
        .into_iter()
        .enumerate()
        .map(|(i, e)| ModelStreamEventV1::new(i as u64, e))
        .collect::<Vec<_>>();
    f.store.accept_output(&f.ticket, &events);
    let (prepared, branch) = f.snapshot();
    f.store
        .finish_request(
            &f.ticket,
            "original-request".into(),
            AgentTurnStatus::Completed,
            vec![],
            RequestCompletion {
                terminal: false,
                downstream_delivered: true,
                tool_batch: None,
            },
            Instant::now(),
        )
        .unwrap();
    let main = f
        .store
        .capture_shared_scope(&f.scope, Instant::now())
        .unwrap();
    assert!(main.completed_main_actor(&branch));
    let proof = RecoveredPredecessor {
        source: RecoverySource::DeliveredHop,
        boundary: main.branches[0].state.response_boundary,
        tools: None,
    };
    let receiver = AgentTurnHistoryStore::new(10_000_000, Duration::from_secs(60));
    receiver
        .install_shared_scope(main, Duration::ZERO, Instant::now())
        .unwrap();
    let analyze = |value: &Value| {
        let request = adapters::decode_ingress_request(chat, value).unwrap();
        receiver
            .prepare_scoped_request_with_mode(
                &f.scope,
                &request,
                f.replay.as_ref().unwrap(),
                None,
                &mode(),
            )
            .unwrap()
    };
    let decide = |a: &AnalyzedRequest| {
        receiver.candidate_main_source(
            &f.scope,
            &branch,
            &branch,
            &f.ticket.agent_turn_id,
            "original-request",
            0,
            1,
            true,
            a,
            &inputs(),
        )
    };
    body["messages"].as_array_mut().unwrap().extend([
        json!({"role":"assistant","content":preamble,"reasoning_content":"planning","tool_calls":calls}),
        json!({"role":"tool","tool_call_id":"call-2","content":"two"}),
        json!({"role":"tool","tool_call_id":"call-1","content":"one"}),
    ]);
    for (path, value) in [
        ("/messages/0/content", json!("modified")),
        ("/messages/1/content", json!("modified")),
        ("/messages/1/reasoning_content", json!("changed")),
        ("/messages/1/reasoning_content", json!("")),
        (
            "/messages/1/tool_calls/0/function/arguments",
            json!("{\"n\":9}"),
        ),
        ("/messages/1/tool_calls/0/function/name", json!("other")),
        ("/messages/1/tool_calls/0/id", json!("other")),
        ("/messages/2/tool_call_id", json!("other")),
        ("/messages/2/tool_call_id", json!("call-1")),
    ] {
        let mut bad = body.clone();
        *bad.pointer_mut(path).unwrap() = value;
        assert_eq!(
            decide(&analyze(&bad)),
            MainRecoveryDecision::Reject,
            "{path}"
        );
    }
    let mut partial = body.clone();
    partial["messages"].as_array_mut().unwrap().pop();
    assert_eq!(decide(&analyze(&partial)), MainRecoveryDecision::Reject);
    let mut omitted = body.clone();
    omitted["messages"][1]
        .as_object_mut()
        .unwrap()
        .remove("reasoning_content");
    assert_eq!(decide(&analyze(&omitted)), MainRecoveryDecision::Reject);
    for extra in [
        json!({"role":"user","content":"new"}),
        json!({"role":"tool","tool_call_id":"other","content":"extra"}),
    ] {
        let mut bad = body.clone();
        bad["messages"].as_array_mut().unwrap().push(extra);
        assert_eq!(decide(&analyze(&bad)), MainRecoveryDecision::Reject);
    }
    for field in ["name", "unmodeled"] {
        let mut bad = body.clone();
        bad["messages"][2][field] = json!("other");
        assert_eq!(decide(&analyze(&bad)), MainRecoveryDecision::Reject);
    }
    let analyzed = analyze(&body);
    assert!(!prepared.verify_recovery(
        &branch,
        &f.ticket.agent_turn_id,
        &proof,
        &analyzed,
        &inputs()
    ));
    assert_eq!(decide(&analyzed), MainRecoveryDecision::UseMain);
    let (begin, _) = receiver
        .begin_with_admission(
            f.scope.clone(),
            plan(),
            analyzed,
            inputs(),
            Instant::now(),
            || Some(()),
        )
        .unwrap()
        .unwrap();
    let AgentTurnBegin::Continuation { ticket, .. } = begin else {
        panic!("callback must keep the original turn")
    };
    assert_eq!(ticket.agent_turn_id, f.ticket.agent_turn_id);
    let inner = receiver.inner.lock();
    let entry = &inner.entries[&ticket.key];
    assert_eq!(entry.active.association_unverified, !preamble.is_empty());
    assert_eq!(entry.branch_id, branch);
    assert!(!ticket.allow_affinity);
    assert!(ticket.proven_predecessor_message_count.is_none());
}

#[test]
fn shared_chat_fields_require_both_parts_without_granting_affinity() {
    let chat = IngressProtocol::ChatCompletions;
    let mut body = json!({"model":"route","messages":[{"role":"user","content":"original input"}]});
    let f = Fixture::with_request(adapters::decode_ingress_request(chat, &body).unwrap());
    f.store.accept_output(
        &f.ticket,
        &[
            ModelStreamEventV1::new(
                0,
                ModelEvent::ReasoningDelta {
                    index: 0,
                    text: "planning".into(),
                },
            ),
            ModelStreamEventV1::new(
                1,
                ModelEvent::TextDelta {
                    index: 1,
                    text: "answer".into(),
                },
            ),
        ],
    );
    let (prepared, branch) = f.snapshot();
    f.store
        .finish_request(
            &f.ticket,
            "original-request".into(),
            AgentTurnStatus::Completed,
            vec![],
            RequestCompletion {
                terminal: true,
                downstream_delivered: true,
                tool_batch: None,
            },
            Instant::now(),
        )
        .unwrap();
    let main = f
        .store
        .capture_shared_scope(&f.scope, Instant::now())
        .unwrap();
    let proof = RecoveredPredecessor {
        source: RecoverySource::DeliveredHop,
        boundary: main.branches[0].state.response_boundary,
        tools: None,
    };
    let receiver = AgentTurnHistoryStore::new(10_000_000, Duration::from_secs(60));
    receiver
        .install_shared_scope(main.clone(), Duration::ZERO, Instant::now())
        .unwrap();
    body["messages"].as_array_mut().unwrap().extend([
        json!({"role":"assistant","content":"answer","reasoning_content":"planning"}),
        json!({"role":"user","content":"next"}),
    ]);
    let analyze = |body: &Value| {
        let req = adapters::decode_ingress_request(chat, body).unwrap();
        receiver
            .prepare_scoped_request_with_mode(
                &f.scope,
                &req,
                f.replay.as_ref().unwrap(),
                None,
                &mode(),
            )
            .unwrap()
    };
    let decide = |a: &AnalyzedRequest| {
        receiver.candidate_main_source(
            &f.scope,
            &branch,
            &branch,
            &f.ticket.agent_turn_id,
            "original-request",
            0,
            1,
            true,
            a,
            &inputs(),
        )
    };
    for assistant in [
        json!({"role":"assistant","content":"answer"}),
        json!({"role":"assistant","content":"answer","reasoning_content":""}),
        json!({"role":"assistant","content":"answer","reasoning_content":"different"}),
        json!({"role":"assistant","content":"changed","reasoning_content":"planning"}),
        json!({"role":"assistant","content":"answer","reasoning_content":"planning","unknown":true}),
    ] {
        let mut bad = body.clone();
        bad["messages"][1] = assistant;
        assert_eq!(decide(&analyze(&bad)), MainRecoveryDecision::Reject);
    }
    let mut bad = body.clone();
    bad["vendor"] = json!(true);
    assert_eq!(decide(&analyze(&bad)), MainRecoveryDecision::Reject);
    let mut bad = body.clone();
    bad["messages"][0]["content"] = json!("changed");
    assert_eq!(decide(&analyze(&bad)), MainRecoveryDecision::Reject);
    let analyzed = analyze(&body);
    assert!(!prepared.verify_recovery(
        &branch,
        &f.ticket.agent_turn_id,
        &proof,
        &analyzed,
        &inputs()
    ));
    assert_eq!(decide(&analyzed), MainRecoveryDecision::UseMain);
    let mut ambiguous = main;
    let mut sibling = ambiguous.branches[0].clone();
    sibling.key = AgentTurnHistoryKey([43; 32]);
    sibling.state.branch_id = "other".into();
    ambiguous.branches.push(sibling);
    let other = AgentTurnHistoryStore::new(10_000_000, Duration::from_secs(60));
    other
        .install_shared_scope(ambiguous, Duration::ZERO, Instant::now())
        .unwrap();
    assert!(!other.completed_main_continuity(&f.scope, &branch, &analyzed, &inputs()));
    let (begin, _) = receiver
        .begin_with_admission(
            f.scope.clone(),
            plan(),
            analyzed,
            inputs(),
            Instant::now(),
            || Some(()),
        )
        .unwrap()
        .unwrap();
    let AgentTurnBegin::NewTurn { ticket, .. } = begin else {
        panic!("next user input must open a new turn")
    };
    assert!(!ticket.allow_affinity && ticket.proven_predecessor_message_count.is_none());
    let inner = receiver.inner.lock();
    let entry = &inner.entries[&ticket.key];
    assert_eq!(entry.branch_id, branch);
    assert_eq!(entry.active.ordinal, 2);
    assert!(entry.active.association_unverified);
}
