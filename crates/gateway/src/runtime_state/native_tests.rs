//! Explicit tests require an isolated, owned T70 fixture and may restart its Redis.
use super::*;
use crate::ports::InMemoryRuntimeStateStore;
use crate::shared_redis::{RedisConfig, RedisScript, RedisValue};
use serde_json::json;
use std::path::PathBuf;
use tokio_util::sync::CancellationToken;

const NAMESPACE: &str = "runtime-acceptance/workspace-control-epoch";
static EXCLUSIVE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Fixture {
    root: PathBuf,
    manifest: serde_json::Value,
}

impl Fixture {
    fn load() -> Self {
        let path = std::env::var_os("HIROUTE_REDIS_FIXTURE_MANIFEST")
            .expect("set HIROUTE_REDIS_FIXTURE_MANIFEST to an isolated owned T70 fixture");
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let root = PathBuf::from(manifest["root"].as_str().unwrap());
        assert_eq!(
            std::fs::read_to_string(root.join(".hiroute-redis-fixture"))
                .unwrap()
                .trim(),
            "hiroute.redis-fixture/v1"
        );
        Self { root, manifest }
    }

    fn client(&self, role: &str) -> Arc<SharedRedis> {
        let user = &self.manifest["users"][role];
        let mut config = RedisConfig::new(
            self.manifest["url"].as_str().unwrap().into(),
            user["username"].as_str().unwrap().into(),
            PathBuf::from(user["password_file"].as_str().unwrap()),
            PathBuf::from(self.manifest["tls"]["ca_file"].as_str().unwrap()),
            self.manifest["prefix"].as_str().unwrap().into(),
        );
        config.connection_timeout = Duration::from_millis(300);
        config.operation_timeout = Duration::from_millis(300);
        SharedRedis::new(config).unwrap()
    }

    async fn control(&self, command: &'static str) {
        let script =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../scripts/redis-fixture.py");
        let root = self.root.clone();
        let output = tokio::task::spawn_blocking(move || {
            std::process::Command::new("python3")
                .arg(script)
                .arg("--root")
                .arg(root)
                .arg(command)
                .output()
                .unwrap()
        })
        .await
        .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    async fn snapshot(
        &self,
        store: &RedisRuntimeStateStore,
        key: &RuntimeStateKey,
        label: &str,
    ) -> serde_json::Value {
        let keys = store.redis_keys(key, NAMESPACE).unwrap();
        let script = RedisScript::new(
            "return {redis.call('PTTL',KEYS[1]),redis.call('PTTL',KEYS[2]),redis.call('PTTL',KEYS[3]),redis.call('HMGET',KEYS[1],'generation','health','backoff')}",
        );
        let result = self
            .client("operator")
            .eval(&script, &keys, &[], label, &scope())
            .await
            .unwrap();
        json!({"stage": label, "keys": keys, "redis": redis_json(&result)})
    }

    fn evidence(&self, name: &str, history: &[serde_json::Value]) {
        let root = std::env::var_os("HIROUTE_RUNTIME_STATE_EVIDENCE")
            .map(PathBuf::from)
            .unwrap_or_else(|| self.root.join("evidence"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join(format!("{name}.json")),
            serde_json::to_vec_pretty(&json!({"test":name,"stages":history})).unwrap(),
        )
        .unwrap();
    }
}

fn redis_json(value: &RedisValue) -> serde_json::Value {
    match value {
        RedisValue::Nil => serde_json::Value::Null,
        RedisValue::Integer(value) => json!(value),
        RedisValue::Bytes(value) => json!(std::str::from_utf8(value).unwrap()),
        RedisValue::Array(values) => json!(values.iter().map(redis_json).collect::<Vec<_>>()),
        RedisValue::Boolean(value) => json!(value),
    }
}

fn scope() -> ExecutionScope {
    ExecutionScope::new(
        Instant::now() + Duration::from_secs(5),
        CancellationToken::new(),
    )
    .with_runtime_state_namespace(NAMESPACE)
}

fn key(name: &str) -> RuntimeStateKey {
    RuntimeStateKey::credential(
        format!("t28-{}-{name}", std::process::id()),
        "credential/reference",
        "key-id",
        7,
    )
}

fn cooldown(generation: u64, duration: Duration) -> RuntimeStateEntry {
    RuntimeStateEntry {
        fallback: None,
        generation,
        health: RuntimeHealth::CoolingDown {
            until: Instant::now() + duration,
        },
        probe_lease_until: None,
        transient_backoff_step: 0,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires exclusive owned TLS Redis fixture"]
async fn real_redis_shared_cooldown_single_probe_and_independent_ttls() {
    let _exclusive = EXCLUSIVE.lock().await;
    let fixture = Fixture::load();
    fixture.control("start").await;
    let a = Arc::new(RedisRuntimeStateStore::new(fixture.client("gateway")));
    let b = Arc::new(RedisRuntimeStateStore::new(fixture.client("gateway")));
    let target = key("shared-probe");
    let current = a.read(&target, &scope()).await.unwrap();
    let next = cooldown(current.generation + 1, Duration::from_millis(800));
    assert!(matches!(
        a.compare_and_swap(&target, current.generation, next, &scope())
            .await
            .unwrap(),
        CasOutcome::Applied { .. }
    ));
    let observed = b.read(&target, &scope()).await.unwrap();
    assert!(
        matches!(observed.health, RuntimeHealth::CoolingDown { until }
        if until > Instant::now())
    );
    let mut history = vec![fixture.snapshot(&a, &target, "shared-cooldown").await];
    let keys = a.redis_keys(&target, NAMESPACE).unwrap();
    let ttl = fixture
        .client("operator")
        .eval(
            &RedisScript::new("return redis.call('PTTL',KEYS[1])"),
            &[keys[1].clone()],
            &[],
            "cooldown-ttl",
            &scope(),
        )
        .await
        .unwrap();
    assert!(matches!(ttl, RedisValue::Integer(value) if value > 0 && value <= 800));
    tokio::time::sleep(Duration::from_millis(850)).await;
    let expired = b.read(&target, &scope()).await.unwrap();
    assert_eq!(expired.generation, observed.generation);
    assert!(
        matches!(expired.health, RuntimeHealth::CoolingDown { until }
        if until <= Instant::now())
    );
    let scope_a = scope();
    let scope_b = scope();
    let (left, right) = tokio::join!(
        a.acquire_probe_lease(
            &target,
            expired.generation,
            Instant::now(),
            Duration::from_millis(500),
            &scope_a
        ),
        b.acquire_probe_lease(
            &target,
            expired.generation,
            Instant::now(),
            Duration::from_millis(500),
            &scope_b
        )
    );
    let outcomes = [left.unwrap(), right.unwrap()];
    assert_eq!(
        outcomes
            .iter()
            .filter(|value| matches!(value, ProbeLeaseOutcome::Acquired { .. }))
            .count(),
        1,
        "{outcomes:?}"
    );
    history.push(fixture.snapshot(&a, &target, "one-probe-owner").await);
    tokio::time::sleep(Duration::from_millis(550)).await;
    let after = a.read(&target, &scope()).await.unwrap();
    assert!(after.probe_lease_until.is_none());
    assert_eq!(
        b.compare_and_swap(
            &target,
            after.generation,
            RuntimeStateEntry {
                generation: after.generation + 1,
                ..RuntimeStateEntry::default()
            },
            &scope()
        )
        .await
        .unwrap(),
        CasOutcome::Conflict,
        "an expired probe cannot publish a late success"
    );
    assert!(matches!(
        a.acquire_probe_lease(
            &target,
            after.generation,
            Instant::now(),
            Duration::from_millis(300),
            &scope()
        )
        .await
        .unwrap(),
        ProbeLeaseOutcome::Acquired { .. }
    ));
    history.push(
        fixture
            .snapshot(&a, &target, "expired-lease-reacquired")
            .await,
    );
    fixture.evidence("shared-cooldown-probe-ttl", &history);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires exclusive owned TLS Redis fixture"]
async fn real_redis_recovery_discards_each_local_branch_and_fences_stale_writes() {
    let _exclusive = EXCLUSIVE.lock().await;
    let fixture = Fixture::load();
    fixture.control("start").await;
    let a = RedisRuntimeStateStore::new(fixture.client("gateway"));
    let b = RedisRuntimeStateStore::new(fixture.client("gateway"));
    let target = key("outage-recovery");
    let current = a.read(&target, &scope()).await.unwrap();
    a.compare_and_swap(
        &target,
        current.generation,
        cooldown(current.generation + 1, Duration::from_secs(2)),
        &scope(),
    )
    .await
    .unwrap();
    b.read(&target, &scope()).await.unwrap();
    let mut history = vec![fixture.snapshot(&a, &target, "before-outage").await];
    fixture.control("stop").await;
    let local_a = a.read(&target, &scope()).await.unwrap();
    let local_b = b.read(&target, &scope()).await.unwrap();
    assert!(local_a.generation >= LOCAL_GENERATION);
    assert!(local_b.generation >= LOCAL_GENERATION);
    for (store, local, duration) in [(&a, &local_a, 120), (&b, &local_b, 60)] {
        assert!(matches!(
            store
                .compare_and_swap(
                    &target,
                    local.generation,
                    cooldown(local.generation + 1, Duration::from_secs(duration)),
                    &scope()
                )
                .await
                .unwrap(),
            CasOutcome::Applied { .. }
        ));
    }
    let stale_a = a.read(&target, &scope()).await.unwrap();
    let stale_b = b.read(&target, &scope()).await.unwrap();
    fixture.control("start").await;
    let remote = b.read(&target, &scope()).await.unwrap();
    assert!(remote.generation < LOCAL_GENERATION);
    assert!(remote.generation < stale_b.generation);
    let generation = remote.generation + 1;
    assert_eq!(
        b.compare_and_swap(
            &target,
            remote.generation,
            cooldown(generation, Duration::from_secs(8)),
            &scope()
        )
        .await
        .unwrap(),
        CasOutcome::Applied { generation }
    );
    history.push(fixture.snapshot(&b, &target, "new-remote-generation").await);
    let before = b.read(&target, &scope()).await.unwrap();
    assert_eq!(
        a.compare_and_swap(
            &target,
            stale_a.generation,
            cooldown(stale_a.generation + 1, Duration::from_secs(120)),
            &scope()
        )
        .await
        .unwrap(),
        CasOutcome::Conflict
    );
    let after = a.read(&target, &scope()).await.unwrap();
    assert_eq!(after.generation, before.generation);
    let RuntimeHealth::CoolingDown { until } = after.health else {
        panic!("lost remote cooldown")
    };
    assert!(until <= Instant::now() + Duration::from_secs(8));
    history.push(
        fixture
            .snapshot(&a, &target, "stale-local-write-rejected")
            .await,
    );
    fixture.evidence("outage-recovery-fencing", &history);
}

#[tokio::test]
async fn local_reference_serializes_probes_and_preserves_generations() {
    let store = InMemoryRuntimeStateStore::default();
    let start = Instant::now();
    let expires = start + Duration::from_secs(2);
    let lease = Duration::from_secs(3);
    let target = key("local-reference");
    let current = store.read(&target, &scope()).await.unwrap();
    assert_eq!(
        store
            .compare_and_swap(
                &target,
                current.generation,
                RuntimeStateEntry {
                    generation: current.generation + 1,
                    health: RuntimeHealth::CoolingDown { until: expires },
                    ..Default::default()
                },
                &scope()
            )
            .await
            .unwrap(),
        CasOutcome::Applied { generation: 1 }
    );
    assert_eq!(
        store
            .acquire_probe_lease(&target, 1, start, lease, &scope())
            .await
            .unwrap(),
        ProbeLeaseOutcome::Busy
    );
    assert_eq!(
        store
            .acquire_probe_lease(&target, 1, expires, lease, &scope())
            .await
            .unwrap(),
        ProbeLeaseOutcome::Acquired { generation: 2 }
    );
    assert_eq!(
        store
            .acquire_probe_lease(&target, 2, expires, lease, &scope())
            .await
            .unwrap(),
        ProbeLeaseOutcome::Busy
    );
    assert_eq!(
        store
            .acquire_probe_lease(&target, 2, expires + lease, lease, &scope())
            .await
            .unwrap(),
        ProbeLeaseOutcome::Acquired { generation: 3 }
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires exclusive owned TLS Redis fixture"]
async fn real_redis_own_probe_is_retained_offline_while_peer_can_probe_locally() {
    let _exclusive = EXCLUSIVE.lock().await;
    let fixture = Fixture::load();
    fixture.control("start").await;
    let a = RedisRuntimeStateStore::new(fixture.client("gateway"));
    let b = RedisRuntimeStateStore::new(fixture.client("gateway"));
    let target = key("owned-probe-outage");
    let current = a.read(&target, &scope()).await.unwrap();
    assert!(matches!(
        a.compare_and_swap(
            &target,
            current.generation,
            cooldown(current.generation + 1, Duration::ZERO),
            &scope(),
        )
        .await
        .unwrap(),
        CasOutcome::Applied { .. }
    ));
    let current = a.read(&target, &scope()).await.unwrap();
    let ProbeLeaseOutcome::Acquired { generation } = a
        .acquire_probe_lease(
            &target,
            current.generation,
            Instant::now(),
            Duration::from_secs(3),
            &scope(),
        )
        .await
        .unwrap()
    else {
        panic!("own remote probe not acquired")
    };
    let peer = b.read(&target, &scope()).await.unwrap();
    assert!(peer.probe_lease_until.is_some());
    let mut history = vec![fixture.snapshot(&a, &target, "owned-before-outage").await];
    fixture.control("stop").await;
    let own_local = a.read(&target, &scope()).await.unwrap();
    let peer_local = b.read(&target, &scope()).await.unwrap();
    assert!(own_local.probe_lease_until.is_some());
    assert!(peer_local.probe_lease_until.is_none());
    assert_eq!(
        a.acquire_probe_lease(
            &target,
            own_local.generation,
            Instant::now(),
            Duration::from_secs(3),
            &scope()
        )
        .await
        .unwrap(),
        ProbeLeaseOutcome::Busy
    );
    assert!(matches!(
        b.acquire_probe_lease(
            &target,
            peer_local.generation,
            Instant::now(),
            Duration::from_secs(3),
            &scope()
        )
        .await
        .unwrap(),
        ProbeLeaseOutcome::Acquired { .. }
    ));
    // The original provider has finished. Feedback releases only its own local
    // ownership; its old remote generation still cannot overwrite the branch.
    assert_eq!(
        a.compare_and_swap(
            &target,
            generation,
            RuntimeStateEntry {
                generation: generation + 1,
                ..Default::default()
            },
            &scope()
        )
        .await
        .unwrap(),
        CasOutcome::Conflict
    );
    let finished = a.read(&target, &scope()).await.unwrap();
    assert!(finished.probe_lease_until.is_none());
    assert!(matches!(
        a.acquire_probe_lease(
            &target,
            finished.generation,
            Instant::now(),
            Duration::from_secs(3),
            &scope()
        )
        .await
        .unwrap(),
        ProbeLeaseOutcome::Acquired { .. }
    ));
    fixture.control("start").await;
    history.push(
        fixture
            .snapshot(&a, &target, "remote-remains-original-generation")
            .await,
    );
    fixture.evidence("owned-probe-outage", &history);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires exclusive owned TLS Redis fixture"]
async fn real_redis_completed_response_survives_loss_and_recovery_without_writes() {
    use crate::runtime::{
        OwnedAttemptStatePermits, PermitAvailability, acquire_target_permit_status, confirm_success,
    };
    let _exclusive = EXCLUSIVE.lock().await;
    let fixture = Fixture::load();
    fixture.control("start").await;
    let store = RedisRuntimeStateStore::new(fixture.client("gateway"));
    let target = RuntimeStateKey::binding(format!("completed-{}", std::process::id()));
    let acquire = || async {
        let PermitAvailability::Permit(permit) =
            acquire_target_permit_status(&store, &target, &scope())
                .await
                .unwrap()
        else {
            panic!("expected a healthy binding")
        };
        OwnedAttemptStatePermits::without_credential(target.clone(), permit)
    };
    let online = acquire().await;
    let before = fixture.snapshot(&store, &target, "before").await;
    fixture.control("stop").await;
    confirm_success(&store, online.borrowed(), &scope())
        .await
        .unwrap();
    let offline = acquire().await;
    fixture.control("start").await;
    assert!(store.read(&target, &scope()).await.unwrap().generation < LOCAL_GENERATION);
    confirm_success(&store, offline.borrowed(), &scope())
        .await
        .unwrap();
    let after = fixture.snapshot(&store, &target, "after").await;
    assert_eq!(before["redis"], after["redis"]);

    // A later shared state change must fence both earlier permits.
    let current = store.read(&target, &scope()).await.unwrap();
    let generation = current.generation + 1;
    assert_eq!(
        store
            .compare_and_swap(
                &target,
                current.generation,
                RuntimeStateEntry {
                    generation,
                    ..Default::default()
                },
                &scope(),
            )
            .await
            .unwrap(),
        CasOutcome::Applied { generation }
    );
    for permits in [&online, &offline] {
        assert_eq!(
            confirm_success(&store, permits.borrowed(), &scope()).await,
            Err(crate::runtime::StateAccessError::Conflict)
        );
    }
}
