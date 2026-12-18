use super::*;
use crate::server::core_runtime::{adapters, profiles::ComplexityV1};
use crate::server::request_plan::IngressProtocol;

fn record() -> (Record, AgentTurnHistoryKey) {
    let (root, manager, replay) = crate::runtime_fingerprint::strong_tests::replay();
    let store = AgentTurnHistoryStore::new(5_000_000, Duration::from_secs(60));
    let scope = AgentTurnHistoryKey([17; 32]);
    let request = adapters::decode_ingress_request(
        IngressProtocol::Responses,
        &serde_json::json!({"model":"route","input":[{"role":"user","content":"original"}]}),
    )
    .unwrap();
    let analyzed = store
        .prepare_scoped_request_with_mode(
            &scope,
            &request,
            &replay,
            None,
            &FingerprintMode::shared(3, [19; 32]),
        )
        .unwrap();
    let input = TurnDecisionInputs {
        native_turn: None,
        history_continuity: crate::context_hold::HistoryContinuity::NoCheckpoint,
        reselect_on_user_message: true,
    };
    let begin = store
        .begin_with_admission(
            scope.clone(),
            PlanSnapshot {
                plan_id: "plan".into(),
                plan_revision: 1,
            },
            analyzed,
            input,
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
    let (decision, _) = ComplexityV1::decide(Some("original"), None, &strategy).unwrap();
    store.commit_decision(&ticket, decision).unwrap();
    let _ = store.bind_request(&ticket, "request");
    let source = store
        .capture_prepared_scope(&scope, &ticket, Instant::now())
        .unwrap();
    let record = Record {
        schema_version: "hiroute.gateway.agent-history-prepared/v1".into(),
        phase: "prepared".into(),
        identity: Identity {
            workspace_id: "workspace".into(),
            control_epoch: "control".into(),
            key_epoch: 3,
        },
        state_epoch: "0123456789abcdef0123456789abcdef".into(),
        base_revision: 0,
        op_id: "op".into(),
        request_id: "request".into(),
        agent_turn_id: ticket.agent_turn_id,
        branch_id: source.branch_id,
        owned_scope: source.snapshot,
        candidate: Candidate {
            response_boundary: None,
            tool_candidate: None,
        },
    };
    drop(replay);
    drop(manager);
    std::fs::remove_dir_all(root).unwrap();
    (record, scope)
}

#[test]
fn takeover_reader_rejects_other_scope_even_when_internal_scope_and_epoch_are_valid() {
    let (record, scope) = record();
    let version = IdentityKeyVersion::new("workspace", "control", 3);
    let matches = |scope: &AgentTurnHistoryKey| {
        record_matches(
            &record,
            scope,
            &version,
            &record.state_epoch,
            0,
            &record.branch_id,
            &record.request_id,
            &record.op_id,
        )
    };
    assert!(record.owned_scope.validate().is_ok());
    assert!(matches(&scope));
    assert!(!matches(&AgentTurnHistoryKey([18; 32])));
}

#[tokio::test]
async fn final_promotion_poll_timeout_preserves_validated_sample_only_under_live_request_scope() {
    let original = ExecutionScope::new(
        Instant::now() + Duration::from_secs(2),
        tokio_util::sync::CancellationToken::new(),
    );
    let window = Instant::now() + Duration::from_millis(10);
    let bounded = ExecutionScope::new(window, original.cancellation().child_token());
    // A valid first sample exists; the next actual bounded poll cannot complete.
    let sample = Read::Missing {
        now_ms: 42,
        gap: String::new(),
    };
    assert!(bounded.run(std::future::pending::<()>()).await.is_err());
    let timeout = RedisError {
        code: RedisErrorCode::Timeout,
        outcome: RedisOutcome::Unknown,
    };
    assert!(observation_exhausted(&timeout, &original, window));
    let retained = last_observed_main(timeout, &original, window, Some(sample));
    assert!(matches!(retained, Ok(Read::Missing { now_ms: 42, .. })));
    original.cancellation().cancel();
    assert!(!observation_exhausted(&timeout, &original, window));
    let expired = ExecutionScope::new(Instant::now(), tokio_util::sync::CancellationToken::new());
    assert!(!observation_exhausted(&timeout, &expired, window));
    for code in [
        RedisErrorCode::PermissionDenied,
        RedisErrorCode::Authentication,
        RedisErrorCode::Unavailable,
    ] {
        assert!(!observation_exhausted(
            &RedisError {
                code,
                outcome: RedisOutcome::NotExecuted
            },
            &expired,
            window
        ));
    }
}

#[test]
fn missing_records_distinguish_first_user_root_from_full_history_or_tool_continuation() {
    for (input, prior) in [
        (
            serde_json::json!([{"role":"user","content":"first"}]),
            false,
        ),
        (
            serde_json::json!([{"role":"user","content":"old"},{"role":"assistant","content":"unverified"},{"role":"user","content":"next"}]),
            true,
        ),
        (
            serde_json::json!([{"type":"function_call_output","call_id":"unknown-call","output":"result"}]),
            true,
        ),
    ] {
        let request = adapters::decode_ingress_request(
            IngressProtocol::Responses,
            &serde_json::json!({"model":"route","input":input}),
        )
        .unwrap();
        assert_eq!(has_prior_input(&request), prior);
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a running owned TLS Redis fixture; does not establish provider replay or real-client takeover"]
async fn real_takeover_read_observes_delayed_promotion_and_rejects_deletion_barrier() {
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
    let base = format!("{}session:t32-read-{}", client.prefix(), nonce().unwrap());
    let keys =
        ["main", "index", "barrier", "gap", "prepared"].map(|suffix| format!("{base}:{suffix}"));
    let scope = ExecutionScope::new(
        Instant::now() + Duration::from_secs(5),
        tokio_util::sync::CancellationToken::new(),
    );
    let admin = RedisScript::new(
        "if ARGV[2]=='clear' then return redis.call('UNLINK',unpack(KEYS)) end;local t=redis.call('TIME');return string.format('%.0f',tonumber(t[1])*1000+math.floor(tonumber(t[2])/1000))",
    );
    client
        .eval(&admin, &keys, &[b"clear".to_vec()], "test", &scope)
        .await
        .unwrap();
    let now = client
        .eval(&admin, &keys, &[], "test", &scope)
        .await
        .unwrap();
    let now = bytes(&now).unwrap().parse::<u64>().unwrap();
    let payload = "{\"phase\":\"prepared\"}";
    let args = [
        "workspace".to_owned(),
        "control".into(),
        "3".into(),
        "0123456789abcdef0123456789abcdef".into(),
        "0".into(),
        "branch".into(),
        "request".into(),
        payload.into(),
        digest(payload.as_bytes()),
        "60000".into(),
        (now + 5000).to_string(),
        String::new(),
    ]
    .map(String::into_bytes);
    client
        .eval(
            &RedisScript::new(include_str!("prepared.lua")),
            &keys,
            &args,
            "prepared-op",
            &scope,
        )
        .await
        .unwrap();
    let reader = RedisScript::new(include_str!("takeover.lua"));
    let identity = [b"workspace".to_vec(), b"control".to_vec(), b"3".to_vec()];
    let phase = |value: RedisValue| {
        let RedisValue::Array(bundle) = value else {
            panic!("bundle")
        };
        let RedisValue::Array(candidate) = &bundle[2] else {
            panic!("candidate")
        };
        bytes(&candidate[3]).unwrap().to_owned()
    };
    assert_eq!(
        phase(
            client
                .eval(&reader, &keys, &identity, "read", &scope)
                .await
                .unwrap()
        ),
        "prepared"
    );
    let actor = client.clone();
    let actor_keys = keys.clone();
    let source = args.clone();
    let promotion = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(10)).await;
        let mut args = source[..7].to_vec();
        args.extend([
            b"prepared-op".to_vec(),
            source[8].clone(),
            Vec::new(),
            b"http2_end_stream".to_vec(),
        ]);
        actor
            .eval(
                &RedisScript::new(include_str!("delivery.lua")),
                &actor_keys,
                &args,
                "delivered:prepared-op",
                &ExecutionScope::new(
                    Instant::now() + Duration::from_secs(1),
                    tokio_util::sync::CancellationToken::new(),
                ),
            )
            .await
            .unwrap()
    });
    let deadline = Instant::now() + Duration::from_millis(50);
    let mut delivered = false;
    while Instant::now() < deadline {
        if phase(
            client
                .eval(&reader, &keys, &identity, "read", &scope)
                .await
                .unwrap(),
        ) == "delivered"
        {
            delivered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    promotion.await.unwrap();
    assert!(delivered, "promotion visible inside observation window");
    client
        .set(&keys[2], b"barrier", Duration::from_secs(60), &scope)
        .await
        .unwrap();
    let RedisValue::Array(bundle) = client
        .eval(&reader, &keys, &identity, "read", &scope)
        .await
        .unwrap()
    else {
        panic!("bundle")
    };
    let RedisValue::Array(main) = &bundle[1] else {
        panic!("main")
    };
    assert_eq!(bytes(&main[0]), Some("deleted"));
    client
        .eval(&admin, &keys, &[b"clear".to_vec()], "test", &scope)
        .await
        .unwrap();
}

#[test]
fn candidate_age_covers_a_submitted_write_executed_after_the_foreground_timeout() {
    assert_eq!(CAPTURE_AGE_MARGIN, WRITE_WINDOW);
    let snapshot_idle = Duration::from_secs(60);
    let late_execution = Duration::from_millis(4900);
    let since_write = Duration::from_millis(20);
    let imported = snapshot_idle.saturating_sub(since_write.saturating_add(CAPTURE_AGE_MARGIN));
    assert!(
        imported <= snapshot_idle.saturating_sub(late_execution.saturating_add(since_write)),
        "late submitted execution must not extend the snapshot's original idle deadline"
    );
}

#[test]
fn rejected_newer_sidecar_cannot_leave_the_older_main_available_for_reuse() {
    let (saved, scope) = record();
    let main = Read::Loaded {
        epoch: saved.state_epoch.clone(),
        revision: 1,
        payload: saved.owned_scope.encode().unwrap(),
        hash: "unused-in-this-admission-check".into(),
        now_ms: 100,
        captured_ms: 90,
        ttl_ms: 1000,
        gap: String::new(),
    };
    assert!(saved.owned_scope.matches_epoch(3));
    assert_eq!(saved.owned_scope.scope, scope);
    assert!(
        matches!(without_candidate(main, false), Read::Rejected),
        "a rejected latest candidate must detach, not mark an older associated main merely partial"
    );
    let (record, _) = record();
    let main = Read::Loaded {
        epoch: record.state_epoch,
        revision: 1,
        payload: record.owned_scope.encode().unwrap(),
        hash: "unused-in-this-admission-check".into(),
        now_ms: 100,
        captured_ms: 90,
        ttl_ms: 1000,
        gap: String::new(),
    };
    assert!(
        matches!(
            without_candidate(main, true),
            Read::Loaded { revision: 1, .. }
        ),
        "positively missing sidecar retains the established main read path"
    );
}

#[test]
fn missing_single_input_is_a_gap_when_origin_unverified_but_verified_first_root_stays_normal() {
    let (root, manager, replay) = crate::runtime_fingerprint::strong_tests::replay();
    let request = adapters::decode_ingress_request(
        IngressProtocol::Responses,
        &serde_json::json!({"model":"route","input":[{"role":"user","content":"ordinary input"}]}),
    )
    .unwrap();
    for (revision, unverified, partial) in [(0, true, true), (0, false, false), (1, true, false)] {
        let store = AgentTurnHistoryStore::new(5_000_000, Duration::from_secs(60));
        let scope = AgentTurnHistoryKey([29; 32]);
        let mut analyzed = store
            .prepare_scoped_request_with_mode(
                &scope,
                &request,
                &replay,
                None,
                &FingerprintMode::shared(3, [19; 32]),
            )
            .unwrap();
        assert!(!has_prior_input(&request));
        assert!(!analyzed.prior_history_missing);
        // Match the real caller: origin selection follows prepare_takeover_input.
        if unverified {
            analyzed.mark_user_origin_unverified();
        }
        disclose_unverified_missing_state(&store, &scope, revision, &mut analyzed);
        assert_eq!(analyzed.prior_history_missing, partial);
        let input = TurnDecisionInputs {
            native_turn: None,
            history_continuity: crate::context_hold::HistoryContinuity::NoCheckpoint,
            reselect_on_user_message: true,
        };
        let begin = store
            .begin_with_admission(
                scope,
                PlanSnapshot {
                    plan_id: "plan".into(),
                    plan_revision: 1,
                },
                analyzed,
                input,
                Instant::now(),
                || Some(()),
            )
            .unwrap()
            .unwrap()
            .0;
        let AgentTurnBegin::NewTurn {
            ticket,
            history,
            inherited_decision,
            ..
        } = begin
        else {
            panic!("a missing predecessor must remain a new decision");
        };
        assert_eq!(history.history_partial, partial);
        assert!(history.previous_decision.is_none() && history.visible_conversation.is_empty());
        assert!(
            inherited_decision.is_none(),
            "uncertain history cannot invent inheritance"
        );
        store.abort(&ticket);
    }
    drop(replay);
    drop(manager);
    std::fs::remove_dir_all(root).unwrap();
}
