use super::*;
use crate::replay::{ReplayConfig, ReplayManager, ReplayStore};
use crate::runtime_fingerprint::FingerprintMode;
use crate::server::core_runtime::{adapters, profiles::ComplexityV1};
use crate::server::request_plan::IngressProtocol;
use hiroute_gateway_core::runtime::body::BudgetTree;

struct Fixture {
    root: std::path::PathBuf,
    _manager: ReplayManager,
    replay: ReplayStore,
}
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "hiroute-state-codec-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&root).unwrap();
        let manager = ReplayManager::open(ReplayConfig {
            root: root.join("replay"),
            memory_threshold_bytes: 4096,
            record_bytes: 4096,
            orphan_ttl: Duration::from_secs(60),
        })
        .unwrap();
        let budget = BudgetTree::new(1024 * 1024, 1024 * 1024)
            .unwrap()
            .stream(1024 * 1024)
            .unwrap();
        let replay = manager.begin_request(budget).unwrap();
        Self {
            root,
            _manager: manager,
            replay,
        }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn seeded(
    mode: &FingerprintMode,
) -> (
    AgentTurnHistoryStore,
    AgentTurnHistoryKey,
    AgentTurnTicket,
    Fixture,
) {
    seeded_request(
        mode,
        serde_json::json!({"model":"test","input":[{"role":"user","content":"retained input"}]}),
    )
}

fn seeded_request(
    mode: &FingerprintMode,
    request: serde_json::Value,
) -> (
    AgentTurnHistoryStore,
    AgentTurnHistoryKey,
    AgentTurnTicket,
    Fixture,
) {
    let fixture = Fixture::new();
    let store = AgentTurnHistoryStore::new(5_000_000, Duration::from_secs(60));
    let scope = AgentTurnHistoryKey([7; 32]);
    let ir = adapters::decode_ingress_request(IngressProtocol::Responses, &request).unwrap();
    let analyzed = store
        .prepare_scoped_request_with_mode(&scope, &ir, &fixture.replay, None, mode)
        .unwrap();
    let begin = store
        .begin_with_admission(
            scope.clone(),
            PlanSnapshot {
                plan_id: "plan/test".into(),
                plan_revision: 1,
            },
            analyzed,
            TurnDecisionInputs {
                native_turn: None,
                history_continuity: crate::context_hold::HistoryContinuity::NoCheckpoint,
                reselect_on_user_message: true,
            },
            Instant::now(),
            || Some(()),
        )
        .unwrap()
        .unwrap()
        .0;
    let AgentTurnBegin::NewTurn { ticket, .. } = begin else {
        panic!("expected first turn")
    };
    let strategy = ComplexityV1::compile(Vec::<(String, String)>::new()).unwrap();
    let (decision, _) = ComplexityV1::decide(Some("test"), None, &strategy).unwrap();
    store.commit_decision(&ticket, decision).unwrap();
    (store, scope, ticket, fixture)
}

#[test]
fn local_equality_cannot_cross_the_owned_codec_boundary() {
    let (store, scope, _, _fixture) = seeded(&FingerprintMode::Local);
    assert!(store.capture_shared_scope(&scope, Instant::now()).is_err());
}

#[test]
fn scoped_roundtrip_preserves_business_identity_without_runtime_ownership() {
    let (store, scope, ticket, _fixture) = seeded(&FingerprintMode::shared(1, [17; 32]));
    store
        .finish_request(
            &ticket,
            "request-original".into(),
            AgentTurnStatus::Completed,
            vec![],
            true,
            Instant::now(),
        )
        .unwrap();
    let snapshot = store.capture_shared_scope(&scope, Instant::now()).unwrap();
    let bytes = snapshot.encode().unwrap();
    let text = std::str::from_utf8(&bytes).unwrap();
    for forbidden in [
        "last_access",
        "entry_token",
        "snapshot_pins",
        "pending_request",
        "pending_tool_handoff",
        "accounted_bytes",
        "\"boundary\"",
    ] {
        assert!(!text.contains(forbidden), "serialized {forbidden}");
    }
    let decoded = OwnedScopeSnapshot::decode(&bytes, &scope).unwrap();
    let original_id = decoded.branches[0].state.active.agent_turn_id.clone();
    let other = AgentTurnHistoryStore::new(5_000_000, Duration::from_secs(60));
    // Burn unrelated local ownership tokens: imported wire tokens must not be reused.
    other.inner.lock().next_token = 100;
    other
        .install_shared_scope(decoded, Duration::ZERO, Instant::now())
        .unwrap();
    let inner = other.inner.lock();
    let entry = inner.entries.get(&ticket.key).unwrap();
    assert_eq!(entry.active.agent_turn_id, original_id);
    assert_eq!(
        entry.active.last_request_id.as_deref(),
        Some("request-original")
    );
    assert_ne!(entry.entry_token, ticket.entry_token);
    assert_eq!(entry.snapshot_pins, 0);
    assert!(entry.pending_request.is_none());
    assert_eq!(
        entry.checkpoint.fingerprint_stamp,
        FingerprintMode::shared(1, [17; 32]).stamp()
    );
}

#[test]
fn unconfirmed_inflight_state_imports_as_gap_never_delivered() {
    let (store, scope, ticket, _fixture) = seeded(&FingerprintMode::shared(1, [17; 32]));
    let snapshot = store.capture_shared_scope(&scope, Instant::now()).unwrap();
    assert!(snapshot.branches[0].unconfirmed_request);
    let other = AgentTurnHistoryStore::new(5_000_000, Duration::from_secs(60));
    other
        .install_shared_scope(snapshot, Duration::ZERO, Instant::now())
        .unwrap();
    let inner = other.inner.lock();
    let entry = inner.entries.get(&ticket.key).unwrap();
    assert!(entry.history_partial && entry.active.capture_partial);
    assert!(!entry.delivery_confirmed);
    assert!(entry.response_boundary.is_none() && entry.tool_batch.is_none());
}

#[test]
fn ttl_elapsed_between_hosts_is_relative_and_never_resets_on_import() {
    let (store, scope, ticket, _fixture) = seeded(&FingerprintMode::shared(1, [17; 32]));
    store.abort(&ticket);
    let now = Instant::now();
    let snapshot = store.capture_shared_scope(&scope, now).unwrap();
    let remaining = snapshot.branches[0].idle_remaining_ms;
    let other = AgentTurnHistoryStore::new(5_000_000, Duration::from_secs(60));
    other
        .install_shared_scope(snapshot, Duration::from_secs(20), now)
        .unwrap();
    let again = other.capture_shared_scope(&scope, now).unwrap();
    assert!(again.branches[0].idle_remaining_ms <= remaining.saturating_sub(20_000));
    let expired = OwnedScopeSnapshot::decode(&again.encode().unwrap(), &scope).unwrap();
    let third = AgentTurnHistoryStore::new(5_000_000, Duration::from_secs(60));
    third
        .install_shared_scope(expired, Duration::from_secs(61), now)
        .unwrap();
    assert!(third.inner.lock().scope_entries(&scope).next().is_none());
}

#[test]
fn unsupported_or_cross_scope_state_is_not_initialized_over() {
    let (store, scope, ticket, _fixture) = seeded(&FingerprintMode::shared(1, [17; 32]));
    store.abort(&ticket);
    let bytes = store
        .capture_shared_scope(&scope, Instant::now())
        .unwrap()
        .encode()
        .unwrap();
    assert!(OwnedScopeSnapshot::decode(&bytes, &AgentTurnHistoryKey([9; 32])).is_err());
    let mut value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    value["branches"][0]["state"]["checkpoint"]["fingerprint_stamp"]["input_version"] = 99.into();
    assert!(OwnedScopeSnapshot::decode(&serde_json::to_vec(&value).unwrap(), &scope).is_err());
    assert!(store.inner.lock().entries.contains_key(&ticket.key));
}

#[test]
fn offline_mirror_requires_exact_response_not_contextual_projection() {
    use crate::server::core_runtime::model_ir::{ModelEvent, ModelStreamEventV1};
    let mode = FingerprintMode::shared(1, [17; 32]);
    let (store, scope, ticket, fixture) = seeded(&mode);
    store.accept_output(
        &ticket,
        &[ModelStreamEventV1::new(
            0,
            ModelEvent::TextDelta {
                index: 0,
                text: "accepted".into(),
            },
        )],
    );
    store
        .finish_request(
            &ticket,
            "delivered".into(),
            AgentTurnStatus::Completed,
            vec![],
            true,
            Instant::now(),
        )
        .unwrap();
    let ir = adapters::decode_ingress_request(
        IngressProtocol::Responses,
        &serde_json::json!({
            "model":"test", "input":[{"role":"user","content":"retained input"},
            {"role":"assistant","content":"accepted"},{"role":"user","content":"next"}]
        }),
    )
    .unwrap();
    let mut analyzed = store
        .prepare_scoped_request_with_mode(&scope, &ir, &fixture.replay, None, &mode)
        .unwrap();
    let inputs = TurnDecisionInputs {
        native_turn: None,
        history_continuity: crate::context_hold::HistoryContinuity::NoCheckpoint,
        reselect_on_user_message: true,
    };
    assert!(store.shared_continuity_proven(&scope, &analyzed, &inputs));
    // Contextual association remains useful online, but never attests an offline mirror.
    let mut projected = serde_json::to_value(analyzed.boundaries[0].1).unwrap();
    projected["contextual"] = true.into();
    analyzed.boundaries[0].1 = serde_json::from_value(projected).unwrap();
    assert!(!store.shared_continuity_proven(&scope, &analyzed, &inputs));
}

#[test]
fn shared_context_is_utf8_bounded_without_changing_local_capture_or_continuity() {
    use crate::server::core_runtime::model_ir::{ModelEvent, ModelStreamEventV1};
    let input = format!("{}PRIVATE_INPUT_TAIL", "界".repeat(2000));
    let output = format!("{}PRIVATE_OUTPUT_TAIL", "答".repeat(2000));
    let (store, scope, ticket, _fixture) = seeded_request(
        &FingerprintMode::shared(1, [17; 32]),
        serde_json::json!({"model":"test","instructions":"PRIVATE_SYSTEM_PROMPT",
            "tools":[{"type":"function","name":"private_tool","description":"PRIVATE_TOOL_SCHEMA","parameters":{"type":"object"}}],
            "input":[{"role":"user","content":input}]}),
    );
    store.accept_output(
        &ticket,
        &[ModelStreamEventV1::new(
            0,
            ModelEvent::TextDelta {
                index: 0,
                text: output.clone(),
            },
        )],
    );
    store
        .finish_request(
            &ticket,
            "original".into(),
            AgentTurnStatus::Completed,
            vec![],
            true,
            Instant::now(),
        )
        .unwrap();
    let snapshot = store.capture_shared_scope(&scope, Instant::now()).unwrap();
    let bytes = snapshot.encode().unwrap();
    let wire = std::str::from_utf8(&bytes).unwrap();
    for forbidden in [
        "PRIVATE_INPUT_TAIL",
        "PRIVATE_OUTPUT_TAIL",
        "PRIVATE_SYSTEM_PROMPT",
        "PRIVATE_TOOL_SCHEMA",
    ] {
        assert!(
            !wire.contains(forbidden),
            "shared state retained {forbidden}"
        );
    }
    assert!(wire.contains("shared_context_truncated"));
    let frozen = &snapshot.branches[0].state;
    assert!(frozen.history_partial && frozen.active.scope_partial);
    assert!(frozen.closed.back().unwrap().completed.history_partial);
    let inner = store.inner.lock();
    let local = &inner.entries[&ticket.key];
    let local_wire = &local.closed.back().unwrap().wire;
    assert_eq!(
        local_wire.user,
        vec![VisibleContentPart::Text { text: input }]
    );
    assert_eq!(
        local_wire.steps[0],
        vec![VisibleContentPart::Text { text: output }]
    );
    assert!(!local.history_partial && !local.active.scope_partial);
    assert!(local.response_boundary.is_some());
    assert_eq!(
        serde_json::to_value(frozen.response_boundary).unwrap(),
        serde_json::to_value(local.response_boundary).unwrap()
    );
    assert_eq!(frozen.checkpoint.digest, local.checkpoint.digest);
    drop(inner);
    let decoded = OwnedScopeSnapshot::decode(&bytes, &scope).unwrap();
    let other = AgentTurnHistoryStore::new(5_000_000, Duration::from_secs(60));
    other
        .install_shared_scope(decoded, Duration::ZERO, Instant::now())
        .unwrap();
}

#[test]
fn shared_context_total_bound_and_reader_rejects_oversized_projection() {
    let (store, scope, ticket, _fixture) = seeded(&FingerprintMode::shared(1, [17; 32]));
    {
        let mut inner = store.inner.lock();
        inner.entries.get_mut(&ticket.key).unwrap().active.user = (0..10)
            .map(|_| VisibleContentPart::Text {
                text: "x".repeat(MAX_VISIBLE_PART_BYTES),
            })
            .collect();
        let mut second = inner.entries[&ticket.key].clone();
        second.active.user = vec![VisibleContentPart::ToolActivity {
            tool: "t".repeat(40 * MAX_VISIBLE_PART_BYTES),
            status: crate::agent_turn_history::ToolStatus::Unknown,
        }];
        second.active.steps = vec![
            (0..10)
                .map(|_| VisibleContentPart::Text {
                    text: "y".repeat(MAX_VISIBLE_PART_BYTES),
                })
                .collect(),
        ];
        let second_key = AgentTurnHistoryKey([8; 32]);
        inner.entries.insert(second_key.clone(), second);
        inner.scopes.get_mut(&scope).unwrap().insert(second_key);
    }
    let snapshot = store.capture_shared_scope(&scope, Instant::now()).unwrap();
    let total = snapshot
        .branches
        .iter()
        .flat_map(|branch| {
            branch
                .state
                .active
                .user
                .iter()
                .chain(branch.state.active.steps.iter().flatten())
        })
        .map(|part| match part {
            VisibleContentPart::Text { text }
            | VisibleContentPart::ToolActivity { tool: text, .. } => text.len(),
            _ => 0,
        })
        .sum::<usize>();
    assert_eq!(total, MAX_VISIBLE_SCOPE_BYTES);
    let mut wire = serde_json::to_value(snapshot).unwrap();
    wire["branches"][0]["state"]["active"]["user"][0]["text"] =
        "x".repeat(MAX_VISIBLE_PART_BYTES + 1).into();
    assert!(OwnedScopeSnapshot::decode(&serde_json::to_vec(&wire).unwrap(), &scope).is_err());
}
