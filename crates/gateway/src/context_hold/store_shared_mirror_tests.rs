use super::*;

#[test]
fn shared_mirror_recovers_only_current_authorized_preference_and_remaining_ttl() {
    let ttl = Duration::from_secs(60);
    let source = ContextHoldStore::new(DEFAULT_MAX_MEMORY_BYTES, ttl);
    let target = ContextHoldStore::new(DEFAULT_MAX_MEMORY_BYTES, ttl);
    let now = Instant::now();
    let ticket = begin(&source, 1, 1, &[1], now).unwrap();
    let selected = preference("private-candidate");
    assert_eq!(
        source.complete(&ticket, selected.clone(), now),
        HoldCompleteOutcome::Applied
    );
    let (_, value, remaining) = source
        .export_shared(&key(1), now + Duration::from_secs(20))
        .unwrap();
    assert_eq!(remaining, Duration::from_secs(40));
    let serialized = serde_json::to_string(&value).unwrap();
    assert!(!serialized.contains("private-candidate"));
    assert!(!serialized.contains("instruction-1"));
    assert!(!serialized.contains("message-1"));
    let value = serde_json::from_str(&serialized).unwrap();
    let imported_at = now + Duration::from_secs(100);
    assert!(target.import_shared(
        key(1),
        None,
        value,
        remaining,
        std::slice::from_ref(&selected),
        imported_at
    ));
    let (_, _, imported_ttl) = target.export_shared(&key(1), imported_at).unwrap();
    assert_eq!(imported_ttl, remaining);
    assert!(
        target
            .export_shared(&key(1), imported_at + remaining)
            .is_none()
    );

    let (_, value, remaining) = source.export_shared(&key(1), now).unwrap();
    assert!(target.import_shared(key(1), None, value, remaining, &[], imported_at));
    let next = begin(&target, 1, 1, &[1, 2], imported_at).unwrap();
    assert!(next.hint.is_none());
    assert!(next.previous_success.is_none());
}

#[test]
fn shared_mirror_load_and_invalidation_cannot_replace_newer_local_checkpoint() {
    let source = ContextHoldStore::default();
    let target = ContextHoldStore::default();
    let now = Instant::now();
    let ticket = begin(&source, 1, 1, &[1], now).unwrap();
    source.complete(&ticket, preference("a"), now);
    let (_, value, remaining) = source.export_shared(&key(1), now).unwrap();
    let expected = target.mirror_token(&key(1), now);
    begin(&target, 1, 1, &[1, 2], now).unwrap();
    assert!(!target.import_shared(
        key(1),
        expected,
        value.clone(),
        remaining,
        &[preference("a")],
        now
    ));
    assert!(!target.invalidate_shared(&key(1), expected));
    let current = target.mirror_token(&key(1), now);
    assert!(target.invalidate_shared(&key(1), current));
    assert!(target.import_shared(key(1), None, value, remaining, &[preference("a")], now));
    let recovered = begin(&target, 1, 1, &[1, 2], now).unwrap();
    assert_eq!(recovered.hint, Some(preference("a")));
}

#[test]
fn shared_mirror_uses_existing_budget_and_rejects_expired_data() {
    let source = ContextHoldStore::default();
    let target = ContextHoldStore::new(store_fixed_bytes(), DEFAULT_IDLE_TTL);
    let now = Instant::now();
    begin(&source, 1, 1, &[1], now).unwrap();
    let (_, value, remaining) = source.export_shared(&key(1), now).unwrap();
    assert!(!target.import_shared(key(1), None, value.clone(), remaining, &[], now));
    assert_eq!(target.entry_count(), 0);
    assert!(target.accounted_bytes() <= store_fixed_bytes());
    let target = ContextHoldStore::default();
    assert!(!target.import_shared(key(1), None, value, Duration::ZERO, &[], now));
    assert_eq!(target.entry_count(), 0);
}

#[test]
fn degraded_mirror_requires_proven_immediate_predecessor_beyond_common_prefix() {
    let store = ContextHoldStore::default();
    let now = Instant::now();
    begin(&store, 1, 1, &[1], now).unwrap();
    let token = store.mirror_token(&key(1), now).unwrap();
    assert!(store.mark_shared_synced(&key(1), token, shared_version(1), DEFAULT_IDLE_TTL, now));
    let request = history_request(1, &[1, 2, 3]);
    let history = super::super::super::visible_history(&request, &HISTORY_KEY).unwrap();
    let prepared = store.prepare(key(1), &history, now).unwrap();
    assert!(prepared.mirror_continuity_proven(Some(1), now));
    assert!(!prepared.mirror_continuity_proven(None, now));
    assert!(!prepared.mirror_continuity_proven(Some(2), now));
    let request = history_request(2, &[1, 2, 3]);
    let history = super::super::super::visible_history(&request, &HISTORY_KEY).unwrap();
    let prepared = store.prepare(key(1), &history, now).unwrap();
    assert!(!prepared.mirror_continuity_proven(Some(1), now));
    let request = history_request(1, &[9, 2, 3]);
    let history = super::super::super::visible_history(&request, &HISTORY_KEY).unwrap();
    let prepared = store.prepare(key(1), &history, now).unwrap();
    assert!(!prepared.mirror_continuity_proven(Some(1), now));
}

fn shared_version(revision: u64) -> crate::context_hold::shared::SharedHoldVersion {
    crate::context_hold::shared::SharedHoldVersion {
        state_epoch: "a".repeat(64),
        branch_id: "b".repeat(64),
        revision,
        deletion_generation: "0".into(),
    }
}

#[test]
fn shared_sync_acknowledgment_and_export_are_pinned_to_exact_ticket() {
    let store = ContextHoldStore::default();
    let now = Instant::now();
    let first = begin(&store, 1, 1, &[1], now).unwrap();
    let (token, _, ttl) = store.export_shared_for_ticket(&first, false, now).unwrap();
    assert!(store.mark_shared_synced(&key(1), token, shared_version(1), ttl, now));
    assert!(!store.shared_mirror_state(&key(1), now).unwrap().2);
    assert_eq!(
        store.complete(&first, preference("a"), now),
        HoldCompleteOutcome::Applied
    );
    assert!(store.export_shared_for_ticket(&first, false, now).is_none());
    assert!(store.export_shared_for_ticket(&first, true, now).is_some());
    assert!(store.shared_mirror_state(&key(1), now).unwrap().2);
    assert!(!store.mark_shared_synced(&key(1), token, shared_version(2), ttl, now));
    begin(&store, 1, 1, &[1, 2], now).unwrap();
    assert!(store.export_shared_for_ticket(&first, true, now).is_none());
}

#[test]
fn degraded_local_progress_never_extends_original_shared_trust_deadline() {
    let store = ContextHoldStore::default();
    let now = Instant::now();
    let first = begin(&store, 1, 1, &[1], now).unwrap();
    let token = store.mirror_token(&key(1), now).unwrap();
    assert!(store.mark_shared_synced(
        &key(1),
        token,
        shared_version(1),
        Duration::from_secs(10),
        now
    ));
    store.complete(&first, preference("a"), now);
    let later = now + Duration::from_secs(9);
    begin(&store, 1, 1, &[1, 2], later).unwrap();
    let request = history_request(1, &[1, 2, 3]);
    let history = super::super::super::visible_history(&request, &HISTORY_KEY).unwrap();
    let prepared = store.prepare(key(1), &history, later).unwrap();
    assert!(prepared.mirror_continuity_proven(Some(2), later));
    assert!(!prepared.mirror_continuity_proven(Some(2), now + Duration::from_secs(10)));
}

#[test]
fn previous_generation_value_only_supplies_a_verified_current_candidate_preference() {
    let store = ContextHoldStore::default();
    let now = Instant::now();
    let ticket = begin(&store, 1, 1, &[1], now).unwrap();
    let selected = preference("a");
    store.complete(&ticket, selected.clone(), now);
    let (_, value, _) = store.export_shared(&key(1), now).unwrap();
    let request = history_request(1, &[1, 2]);
    let evidence = super::super::super::visible_history(&request, &HISTORY_KEY).unwrap();
    assert_eq!(
        value.previous_preference(&evidence, std::slice::from_ref(&selected)),
        Some(selected)
    );
    assert!(
        value
            .previous_preference(&evidence, &[preference("b")])
            .is_none()
    );
    let request = history_request(2, &[1, 2]);
    let evidence = super::super::super::visible_history(&request, &HISTORY_KEY).unwrap();
    assert!(
        value
            .previous_preference(&evidence, &[preference("a")])
            .is_none()
    );
    let request = history_request(1, &[9, 2]);
    let evidence = super::super::super::visible_history(&request, &HISTORY_KEY).unwrap();
    assert!(
        value
            .previous_preference(&evidence, &[preference("a")])
            .is_none()
    );
}

#[test]
fn response_proof_update_invalidates_an_older_shared_write_acknowledgment() {
    use crate::agent_turn_history::boundary::BoundaryCapture;
    use crate::runtime_fingerprint::FingerprintMode;
    use crate::server::core_runtime::model_ir::ModelEvent;

    let store = ContextHoldStore::default();
    let now = Instant::now();
    let ticket = begin(&store, 1, 1, &[1], now).unwrap();
    assert_eq!(
        store.complete(&ticket, preference("a"), now),
        HoldCompleteOutcome::Applied
    );
    let (old_token, _, ttl) = store.export_shared_for_ticket(&ticket, true, now).unwrap();
    let mut capture = BoundaryCapture::with_mode(&FingerprintMode::shared(1, [9; 32]));
    capture.accept(&ModelEvent::TextDelta {
        index: 0,
        text: "accepted answer".into(),
    });
    assert!(store.record_delivered_response(&ticket, capture.evidence().unwrap(), now));
    assert!(!store.mark_shared_synced(&key(1), old_token, shared_version(1), ttl, now));
    assert!(!store.invalidate_shared(&key(1), Some(old_token)));
    let (current_token, value, ttl) = store.export_shared_for_ticket(&ticket, true, now).unwrap();
    assert!(serde_json::to_vec(&value).is_ok());
    assert!(store.mark_shared_synced(&key(1), current_token, shared_version(2), ttl, now));
}

#[test]
fn ordered_mirror_requires_the_exact_immediate_delivered_response() {
    use crate::agent_turn_history::boundary::BoundaryCapture;
    use crate::runtime_fingerprint::FingerprintMode;
    use crate::server::core_runtime::model_ir::ModelEvent;

    let store = ContextHoldStore::default();
    let now = Instant::now();
    let mode = FingerprintMode::shared(1, HISTORY_KEY);
    let request = history_request(1, &[1]);
    let evidence =
        crate::context_hold::visible_history_with_mode(&request, &HISTORY_KEY, None, &mode)
            .unwrap();
    let ticket = store.begin(key(1), &evidence, now).unwrap();
    store.complete(&ticket, preference("a"), now);
    let token = store.mirror_token(&key(1), now).unwrap();
    assert!(store.mark_shared_synced(&key(1), token, shared_version(1), DEFAULT_IDLE_TTL, now));
    let mut capture = BoundaryCapture::with_mode(&mode);
    capture.accept(&ModelEvent::TextDelta {
        index: 0,
        text: "delivered answer".into(),
    });
    assert!(store.record_delivered_response(&ticket, capture.evidence().unwrap(), now));

    for (answer, extra_turn, expected) in [
        ("delivered answer", false, true),
        ("changed answer", false, false),
        ("delivered answer", true, false),
    ] {
        let mut next = history_request(1, &[1, 2, 3]);
        next.messages[1].role = MessageRole::Assistant;
        next.messages[1].content = vec![ContentPart::Text {
            text: answer.into(),
        }];
        if extra_turn {
            let mut assistant = next.messages[1].clone();
            assistant.content = vec![ContentPart::Text {
                text: "newer answer".into(),
            }];
            next.messages.push(assistant);
            next.messages
                .push(history_request(1, &[4]).messages.remove(0));
        }
        let history =
            crate::context_hold::visible_history_with_mode(&next, &HISTORY_KEY, None, &mode)
                .unwrap();
        let prepared = store.prepare(key(1), &history, now).unwrap();
        // Inline requests need no Replay reads, but use the production Replay owner.
        let root =
            std::env::temp_dir().join(format!("hiroute-ordered-proof-{}", std::process::id()));
        let manager = crate::replay::ReplayManager::open(crate::replay::ReplayConfig {
            root: root.clone(),
            ..crate::replay::ReplayConfig::production_default()
        })
        .unwrap();
        let budget =
            hiroute_gateway_core::runtime::body::BudgetTree::new(4 * 1024 * 1024, 4 * 1024 * 1024)
                .unwrap()
                .stream(4 * 1024 * 1024)
                .unwrap();
        let replay = manager.begin_request(budget).unwrap();
        assert_eq!(
            prepared.ordered_mirror_continuity_proven(&next, &replay, &mode, now),
            expected
        );
        let _ = std::fs::remove_dir_all(root);
    }
}

#[test]
fn shared_payload_fingerprint_stamp_is_measured_and_bound_to_identity_epoch() {
    use crate::runtime_fingerprint::FingerprintMode;

    let store = ContextHoldStore::default();
    let now = Instant::now();
    begin(&store, 1, 1, &[1], now).unwrap();
    let (_, local, _) = store.export_shared(&key(1), now).unwrap();
    assert!(!local.valid_for_epoch(7));
    assert!(serde_json::to_value(&local).unwrap()["fingerprint_stamp"].is_null());

    let request = history_request(1, &[1]);
    let mode = FingerprintMode::shared(7, HISTORY_KEY);
    let evidence =
        crate::context_hold::visible_history_with_mode(&request, &HISTORY_KEY, None, &mode)
            .unwrap();
    store.begin(key(2), &evidence, now).unwrap();
    let (_, shared, ttl) = store.export_shared(&key(2), now).unwrap();
    assert!(shared.valid_for_epoch(7));
    assert!(!shared.valid_for_epoch(8));
    let encoded = serde_json::to_value(&shared).unwrap();
    assert_eq!(encoded["fingerprint_stamp"]["algorithm"], "hmac-sha256");
    assert_eq!(encoded["fingerprint_stamp"]["input_version"], 1);
    assert_eq!(encoded["fingerprint_stamp"]["key_epoch"], 7);
    let target = ContextHoldStore::default();
    assert!(target.import_shared(key(2), None, shared, ttl, &[], now));
    assert!(
        target
            .export_shared(&key(2), now)
            .unwrap()
            .1
            .valid_for_epoch(7)
    );
    let mut unsupported = encoded;
    unsupported["fingerprint_stamp"]["input_version"] = serde_json::json!(99);
    let unsupported: super::super::SharedHoldValue = serde_json::from_value(unsupported).unwrap();
    assert!(!unsupported.valid_for_epoch(7));
}
