use super::*;
use crate::shared_redis::RedisConfig;

fn store() -> RedisRuntimeStateStore {
    RedisRuntimeStateStore::new(
        SharedRedis::new(RedisConfig::new(
            "rediss://localhost:16379".into(),
            "gateway".into(),
            "/unused/password".into(),
            "/unused/ca".into(),
            "test:".into(),
        ))
        .unwrap(),
    )
}

#[test]
fn namespace_cache_retires_the_least_recently_used_epoch_without_reusing_generations() {
    let store = store();
    let key = RuntimeStateKey::binding("model");
    let oldest = store.store("oldest").unwrap();
    let stale = oldest.local_read(&key).unwrap();
    let retained = store.store("retained").unwrap();
    for index in 0..MAX_NAMESPACES - 2 {
        store.store(&format!("epoch-{index}")).unwrap();
    }
    assert!(Arc::ptr_eq(&retained, &store.store("retained").unwrap()));

    store.store("newest").unwrap();
    assert_eq!(store.namespaces.lock().len(), MAX_NAMESPACES);
    assert!(oldest.local.lock().retired);
    assert!(!retained.local.lock().retired);
    let reopened = store.store("oldest").unwrap();
    assert!(!Arc::ptr_eq(&oldest, &reopened));
    assert_eq!(oldest.redis_keys(&key), reopened.redis_keys(&key));
    assert!(reopened.local_read(&key).unwrap().generation > stale.generation);
}

#[test]
fn local_entry_cache_evicts_oldest_and_preserves_its_active_probe_fence() {
    let store = store().store("workspace/epoch").unwrap();
    let oldest = RuntimeStateKey::binding("oldest");
    let mut entry = store.local_read(&oldest).unwrap();
    let previous_generation = entry.generation;
    let until = Instant::now() + Duration::from_secs(30);
    entry.probe_lease_until = Some(until);
    store.local.lock().remember(&oldest, entry);

    for index in 0..MAX_LOCAL_ENTRIES {
        store
            .local_read(&RuntimeStateKey::binding(format!("model-{index}")))
            .unwrap();
    }
    {
        let local = store.local.lock();
        assert_eq!(local.entries.len(), MAX_LOCAL_ENTRIES);
        assert_eq!(local.entry_order.len(), MAX_LOCAL_ENTRIES);
        assert!(!local.entries.contains_key(&oldest));
    }
    let reopened = store.local_read(&oldest).unwrap();
    assert!(reopened.generation > previous_generation);
    assert_eq!(reopened.probe_lease_until, Some(until));
    assert!(matches!(reopened.health, RuntimeHealth::CoolingDown { .. }));
    store
        .local
        .lock()
        .finish_probe(&oldest, previous_generation);
    assert!(
        store
            .local_read(&oldest)
            .unwrap()
            .probe_lease_until
            .is_none()
    );
}

#[test]
fn outage_generations_do_not_repeat_after_remote_recovery() {
    let store = store().store("workspace/epoch").unwrap();
    let key = RuntimeStateKey::binding("model");
    let first = store.local_read(&key).unwrap();
    assert!(first.generation >= LOCAL_GENERATION);
    let next = RuntimeStateEntry {
        generation: first.generation + 3,
        ..first
    };
    {
        let mut local = store.local.lock();
        store.generation.store(next.generation, Ordering::Relaxed);
        local.remember(&key, next.clone());
    }
    store.remember_remote(&key, &RuntimeStateEntry::default());
    assert!(store.local_read(&key).unwrap().generation > next.generation);
}

#[test]
fn delayed_results_do_not_replace_newer_known_health() {
    let store = store().store("workspace/epoch").unwrap();
    let key = RuntimeStateKey::binding("model");
    let latest = RuntimeStateEntry {
        generation: 9,
        health: RuntimeHealth::Disabled,
        ..RuntimeStateEntry::default()
    };
    store.remember_remote(&key, &latest);
    store.remember_remote(&key, &RuntimeStateEntry::default());
    store
        .remember_failed_mutation(
            &key,
            RuntimeStateEntry {
                generation: 8,
                ..RuntimeStateEntry::default()
            },
        )
        .unwrap();
    assert_eq!(store.local.lock().entries.get(&key), Some(&latest));
}

#[test]
fn runtime_identity_has_epoch_and_typed_field_boundaries() {
    let store = store();
    let key = RuntimeStateKey::credential("secret-binding", "secret-ref", "secret-key", 1);
    let keys = store.redis_keys(&key, "workspace/epoch").unwrap();
    assert!(
        keys.iter()
            .all(|key| !key.contains("secret") && !key.contains("workspace"))
    );
    assert_ne!(keys, store.redis_keys(&key, "workspace/new-epoch").unwrap());
    assert_ne!(
        keys,
        store
            .redis_keys(
                &RuntimeStateKey::credential("secret-binding", "secret-ref", "secret-key", 2),
                "workspace/epoch"
            )
            .unwrap()
    );
    assert_ne!(
        store
            .redis_keys(&RuntimeStateKey::credential("a", "bc", "d", 1), "scope")
            .unwrap(),
        store
            .redis_keys(&RuntimeStateKey::credential("ab", "c", "d", 1), "scope")
            .unwrap()
    );
}

#[test]
fn expired_local_lease_is_hidden_without_erasing_completion_fence() {
    let store = store().store("workspace/epoch").unwrap();
    let key = RuntimeStateKey::binding("model");
    let mut entry = store.local_read(&key).unwrap();
    entry.probe_lease_until = Some(Instant::now() - Duration::from_secs(1));
    store.local.lock().remember(&key, entry);
    assert!(store.local_read(&key).unwrap().probe_lease_until.is_none());
    assert!(store.local.lock().entries[&key].probe_lease_until.is_some());
}

#[test]
fn failed_remote_probe_completion_keeps_known_cooling_state() {
    let store = store().store("workspace/epoch").unwrap();
    let key = RuntimeStateKey::binding("model");
    let cooling = RuntimeStateEntry {
        generation: 5,
        health: RuntimeHealth::CoolingDown {
            until: Instant::now() + Duration::from_secs(30),
        },
        ..RuntimeStateEntry::default()
    };
    store.remember_remote(&key, &cooling);
    store
        .remember_failed_mutation(
            &key,
            RuntimeStateEntry {
                generation: 6,
                ..RuntimeStateEntry::default()
            },
        )
        .unwrap();
    assert_eq!(store.local.lock().entries.get(&key), Some(&cooling));
}

#[test]
fn disconnected_circuit_does_not_inherit_another_replica_probe_lease() {
    let store = store().store("workspace/epoch").unwrap();
    let key = RuntimeStateKey::binding("peer-probe");
    let now = Instant::now();
    store.remember_remote(
        &key,
        &RuntimeStateEntry {
            fallback: None,
            generation: 2,
            health: RuntimeHealth::CoolingDown {
                until: now - Duration::from_millis(1),
            },
            probe_lease_until: Some(now + Duration::from_secs(15)),
            transient_backoff_step: 3,
        },
    );
    let local = store.local_read(&key).unwrap();
    assert!(local.generation >= LOCAL_GENERATION);
    assert!(
        local.probe_lease_until.is_none(),
        "a shared lease observed on another replica is not a lease in our disconnected local circuit"
    );
    assert_eq!(local.transient_backoff_step, 3);
    assert!(matches!(local.health, RuntimeHealth::CoolingDown { until } if until < now));
}

#[test]
fn own_confirmed_probe_survives_local_transition_and_only_matching_completion_releases_it() {
    let store = store().store("workspace/epoch").unwrap();
    let key = RuntimeStateKey::binding("own-probe");
    let until = Instant::now() + Duration::from_secs(15);
    assert!(store.local.lock().own_probe(&key, 2, until));
    let local = store.local_read(&key).unwrap();
    assert!(local.generation >= LOCAL_GENERATION);
    assert_eq!(local.probe_lease_until, Some(until));
    assert!(matches!(local.health, RuntimeHealth::CoolingDown { .. }));
    store.local.lock().finish_probe(&key, 1);
    assert_eq!(
        store.local_read(&key).unwrap().probe_lease_until,
        Some(until)
    );
    store.local.lock().finish_probe(&key, 2);
    assert!(store.local_read(&key).unwrap().probe_lease_until.is_none());
}

#[test]
fn owned_probe_expiry_cleanup_is_bounded_and_does_not_replace_a_newer_owner() {
    let mut local = LocalState::default();
    let until = Instant::now() + Duration::from_secs(1);
    for index in 0..40 {
        let key = RuntimeStateKey::binding(format!("expired-{index}"));
        assert!(local.own_probe(&key, 2, until));
    }
    local.expire_probes(until + Duration::from_millis(1));
    assert_eq!(local.owned_probes.len(), 8);
    local.expire_probes(until + Duration::from_millis(1));
    assert!(local.owned_probes.is_empty());
    let key = RuntimeStateKey::binding("newer-owner");
    assert!(local.own_probe(&key, 4, until));
    assert!(!local.own_probe(&key, 2, until));
    local.finish_probe(&key, 2);
    assert_eq!(local.owned_probes[&key].generation, 4);
    local.finish_probe(&key, 4);
    assert!(local.probe_expiries.is_empty());
}

#[tokio::test]
async fn completed_request_survives_only_an_unchanged_redis_fallback() {
    use crate::ports::InMemoryRuntimeStateStore;
    use crate::runtime::{
        OwnedAttemptStatePermits, PermitAvailability, StateAccessError,
        acquire_target_permit_status, confirm_success,
    };
    use tokio_util::sync::CancellationToken;

    let store = store().store("workspace/epoch").unwrap();
    let scope = ExecutionScope::new(
        Instant::now() + Duration::from_secs(2),
        CancellationToken::new(),
    );
    let binding = RuntimeStateKey::binding("model");
    let credential = RuntimeStateKey::credential("model", "ref", "key", 1);
    let remote = RuntimeStateEntry {
        generation: 7,
        ..Default::default()
    };
    for key in [&binding, &credential] {
        store.remember_remote(key, &remote);
        let local = store.local_read(key).unwrap();
        let recovered = store.remember_remote(key, &remote);
        assert_eq!(store.remember_remote(key, &remote), recovered);
        for (before, after) in [(&remote, &local), (&local, &recovered)] {
            let view = InMemoryRuntimeStateStore::default();
            view.insert(key.clone(), before.clone());
            let permit = |k| acquire_target_permit_status(&view, k, &scope);
            let PermitAvailability::Permit(b) = permit(&binding).await.unwrap() else {
                panic!()
            };
            let PermitAvailability::Permit(c) = permit(&credential).await.unwrap() else {
                panic!()
            };
            let permits = OwnedAttemptStatePermits::new(binding.clone(), b, credential.clone(), c);
            view.insert(key.clone(), after.clone());
            confirm_success(&view, permits.borrowed(), &scope)
                .await
                .unwrap();
            assert_eq!(
                view.entry(key),
                *after,
                "success cannot write across a fallback"
            );
            for changed in [
                RuntimeStateEntry {
                    generation: after.generation + 1,
                    ..after.clone()
                },
                RuntimeStateEntry {
                    health: RuntimeHealth::Disabled,
                    ..after.clone()
                },
                RuntimeStateEntry {
                    health: RuntimeHealth::CoolingDown {
                        until: scope.deadline(),
                    },
                    ..after.clone()
                },
                RuntimeStateEntry {
                    probe_lease_until: Some(scope.deadline()),
                    ..after.clone()
                },
            ] {
                view.insert(key.clone(), changed);
                assert_eq!(
                    confirm_success(&view, permits.borrowed(), &scope).await,
                    Err(StateAccessError::Conflict)
                );
            }
        }
    }
}

#[test]
fn fallback_proof_expires_on_mutation_and_is_absent_on_a_cold_start() {
    let store = store().store("workspace/epoch").unwrap();
    let key = RuntimeStateKey::binding("model");
    assert!(store.local_read(&key).unwrap().fallback.is_none());
    let remote = RuntimeStateEntry::default();
    store.remember_remote(&key, &remote);
    let first = store.local_read(&key).unwrap();
    assert!(first.fallback.is_some());
    store.local.lock().entries.get_mut(&key).unwrap().generation += 1;
    assert!(store.remember_remote(&key, &remote).fallback.is_none());
    let second = store.local_read(&key).unwrap();
    let pair = second.fallback.unwrap();
    assert!(!pair.matches(first.generation, remote.generation));
    let updated = RuntimeStateEntry {
        generation: 1,
        ..remote
    };
    assert!(store.remember_remote(&key, &updated).fallback.is_none());
}
