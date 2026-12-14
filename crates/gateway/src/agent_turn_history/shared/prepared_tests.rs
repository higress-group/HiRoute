use super::*;
use crate::runtime_fingerprint::FingerprintMode;
use crate::server::core_runtime::model_ir::{ModelEvent, ModelStreamEventV1};

#[test]
fn pending_events_complete_only_the_cloned_candidate_boundary() {
    let mode = FingerprintMode::shared(3, [19; 32]);
    let mut prefix = crate::agent_turn_history::boundary::BoundaryCapture::with_mode(&mode);
    prefix.accept(&ModelEvent::TextDelta {
        index: 0,
        text: "accepted prefix".into(),
    });
    let original = serde_json::to_vec(&prefix.evidence()).unwrap();
    let pending = [ModelStreamEventV1::new(
        1,
        ModelEvent::TextDelta {
            index: 0,
            text: " pending tail".into(),
        },
    )];
    let candidate = freeze_candidate(Some(prefix.clone()), None, &pending).unwrap();
    assert_ne!(
        serde_json::to_vec(&candidate.response_boundary).unwrap(),
        original
    );
    assert_eq!(serde_json::to_vec(&prefix.evidence()).unwrap(), original);
    let mut expected = prefix;
    expected.accept(&pending[0].event);
    assert_eq!(
        serde_json::to_vec(&candidate.response_boundary).unwrap(),
        serde_json::to_vec(&expected.evidence()).unwrap()
    );
}

#[test]
fn prepared_tool_candidate_never_confirms_the_local_handoff() {
    use hiroute_gateway_core::runtime::body::{BudgetTree, MemoryRole};
    let mode = FingerprintMode::shared(3, [19; 32]);
    let batch = crate::agent_turn_history::DeliveredToolBatch::from_completed_output_with_mode(
        &[serde_json::json!({"type":"function_call","call_id":"original-call","name":"lookup","arguments":"{}","status":"completed"})],
        |_| true,
        &mode,
    ).unwrap();
    let budget = BudgetTree::new(1_000_000, 1_000_000)
        .unwrap()
        .stream(1_000_000)
        .unwrap();
    let reservation = budget.reserve(MemoryRole::SemanticState, 20_000).unwrap();
    let handoff = ToolDeliveryHandoff::default();
    handoff.prepare((Arc::new(batch), reservation));
    let candidate = freeze_candidate(None, Some(&handoff), &[]).unwrap();
    assert!(candidate.tool_candidate.is_some());
    assert!(handoff.delivered_batch().is_none());
    assert!(
        !serde_json::to_string(&candidate)
            .unwrap()
            .contains("delivered")
    );
}

#[test]
fn pending_scope_snapshot_preserves_original_ids_without_publishing_candidate() {
    use crate::server::core_runtime::{adapters, profiles::ComplexityV1};
    use crate::server::request_plan::IngressProtocol;
    let (root, manager, replay) = crate::runtime_fingerprint::strong_tests::replay();
    let store = AgentTurnHistoryStore::new(5_000_000, Duration::from_secs(60));
    let scope = AgentTurnHistoryKey([31; 32]);
    let ir = adapters::decode_ingress_request(
        IngressProtocol::Responses,
        &serde_json::json!({"model":"route","input":[{"role":"user","content":"input"}]}),
    )
    .unwrap();
    let analyzed = store
        .prepare_scoped_request_with_mode(
            &scope,
            &ir,
            &replay,
            None,
            &FingerprintMode::shared(3, [19; 32]),
        )
        .unwrap();
    let begin = store
        .begin_with_admission(
            scope.clone(),
            PlanSnapshot {
                plan_id: "original-plan".into(),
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
        panic!("first turn")
    };
    let strategy = ComplexityV1::compile(Vec::<(String, String)>::new()).unwrap();
    let (decision, _) = ComplexityV1::decide(Some("input"), None, &strategy).unwrap();
    store.commit_decision(&ticket, decision).unwrap();
    let source = store
        .capture_prepared_scope(&scope, &ticket, Instant::now())
        .unwrap();
    let events = [ModelStreamEventV1::new(
        1,
        ModelEvent::TextDelta {
            index: 0,
            text: "not-yet-delivered".into(),
        },
    )];
    let candidate = freeze_candidate(source.boundary, source.handoff.as_deref(), &events).unwrap();
    assert!(candidate.response_boundary.is_some());
    let bytes = source.snapshot.encode().unwrap();
    let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        value["branches"][0]["state"]["active"]["agent_turn_id"],
        ticket.agent_turn_id
    );
    assert_eq!(value["branches"][0]["unconfirmed_request"], true);
    assert_eq!(value["branches"][0]["state"]["delivery_confirmed"], false);
    assert!(value["branches"][0]["state"]["response_boundary"].is_null());
    let inner = store.inner.lock();
    let entry = inner.entries.get(&ticket.key).unwrap();
    assert!(entry.pending_request.is_some());
    assert!(!entry.delivery_confirmed);
    assert!(entry.active.boundary.evidence().is_none());
    assert!(entry.active.steps.is_empty());
    drop(inner);
    let mut stale = ticket.clone();
    stale.request_token += 1;
    assert!(
        store
            .capture_prepared_scope(&scope, &stale, Instant::now())
            .is_err()
    );
    store.abort(&ticket);
    drop(replay);
    drop(manager);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a running owned TLS Redis fixture manifest"]
async fn real_prepared_sibling_is_indexed_immutable_and_never_advances_main_state() {
    let manifest: serde_json::Value = serde_json::from_slice(
        &std::fs::read(std::env::var_os("HIROUTE_REDIS_FIXTURE_MANIFEST").unwrap()).unwrap(),
    )
    .unwrap();
    let user = &manifest["users"]["gateway"];
    let mut config = crate::shared_redis::RedisConfig::new(
        manifest["url"].as_str().unwrap().into(),
        user["username"].as_str().unwrap().into(),
        user["password_file"].as_str().unwrap().into(),
        manifest["tls"]["ca_file"].as_str().unwrap().into(),
        manifest["prefix"].as_str().unwrap().into(),
    );
    config.operation_timeout = Duration::from_secs(2);
    let client = SharedRedis::new(config).unwrap();
    let base = format!(
        "{}session:t30-prepared-{}",
        client.prefix(),
        std::process::id()
    );
    let keys =
        ["state", "index", "barrier", "gap", "prepared"].map(|suffix| format!("{base}:{suffix}"));
    let scope = ExecutionScope::new(
        Instant::now() + Duration::from_secs(10),
        tokio_util::sync::CancellationToken::new(),
    );
    let admin = RedisScript::new(
        "if ARGV[2]=='clear' then return redis.call('UNLINK',unpack(KEYS)) end;local t=redis.call('TIME');return {tostring(tonumber(t[1])*1000+math.floor(tonumber(t[2])/1000)),tostring(redis.call('SISMEMBER',KEYS[2],KEYS[5])),tostring(redis.call('PTTL',KEYS[5]))}",
    );
    client
        .eval(&admin, &keys, &[b"clear".to_vec()], "test", &scope)
        .await
        .unwrap();
    let RedisValue::Array(clock) = client
        .eval(&admin, &keys, &[], "test", &scope)
        .await
        .unwrap()
    else {
        panic!("clock")
    };
    let now = bytes(&clock[0]).unwrap().parse::<u64>().unwrap();
    let payload =
        br#"{"schema_version":"hiroute.gateway.agent-history-prepared/v1","phase":"prepared"}"#;
    let args = [
        "workspace".to_owned(),
        "control".into(),
        "3".into(),
        "0123456789abcdef0123456789abcdef".into(),
        "0".into(),
        "original-branch".into(),
        "original-request".into(),
        std::str::from_utf8(payload).unwrap().into(),
        digest(payload),
        "60000".into(),
        (now + 5000).to_string(),
        String::new(),
    ]
    .map(String::into_bytes);
    let script = RedisScript::new(include_str!("prepared.lua"));
    let result = client
        .eval(&script, &keys, &args, "original-operation", &scope)
        .await
        .unwrap();
    assert!(matches!(&result,RedisValue::Array(v) if bytes(&v[0])==Some("prepared")));
    assert!(client.get(&keys[0], &scope).await.unwrap().is_none());
    let before = client.get(&keys[4], &scope).await.unwrap().unwrap();
    let record: serde_json::Value = serde_json::from_slice(&before).unwrap();
    assert_eq!(record["phase"], "prepared");
    assert_eq!(record["request_id"], "original-request");
    let repeat = client
        .eval(&script, &keys, &args, "original-operation", &scope)
        .await
        .unwrap();
    assert_eq!(repeat, result);
    assert_eq!(client.get(&keys[4], &scope).await.unwrap().unwrap(), before);
    let mut changed = args.clone();
    changed[5] = b"other-branch".to_vec();
    let conflict = client
        .eval(&script, &keys, &changed, "original-operation", &scope)
        .await
        .unwrap();
    assert!(matches!(conflict,RedisValue::Array(v) if bytes(&v[0])==Some("op_conflict")));
    let conflict = client
        .eval(&script, &keys, &args, "different-operation", &scope)
        .await
        .unwrap();
    assert!(matches!(conflict,RedisValue::Array(v) if bytes(&v[0])==Some("conflict")));
    let RedisValue::Array(clock) = client
        .eval(&admin, &keys, &[], "test", &scope)
        .await
        .unwrap()
    else {
        panic!("clock")
    };
    assert_eq!(bytes(&clock[1]), Some("1"));
    client
        .set(&keys[2], b"deleted", Duration::from_secs(60), &scope)
        .await
        .unwrap();
    let deleted = client
        .eval(&script, &keys, &args, "original-operation", &scope)
        .await
        .unwrap();
    assert!(matches!(deleted,RedisValue::Array(v) if bytes(&v[0])==Some("deleted")));
    client
        .eval(&admin, &keys, &[b"clear".to_vec()], "test", &scope)
        .await
        .unwrap();
}
