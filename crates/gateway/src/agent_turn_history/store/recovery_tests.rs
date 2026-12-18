use super::*;
use crate::runtime_fingerprint::FingerprintMode;
use crate::server::core_runtime::{
    adapters,
    model_ir::{ModelEvent, ModelStreamEventV1},
    profiles::ComplexityV1,
};
use crate::server::request_plan::IngressProtocol;

struct Fixture {
    store: Arc<AgentTurnHistoryStore>,
    scope: AgentTurnHistoryKey,
    ticket: AgentTurnTicket,
    root: std::path::PathBuf,
    manager: Option<crate::replay::ReplayManager>,
    replay: Option<ReplayStore>,
}
impl Fixture {
    fn new() -> Self {
        let request=adapters::decode_ingress_request(IngressProtocol::Responses,
            &serde_json::json!({"model":"route","input":[{"role":"user","content":"original input"}]})).unwrap();
        Self::with_request(request)
    }

    fn with_request(request: ModelRequestIRV1) -> Self {
        let (root, manager, replay) = crate::runtime_fingerprint::strong_tests::replay();
        let store = Arc::new(AgentTurnHistoryStore::new(
            10_000_000,
            Duration::from_secs(60),
        ));
        let scope = AgentTurnHistoryKey([42; 32]);
        let analyzed = store
            .prepare_scoped_request_with_mode(&scope, &request, &replay, None, &mode())
            .unwrap();
        let begin = store
            .begin_with_admission(
                scope.clone(),
                plan(),
                analyzed,
                inputs(),
                Instant::now(),
                || Some(()),
            )
            .unwrap()
            .unwrap()
            .0;
        let AgentTurnBegin::NewTurn { ticket, .. } = begin else {
            panic!("root")
        };
        let strategy = ComplexityV1::compile(Vec::<(String, String)>::new()).unwrap();
        let (decision, _) = ComplexityV1::decide(Some("original input"), None, &strategy).unwrap();
        store.commit_decision(&ticket, decision).unwrap();
        let _ = store.bind_request(&ticket, "original-request");
        Self {
            store,
            scope,
            ticket,
            root,
            manager: Some(manager),
            replay: Some(replay),
        }
    }
    fn snapshot(&self) -> (OwnedScopeSnapshot, String) {
        let source = self
            .store
            .capture_prepared_scope(&self.scope, &self.ticket, Instant::now())
            .unwrap();
        (source.snapshot, source.branch_id)
    }
    fn analyze(
        &self,
        snapshot: &OwnedScopeSnapshot,
        branch: &str,
        value: serde_json::Value,
        tools: bool,
    ) -> AnalyzedRequest {
        let request = adapters::decode_ingress_request(IngressProtocol::Responses, &value).unwrap();
        let heads = snapshot
            .recovery_heads(branch, &self.ticket.agent_turn_id, tools)
            .unwrap();
        self.store
            .prepare_scoped_request_with_heads(
                &request,
                self.replay.as_ref().unwrap(),
                None,
                &mode(),
                heads,
            )
            .unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.replay.take();
        self.manager.take();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}
fn mode() -> FingerprintMode {
    FingerprintMode::shared(3, [19; 32])
}
fn inputs() -> TurnDecisionInputs {
    TurnDecisionInputs {
        native_turn: None,
        history_continuity: crate::context_hold::HistoryContinuity::NoCheckpoint,
        reselect_on_user_message: true,
    }
}
fn plan() -> PlanSnapshot {
    PlanSnapshot {
        plan_id: "original-plan".into(),
        plan_revision: 1,
    }
}
fn proof(text: &str, source: RecoverySource) -> RecoveredPredecessor {
    let mut boundary = crate::agent_turn_history::boundary::BoundaryCapture::with_mode(&mode());
    boundary.accept(&ModelEvent::TextDelta {
        index: 0,
        text: text.into(),
    });
    RecoveredPredecessor {
        source,
        boundary: boundary.evidence(),
        tools: None,
    }
}
fn full(text: &str) -> serde_json::Value {
    serde_json::json!({"model":"route","input":[
    {"role":"user","content":"original input"},{"role":"assistant","content":text},{"role":"user","content":"next input"}]})
}

#[test]
fn latest_full_candidate_restores_ids_and_new_ownership_without_fabricating_capture_or_hop() {
    let f = Fixture::new();
    let (snapshot, branch) = f.snapshot();
    let analyzed = f.analyze(&snapshot, &branch, full("latest output"), false);
    let recovery = proof("latest output", RecoverySource::ClientVerifiedPrepared);
    assert!(snapshot.verify_recovery(
        &branch,
        &f.ticket.agent_turn_id,
        &recovery,
        &analyzed,
        &inputs()
    ));
    let target = AgentTurnHistoryStore::new(10_000_000, Duration::from_secs(60));
    // Ensure the target process has a different token counter, then import through the owner.
    {
        let mut inner = target.inner.lock();
        inner.allocate_token().unwrap();
        inner.allocate_request_token().unwrap();
    }
    target
        .install_recovered_scope(
            snapshot,
            &branch,
            &f.ticket.agent_turn_id,
            recovery,
            Duration::from_secs(2),
            Duration::from_secs(7),
            Instant::now(),
        )
        .unwrap();
    let inner = target.inner.lock();
    let entry = inner.entries.get(&f.ticket.key).unwrap();
    assert_eq!(entry.active.agent_turn_id, f.ticket.agent_turn_id);
    assert_eq!(entry.branch_id, branch);
    assert_ne!(entry.entry_token, f.ticket.entry_token);
    assert!(entry.pending_request.is_none() && entry.pending_tool_handoff.is_none());
    assert_eq!(entry.snapshot_pins, 0);
    assert!(
        entry.history_partial
            && entry.active.capture_partial
            && !entry.active.provider_outcomes_known
    );
    assert!(!entry.delivery_confirmed && !entry.confirmed_hop());
    assert!(entry.association_boundary().is_some());
    assert!(entry.active.steps.is_empty() && entry.active.executions.is_empty());
    assert!(entry.imported_idle_age >= Duration::from_secs(53));
    drop(inner);
    let encoded = target
        .capture_shared_scope(&f.scope, Instant::now())
        .unwrap()
        .encode()
        .unwrap();
    assert!(
        !String::from_utf8(encoded)
            .unwrap()
            .contains("recovered_predecessor")
    );
    let begin = target
        .begin_with_admission(
            f.scope.clone(),
            plan(),
            analyzed,
            inputs(),
            Instant::now(),
            || Some(()),
        )
        .unwrap()
        .unwrap()
        .0;
    let ticket = match begin {
        AgentTurnBegin::NewTurn { ticket, .. } | AgentTurnBegin::Continuation { ticket, .. } => {
            ticket
        }
    };
    assert!(
        target
            .inner
            .lock()
            .entries
            .get(&ticket.key)
            .unwrap()
            .recovered_predecessor
            .is_none(),
        "next admission consumes request-local proof"
    );
    assert!(
        !ticket.allow_affinity,
        "a recovered association is not provider affinity authority"
    );
    assert_eq!(ticket.proven_predecessor_message_count, None);

    target.abort(&ticket);
}

#[test]
fn ordinary_text_public_ancestor_or_older_equal_output_does_not_identify_latest_version() {
    let f = Fixture::new();
    let (snapshot, branch) = f.snapshot();
    let recovery = proof("latest unique output", RecoverySource::DeliveredHop);
    for value in [
        serde_json::json!({"model":"route","input":[{"role":"user","content":"next input"}]}),
        full("older public output"),
        serde_json::json!({"model":"route","input":[{"role":"user","content":"original input"},
            {"role":"assistant","content":"latest unique output"},{"role":"user","content":"missed input"},
            {"role":"assistant","content":"unrecorded output"},{"role":"user","content":"next input"}]}),
    ] {
        let analyzed = f.analyze(&snapshot, &branch, value, false);
        assert!(!snapshot.verify_recovery(
            &branch,
            &f.ticket.agent_turn_id,
            &recovery,
            &analyzed,
            &inputs()
        ));
    }
    let analyzed = f.analyze(&snapshot, &branch, full("same public output"), false);
    let candidate = proof("same public output", RecoverySource::ClientVerifiedPrepared);
    assert!(snapshot.verify_recovery(
        &branch,
        &f.ticket.agent_turn_id,
        &candidate,
        &analyzed,
        &inputs()
    ));
    // A prior accepted record with the same checkpoint+output is equally plausible.
    f.store.accept_output(
        &f.ticket,
        &[ModelStreamEventV1::new(
            0,
            ModelEvent::TextDelta {
                index: 0,
                text: "same public output".into(),
            },
        )],
    );
    f.store
        .finish_request(
            &f.ticket,
            "prior-version-request".into(),
            AgentTurnStatus::Completed,
            vec![],
            true,
            Instant::now(),
        )
        .unwrap();
    assert!(f.store.recovery_ambiguous(
        &f.scope,
        &branch,
        &f.ticket.agent_turn_id,
        "new-candidate-request",
        &analyzed,
        &inputs()
    ));
    {
        let mut inner = f.store.inner.lock();
        let entry = inner.entries.get_mut(&f.ticket.key).unwrap();
        entry.active.native_turn = Some([1; 32]);
        entry.branch_cursor = (Some([2; 32]), Some([3; 32]));
    }
    let mut hinted = analyzed;
    hinted.set_branch_cursor(Some([4; 32]), Some([5; 32]));
    let mut hints = inputs();
    hints.native_turn = Some([6; 32]);
    assert!(
        f.store.recovery_ambiguous(
            &f.scope,
            &branch,
            &f.ticket.agent_turn_id,
            "new-candidate-request",
            &hinted,
            &hints
        ),
        "native/cursor hints cannot distinguish an otherwise equal prior strong output"
    );
}

#[test]
fn strict_tool_candidate_accepts_full_batch_results_but_not_a_wrong_or_missing_call() {
    let f = Fixture::new();
    let (snapshot, branch) = f.snapshot();
    let batch=DeliveredToolBatch::from_completed_output_with_mode(&[serde_json::json!({
        "type":"function_call","call_id":"latest-call","name":"lookup","arguments":"{}","status":"completed"})],|_|true,&mode()).unwrap();
    let recovery = RecoveredPredecessor {
        source: RecoverySource::ClientVerifiedPrepared,
        boundary: None,
        tools: Some(Arc::new(batch)),
    };
    for (call, expected) in [("latest-call", true), ("older-call", false)] {
        let value = serde_json::json!({"model":"route","input":[{"role":"user","content":"original input"},
            {"type":"function_call","call_id":call,"name":"lookup","arguments":"{}","status":"completed"},
            {"type":"function_call_output","call_id":call,"output":"result"}]});
        let analyzed = f.analyze(&snapshot, &branch, value, true);
        assert_eq!(
            snapshot.verify_recovery(
                &branch,
                &f.ticket.agent_turn_id,
                &recovery,
                &analyzed,
                &inputs()
            ),
            expected
        );
        if expected {
            assert!(
                !analyzed.boundaries.is_empty(),
                "tool callback has a measurable full wire edge"
            );
            let conflict = RecoveredPredecessor {
                source: RecoverySource::ClientVerifiedPrepared,
                boundary: proof(
                    "conflicting response",
                    RecoverySource::ClientVerifiedPrepared,
                )
                .boundary,
                tools: recovery.tools.clone(),
            };
            assert!(
                !snapshot.verify_recovery(
                    &branch,
                    &f.ticket.agent_turn_id,
                    &conflict,
                    &analyzed,
                    &inputs()
                ),
                "a comparable saved full response conflict remains stronger than a tool match"
            );
        }
    }
}

#[test]
fn recovered_proof_expires_with_original_ttl_and_capture_gap_clears_it() {
    let f = Fixture::new();
    let (snapshot, branch) = f.snapshot();
    let target = AgentTurnHistoryStore::new(10_000_000, Duration::from_secs(60));
    target
        .install_recovered_scope(
            snapshot,
            &branch,
            &f.ticket.agent_turn_id,
            proof("output", RecoverySource::DeliveredHop),
            Duration::from_secs(61),
            Duration::from_secs(1),
            Instant::now(),
        )
        .unwrap();
    assert!(target.inner.lock().entries.is_empty());
    let (snapshot, branch) = f.snapshot();
    target
        .install_recovered_scope(
            snapshot,
            &branch,
            &f.ticket.agent_turn_id,
            proof("output", RecoverySource::DeliveredHop),
            Duration::ZERO,
            Duration::from_secs(10),
            Instant::now(),
        )
        .unwrap();
    assert!(
        target
            .inner
            .lock()
            .entries
            .get(&f.ticket.key)
            .unwrap()
            .confirmed_hop()
    );
    target.note_capture_gap(&f.scope);
    assert!(
        target
            .inner
            .lock()
            .entries
            .get(&f.ticket.key)
            .unwrap()
            .recovered_predecessor
            .is_none()
    );
}

#[test]
fn contextual_full_with_strict_tools_restores_the_same_turn_without_affinity_or_cleanup_authority()
{
    let f = Fixture::new();
    let (snapshot, branch) = f.snapshot();
    let batch=DeliveredToolBatch::from_completed_output_with_mode(&[serde_json::json!({
        "type":"function_call","call_id":"unique-latest","name":"lookup","arguments":"{}","status":"completed"})],|_|true,&mode()).unwrap();
    let tool_bytes = batch.retained_bytes();
    let value = serde_json::json!({"model":"route","input":[{"role":"user","content":"original input"},
        {"type":"function_call","call_id":"unique-latest","name":"lookup","arguments":"{}","status":"completed"},
        {"type":"function_call_output","call_id":"unique-latest","output":"result"}]});
    let analyzed = f.analyze(&snapshot, &branch, value, true);
    let incoming = analyzed.boundaries[0].1;
    let mut contextual = serde_json::to_value(incoming).unwrap();
    contextual["encrypted"] = true.into();
    let contextual: crate::agent_turn_history::boundary::BoundaryEvidence =
        serde_json::from_value(contextual).unwrap();
    assert_eq!(contextual.matches(incoming), Some(true));
    let recovery = RecoveredPredecessor {
        source: RecoverySource::ClientVerifiedPrepared,
        boundary: Some(contextual),
        tools: Some(Arc::new(batch)),
    };
    assert!(snapshot.verify_recovery(
        &branch,
        &f.ticket.agent_turn_id,
        &recovery,
        &analyzed,
        &inputs()
    ));
    let recovery = snapshot
        .normalize_recovery_proof(&branch, &f.ticket.agent_turn_id, recovery, &analyzed)
        .unwrap();
    assert!(
        recovery.boundary.is_none() && recovery.tools.is_some(),
        "strict tools must not upgrade contextual full proof"
    );
    let target = AgentTurnHistoryStore::new(10_000_000, Duration::from_secs(60));
    target
        .install_recovered_scope(
            snapshot,
            &branch,
            &f.ticket.agent_turn_id,
            recovery,
            Duration::ZERO,
            Duration::from_secs(30),
            Instant::now(),
        )
        .unwrap();
    {
        let inner = target.inner.lock();
        let entry = inner.entries.get(&f.ticket.key).unwrap();
        let mut without = entry.clone();
        without.recovered_predecessor = None;
        assert_eq!(
            entry_bytes(&f.ticket.key, entry) - entry_bytes(&f.ticket.key, &without),
            size_of::<RecoveredPredecessor>() + tool_bytes
        );
    }
    let begin = target
        .begin_with_admission(
            f.scope.clone(),
            plan(),
            analyzed,
            inputs(),
            Instant::now(),
            || Some(()),
        )
        .unwrap()
        .unwrap()
        .0;
    let AgentTurnBegin::Continuation { ticket, .. } = begin else {
        panic!("strict callback remains original turn")
    };
    assert_eq!(ticket.agent_turn_id, f.ticket.agent_turn_id);
    assert_eq!(ticket.revision, f.ticket.revision + 1);
    assert!(!ticket.allow_affinity);
    assert_eq!(ticket.proven_predecessor_message_count, None);
    let admission = target.bind_request(&ticket, "callback-request").unwrap();
    assert_eq!(admission.ordinal, 1);
    assert_eq!(admission.branch_id, branch);
    let inner = target.inner.lock();
    let entry = inner.entries.get(&ticket.key).unwrap();
    assert!(entry.recovered_predecessor.is_none() && !entry.delivery_confirmed);
    assert!(entry.active.capture_partial && !entry.active.provider_outcomes_known);
    drop(inner);
    target.abort(&ticket);
}

#[test]
fn contextual_text_alone_never_recovers_and_plain_local_entries_pay_only_one_pointer() {
    assert_eq!(
        size_of::<Option<Box<RecoveredPredecessor>>>(),
        size_of::<usize>()
    );
    let f = Fixture::new();
    let (snapshot, branch) = f.snapshot();
    let analyzed = f.analyze(&snapshot, &branch, full("contextual public answer"), false);
    let mut recovery = proof(
        "contextual public answer",
        RecoverySource::ClientVerifiedPrepared,
    );
    let mut encoded = serde_json::to_value(recovery.boundary.unwrap()).unwrap();
    encoded["encrypted"] = true.into();
    recovery.boundary = Some(serde_json::from_value(encoded).unwrap());
    assert!(!snapshot.verify_recovery(
        &branch,
        &f.ticket.agent_turn_id,
        &recovery,
        &analyzed,
        &inputs()
    ));
}

#[test]
fn three_hops_prefer_b_completed_main_only_when_c_independently_proves_b_latest_output() {
    for b_tools in [false, true] {
        let f = Fixture::new();
        let (snapshot, branch) = f.snapshot();
        let a_batch=DeliveredToolBatch::from_completed_output_with_mode(&[serde_json::json!({
            "type":"function_call","call_id":"call-a","name":"lookup","arguments":"{}","status":"completed"})],|_|true,&mode()).unwrap();
        let a_proof = RecoveredPredecessor {
            source: RecoverySource::ClientVerifiedPrepared,
            boundary: None,
            tools: Some(Arc::new(a_batch)),
        };
        let b_request = serde_json::json!({"model":"route","input":[{"role":"user","content":"original input"},
            {"type":"function_call","call_id":"call-a","name":"lookup","arguments":"{}","status":"completed"},
            {"type":"function_call_output","call_id":"call-a","output":"result-a"}]});
        let b_analyzed = f.analyze(&snapshot, &branch, b_request.clone(), true);
        assert!(snapshot.verify_recovery(
            &branch,
            &f.ticket.agent_turn_id,
            &a_proof,
            &b_analyzed,
            &inputs()
        ));
        let b = AgentTurnHistoryStore::new(10_000_000, Duration::from_secs(60));
        b.install_recovered_scope(
            snapshot,
            &branch,
            &f.ticket.agent_turn_id,
            a_proof,
            Duration::ZERO,
            Duration::from_secs(30),
            Instant::now(),
        )
        .unwrap();
        let begin = b
            .begin_with_admission(
                f.scope.clone(),
                plan(),
                b_analyzed,
                inputs(),
                Instant::now(),
                || Some(()),
            )
            .unwrap()
            .unwrap()
            .0;
        let AgentTurnBegin::Continuation {
            ticket: b_ticket, ..
        } = begin
        else {
            panic!("B resumes A")
        };
        let _ = b.bind_request(&b_ticket, "request-b");
        b.accept_output(
            &b_ticket,
            &[ModelStreamEventV1::new(
                0,
                ModelEvent::TextDelta {
                    index: 0,
                    text: "unique B output".into(),
                },
            )],
        );
        let prepared = b
            .capture_prepared_scope(&f.scope, &b_ticket, Instant::now())
            .unwrap();
        assert!(
            prepared.boundary.unwrap().evidence().is_some(),
            "B prepared boundary survives A stage scoring gap"
        );
        let mut c_request = b_request.clone();
        c_request["input"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"role":"assistant","content":"unique B output"}));
        let tool_batch = if b_tools {
            let profile=crate::server::core_runtime::profiles::CandidateProtocolProfile::exact_portable_path(
                IngressProtocol::Responses,IngressProtocol::Responses,"physical",crate::server::core_runtime::profiles::fixed_reasoning("fixed"));
            let owner = profile.exact_provider_path().unwrap();
            b.accept_output(&b_ticket,&[
                ModelStreamEventV1::new(1,ModelEvent::ToolCallStarted{index:1,logical_id:"call-b".into(),native_id:"call-b".into(),tool_kind:crate::server::core_runtime::model_ir::ToolKindV1::Function,namespace:None,name:"lookup".into(),owner:Box::new(owner),item_id:None}),
                ModelStreamEventV1::new(2,ModelEvent::ToolCallFinished{index:1,logical_id:"call-b".into(),tool_kind:crate::server::core_runtime::model_ir::ToolKindV1::Function,namespace:None,name:"lookup".into(),arguments:serde_json::json!({}),encrypted_function_args:None,status:crate::server::core_runtime::model_ir::ResponseItemStatus::Completed})]);
            let call = serde_json::json!({"type":"function_call","call_id":"call-b","name":"lookup","arguments":"{}","status":"completed"});
            c_request["input"].as_array_mut().unwrap().extend([call.clone(),serde_json::json!({"type":"function_call_output","call_id":"call-b","output":"result-b"})]);
            Some(Arc::new(
                DeliveredToolBatch::from_completed_output_with_mode(&[call], |_| true, &mode())
                    .unwrap(),
            ))
        } else {
            c_request["input"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!({"role":"user","content":"C next input"}));
            None
        };
        b.finish_request(
            &b_ticket,
            "request-b".into(),
            AgentTurnStatus::Completed,
            vec![],
            RequestCompletion {
                terminal: false,
                downstream_delivered: true,
                tool_batch,
            },
            Instant::now(),
        )
        .unwrap();
        let main = b.capture_shared_scope(&f.scope, Instant::now()).unwrap();
        assert!(main.completed_main_actor(&branch));
        assert!(
            !main.contains_request(&branch, &f.ticket.agent_turn_id, "original-request", true),
            "completed main belongs to B, not old A sibling"
        );
        let c = AgentTurnHistoryStore::new(10_000_000, Duration::from_secs(60));
        c.install_shared_scope(main, Duration::ZERO, Instant::now())
            .unwrap();
        let analyze = |value: serde_json::Value| {
            let request =
                adapters::decode_ingress_request(IngressProtocol::Responses, &value).unwrap();
            let mut heads = c.scoped_request_heads(&f.scope);
            heads.push((1, true));
            heads.sort_unstable();
            heads.dedup();
            c.prepare_scoped_request_with_heads(
                &request,
                f.replay.as_ref().unwrap(),
                None,
                &mode(),
                heads,
            )
            .unwrap()
        };
        let good = analyze(c_request);
        assert_eq!(
            c.candidate_main_source(
                &f.scope,
                &branch,
                &branch,
                &f.ticket.agent_turn_id,
                "original-request",
                0,
                1,
                true,
                &good,
                &inputs()
            ),
            MainRecoveryDecision::UseMain
        );
        for bad in [
            b_request,
            serde_json::json!({"model":"route","input":[{"role":"user","content":"plain C text"}]}),
        ] {
            let bad = analyze(bad);
            assert_eq!(
                c.candidate_main_source(
                    &f.scope,
                    &branch,
                    &branch,
                    &f.ticket.agent_turn_id,
                    "original-request",
                    0,
                    1,
                    true,
                    &bad,
                    &inputs()
                ),
                MainRecoveryDecision::Reject,
                "C cannot use an old A public proof or ordinary text to bypass B latest output"
            );
        }
        assert_eq!(
            c.candidate_main_source(
                &f.scope,
                &branch,
                &branch,
                &f.ticket.agent_turn_id,
                "new-candidate",
                1,
                1,
                true,
                &good,
                &inputs()
            ),
            MainRecoveryDecision::RecoverOriginal,
            "same-base main remains predecessor and cannot mask a current latest candidate"
        );
        let begin = c
            .begin_with_admission(
                f.scope.clone(),
                plan(),
                good,
                inputs(),
                Instant::now(),
                || Some(()),
            )
            .unwrap()
            .unwrap()
            .0;
        let c_ticket = match begin {
            AgentTurnBegin::Continuation { ticket, .. }
            | AgentTurnBegin::NewTurn { ticket, .. } => ticket,
        };
        if b_tools {
            assert_eq!(c_ticket.agent_turn_id, b_ticket.agent_turn_id);
        }
        assert_eq!(c_ticket.revision, b_ticket.revision + 1);
        assert!(
            c.inner
                .lock()
                .entries
                .get(&c_ticket.key)
                .unwrap()
                .history_partial
        );
        c.abort(&c_ticket);
    }
}

#[test]
fn current_capture_gap_blocks_a_full_boundary_even_when_stage_was_already_partial() {
    for gap in [false, true] {
        let f = Fixture::new();
        {
            let mut inner = f.store.inner.lock();
            inner
                .entries
                .get_mut(&f.ticket.key)
                .unwrap()
                .active
                .capture_partial = true;
        }
        f.store.accept_output(
            &f.ticket,
            &[ModelStreamEventV1::new(
                0,
                ModelEvent::TextDelta {
                    index: 0,
                    text: "accepted prefix".into(),
                },
            )],
        );
        if gap {
            f.store.note_capture_gap(&f.scope);
        } else {
            f.store.mark_output_partial(&f.ticket);
        }
        let prepared = f
            .store
            .capture_prepared_scope(&f.scope, &f.ticket, Instant::now())
            .unwrap();
        assert!(
            prepared.boundary.unwrap().evidence().is_none(),
            "current partial output cannot certify a prepared full response"
        );
        f.store
            .finish_request(
                &f.ticket,
                "original-request".into(),
                AgentTurnStatus::Completed,
                vec![],
                true,
                Instant::now(),
            )
            .unwrap();
        let inner = f.store.inner.lock();
        let entry = inner.entries.get(&f.ticket.key).unwrap();
        assert!(entry.response_boundary.is_none());
        assert!(entry.active.capture_partial && entry.history_partial);
    }
}

#[test]
fn exact_full_predecessor_accepts_a_new_native_user_turn_without_weakening_tool_or_cursor_gates() {
    let f = Fixture::new();
    {
        let mut inner = f.store.inner.lock();
        let entry = inner.entries.get_mut(&f.ticket.key).unwrap();
        entry.active.native_turn = Some([1; 32]);
        entry.branch_cursor = (Some([3; 32]), Some([4; 32]));
    }
    let (snapshot, branch) = f.snapshot();
    let recovery = proof("accepted A output", RecoverySource::ClientVerifiedPrepared);
    let mut analyzed = f.analyze(&snapshot, &branch, full("accepted A output"), false);
    analyzed.set_branch_cursor(Some([3; 32]), Some([4; 32]));
    let mut new_turn = inputs();
    new_turn.native_turn = Some([2; 32]);
    assert!(
        snapshot.verify_recovery(
            &branch,
            &f.ticket.agent_turn_id,
            &recovery,
            &analyzed,
            &new_turn
        ),
        "independent full response plus new user input outvotes a changed activation hint"
    );
    analyzed.set_branch_cursor(Some([5; 32]), Some([4; 32]));
    assert!(!snapshot.verify_recovery(
        &branch,
        &f.ticket.agent_turn_id,
        &recovery,
        &analyzed,
        &new_turn
    ));
    analyzed.set_branch_cursor(Some([3; 32]), Some([4; 32]));
    let mismatch = f.analyze(&snapshot, &branch, full("conflicting response"), false);
    assert!(!snapshot.verify_recovery(
        &branch,
        &f.ticket.agent_turn_id,
        &recovery,
        &mismatch,
        &new_turn
    ));
    let batch=DeliveredToolBatch::from_completed_output_with_mode(&[serde_json::json!({
        "type":"function_call","call_id":"call-A","name":"lookup","arguments":"{}","status":"completed"})],|_|true,&mode()).unwrap();
    let tools = RecoveredPredecessor {
        source: RecoverySource::ClientVerifiedPrepared,
        boundary: None,
        tools: Some(Arc::new(batch)),
    };
    let callback=f.analyze(&snapshot,&branch,serde_json::json!({"model":"route","input":[
        {"role":"user","content":"original input"},
        {"type":"function_call","call_id":"call-A","name":"lookup","arguments":"{}","status":"completed"},
        {"type":"function_call_output","call_id":"call-A","output":"result"}]}),true);
    assert!(
        !snapshot.verify_recovery(
            &branch,
            &f.ticket.agent_turn_id,
            &tools,
            &callback,
            &new_turn
        ),
        "tool-only callback cannot use the different native turn to cross stages"
    );
    let target = AgentTurnHistoryStore::new(10_000_000, Duration::from_secs(60));
    target
        .install_recovered_scope(
            snapshot,
            &branch,
            &f.ticket.agent_turn_id,
            recovery,
            Duration::ZERO,
            Duration::from_secs(30),
            Instant::now(),
        )
        .unwrap();
    let begin = target
        .begin_with_admission(
            f.scope.clone(),
            plan(),
            analyzed,
            new_turn,
            Instant::now(),
            || Some(()),
        )
        .unwrap()
        .unwrap()
        .0;
    let AgentTurnBegin::NewTurn {
        ticket,
        history,
        completed,
        inherited_decision,
    } = begin
    else {
        panic!("new real input opens a new ordinal");
    };
    assert_ne!(ticket.agent_turn_id, f.ticket.agent_turn_id);
    assert_eq!(
        completed.as_ref().unwrap().agent_turn_id,
        f.ticket.agent_turn_id
    );
    assert!(completed.as_ref().unwrap().history_partial);
    assert!(history.history_partial && inherited_decision.is_none());
    let admitted = target
        .bind_request(&ticket, "new-native-user-request")
        .unwrap();
    assert_eq!(admitted.ordinal, 2);
    assert_eq!(admitted.branch_id, branch);
    assert!(!ticket.allow_affinity && ticket.proven_predecessor_message_count.is_none());
    target.abort(&ticket);
}

#[test]
fn chat_sampling_preserves_only_exact_delivered_history() {
    use serde_json::json;
    let seed = json!({"model":"route","temperature":0.3,"messages":[
        {"role":"user","content":"original input"}
    ]});
    let chat = IngressProtocol::ChatCompletions;
    let f = Fixture::with_request(adapters::decode_ingress_request(chat, &seed).unwrap());
    f.store.accept_output(
        &f.ticket,
        &[ModelStreamEventV1::new(
            0,
            ModelEvent::TextDelta {
                index: 0,
                text: "accepted".into(),
            },
        )],
    );
    let (_, branch) = f.snapshot();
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
    let receiver = AgentTurnHistoryStore::new(10_000_000, Duration::from_secs(60));
    receiver
        .install_shared_scope(main, Duration::ZERO, Instant::now())
        .unwrap();
    let decide = |body: &serde_json::Value| {
        let request = adapters::decode_ingress_request(chat, body).unwrap();
        let analyzed = receiver
            .prepare_scoped_request_with_mode(
                &f.scope,
                &request,
                f.replay.as_ref().unwrap(),
                None,
                &mode(),
            )
            .unwrap();
        receiver.candidate_main_source(
            &f.scope,
            &branch,
            &branch,
            &f.ticket.agent_turn_id,
            "original-request",
            0,
            1,
            true,
            &analyzed,
            &inputs(),
        )
    };
    let mut next = json!({"model":"route","messages":[
        {"role":"user","content":"original input"},
        {"role":"assistant","content":"accepted"},
        {"role":"user","content":"follow-up"}
    ]});
    for fields in [
        json!({}),
        json!({"temperature":0}),
        json!({"temperature":0.3}),
        json!({"top_p":0.9}),
        json!({"temperature":2,"top_p":0,"max_tokens":128}),
    ] {
        let mut body = next.clone();
        body.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        assert_eq!(decide(&body), MainRecoveryDecision::UseMain, "{fields}");
    }
    for fields in [
        json!({"temperature":-0.1}),
        json!({"temperature":2.1}),
        json!({"top_p":1.1}),
        json!({"top_p":null}),
        json!({"temperature":"0"}),
        json!({"temperature":1,"top_p":false}),
        json!({"temperature":0,"vendor_extension":true}),
        json!({"top_p":1,"stream_options":{"include_usage":false}}),
    ] {
        let mut body = next.clone();
        body.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        assert_eq!(decide(&body), MainRecoveryDecision::Reject, "{fields}");
    }
    next["temperature"] = json!(0.5);
    for (i, field, value) in [
        (0, "content", "different input"),
        (1, "content", "different output"),
        (1, "unknown", "opaque"),
    ] {
        let mut body = next.clone();
        body["messages"][i][field] = json!(value);
        assert_eq!(decide(&body), MainRecoveryDecision::Reject);
    }
}

#[path = "recovery_chat_tests.rs"]
mod chat;
