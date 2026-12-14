//! Explicit tests against an exclusive owned TLS Redis fixture.
use super::*;
use crate::ports::ExecutionScope;
use crate::shared_redis::{RedisConfig, RedisScript, RedisValue, SharedRedis};
use std::path::PathBuf;

struct Fixture {
    root: PathBuf,
    manifest: Value,
}

impl Fixture {
    fn load() -> Self {
        let path = std::env::var_os("HIROUTE_REDIS_FIXTURE_MANIFEST")
            .expect("requires HIROUTE_REDIS_FIXTURE_MANIFEST for an exclusive fixture");
        let manifest: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let root = PathBuf::from(manifest["root"].as_str().unwrap());
        assert_eq!(
            std::fs::read_to_string(root.join(".hiroute-redis-fixture"))
                .unwrap()
                .trim(),
            "hiroute.redis-fixture/v1"
        );
        Self { root, manifest }
    }

    fn client(&self) -> Arc<SharedRedis> {
        let user = &self.manifest["users"]["gateway"];
        let mut config = RedisConfig::new(
            self.manifest["url"].as_str().unwrap().into(),
            user["username"].as_str().unwrap().into(),
            PathBuf::from(user["password_file"].as_str().unwrap()),
            PathBuf::from(self.manifest["tls"]["ca_file"].as_str().unwrap()),
            self.manifest["prefix"].as_str().unwrap().into(),
        );
        config.connection_timeout = Duration::from_millis(200);
        config.operation_timeout = Duration::from_millis(200);
        SharedRedis::new(config).unwrap()
    }

    async fn control(&self, command: &'static str) {
        let root = self.root.clone();
        let output = tokio::task::spawn_blocking(move || {
            std::process::Command::new("python3")
                .arg(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../../scripts/redis-fixture.py"
                ))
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
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(2)
}

fn source(marker: u8) -> ReasoningSource {
    ReasoningSource {
        identity: [marker; 32],
        openai_responses: marker == 1,
    }
}

async fn eval(
    redis: &Arc<SharedRedis>,
    keys: &[String],
    source: &str,
    args: &[Vec<u8>],
) -> RedisValue {
    redis
        .eval(
            &RedisScript::new(source),
            keys,
            args,
            "reasoning-inspection-v1",
            &ExecutionScope::new(deadline(), CancellationToken::new()),
        )
        .await
        .unwrap()
}

fn assert_fingerprint_only(value: &RedisValue) {
    match value {
        RedisValue::Bytes(bytes) => {
            for forbidden in [
                b"rs_source".as_slice(),
                b"synthetic-ciphertext",
                b"t27-native",
            ] {
                assert!(
                    !bytes
                        .windows(forbidden.len())
                        .any(|window| window == forbidden)
                );
            }
        }
        RedisValue::Array(values) => {
            for value in values {
                assert_fingerprint_only(value);
            }
        }
        _ => {}
    }
}

#[test]
#[should_panic]
fn raw_redis_payload_inspection_detects_plaintext_leakage() {
    assert_fingerprint_only(&RedisValue::Array(vec![RedisValue::Bytes(
        b"synthetic-ciphertext".to_vec(),
    )]));
}

async fn assert_cas_and_barrier(
    redis: &Arc<SharedRedis>,
    a: &ReasoningStore,
    b: &ReasoningStore,
    scope: &ContextHoldKey,
    shared: &SharedReasoningScope,
    keys: &[String],
) {
    let fingerprint = [Sha256::digest(b"CAS conflict fingerprint").into()];
    let winner = shared.new_request();
    let stale = shared.new_request();
    // The first safe read may discover the connection closed during restart.
    // Establish both CAS bases explicitly; never replay an uncertain mutation.
    let reconnect_deadline = deadline();
    while (winner.version_for_test().is_none() || stale.version_for_test().is_none())
        && Instant::now() < reconnect_deadline
    {
        a.lookup(scope, Some(&winner), &[], reconnect_deadline)
            .await;
        b.lookup(scope, Some(&stale), &[], reconnect_deadline).await;
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        winner.version_for_test().is_some(),
        "winner read was not confirmed after Redis restart"
    );
    let winner_base = winner.version_for_test().unwrap();
    let stale_base = stale
        .version_for_test()
        .expect("stale writer read confirmed");
    assert_eq!(
        (winner_base.1, winner_base.2),
        (stale_base.1, stale_base.2),
        "CAS writers must start at the same confirmed revision/existence"
    );
    if winner_base.2 {
        assert_eq!(winner_base.0, stale_base.0, "existing CAS epoch must match");
    } // Absent state has independent proposed creation epochs; only one can win.

    a.record(scope, Some(&winner), source(1), &fingerprint)
        .await;
    let remote_winner = eval(
        redis,
        keys,
        "return redis.call('HGET',KEYS[1],ARGV[2])",
        &[fingerprint[0]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
            .into_bytes()],
    )
    .await;
    assert_ne!(
        remote_winner,
        RedisValue::Nil,
        "winner was not committed before stale CAS"
    );
    b.record(scope, Some(&stale), source(2), &fingerprint).await;
    assert_eq!(
        eval(
            redis,
            keys,
            "return redis.call('HGET',KEYS[1],ARGV[2])",
            &[fingerprint[0]
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
                .into_bytes()]
        )
        .await,
        remote_winner,
        "stale CAS cannot mutate the winner in Redis"
    );
    assert!(
        !b.items
            .lock()
            .sources
            .values()
            .any(|entry| entry.source == Some(source(2))),
        "rejected writer must not retain optimistic source evidence"
    );
    assert_eq!(
        b.lookup(scope, Some(&shared.new_request()), &fingerprint, deadline())
            .await,
        vec![Some(source(1))],
        "stale CAS cannot replace the committed source"
    );
    let merge = shared.new_request();
    b.lookup(scope, Some(&merge), &fingerprint, deadline())
        .await;
    b.record(scope, Some(&merge), source(2), &fingerprint).await;
    assert_eq!(
        a.lookup(scope, Some(&shared.new_request()), &fingerprint, deadline())
            .await,
        vec![None],
        "conflicting immutable evidence remains unknown"
    );
    let retained = [Sha256::digest(b"barrier known source").into()];
    let preparing = shared.new_request();
    a.lookup(scope, Some(&preparing), &[], deadline()).await;
    a.record(scope, Some(&preparing), source(1), &retained)
        .await;
    assert_eq!(
        b.lookup(scope, Some(&shared.new_request()), &retained, deadline())
            .await,
        vec![Some(source(1))]
    );
    let before = eval(
        redis,
        keys,
        "return redis.call('HGET',KEYS[1],'_revision')",
        &[],
    )
    .await;
    eval(
        redis,
        keys,
        "redis.call('SET',KEYS[4],'blocked','PX',5000);return 1",
        &[],
    )
    .await;
    assert_eq!(
        a.lookup(scope, Some(&winner), &retained, deadline()).await,
        vec![None]
    );
    a.record(scope, Some(&winner), source(1), &fingerprint)
        .await;
    assert_eq!(
        eval(
            redis,
            keys,
            "return redis.call('HGET',KEYS[1],'_revision')",
            &[]
        )
        .await,
        before,
        "deletion barrier rejects a stale write without mutating the revision"
    );
    assert!(a.items.lock().sources.is_empty());
    eval(redis, keys, "return redis.call('UNLINK',KEYS[4])", &[]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires exclusive owned TLS Redis fixture; run with --test-threads=1"]
async fn real_redis_reasoning_replicas_ttl_eviction_and_outage_mirror() {
    let fixture = Fixture::load();
    fixture.control("start").await;
    let client_a = fixture.client();
    let client_b = fixture.client();
    let a = ReasoningStore::new(Some(client_a.clone()));
    let b = ReasoningStore::new(Some(client_b.clone()));
    let scope = ContextHoldKey::for_runtime_test(27);
    let shared = SharedReasoningScope::for_test(&format!("t27-native-{}", std::process::id()));
    let keys = shared.keys_for_test(&client_a);
    eval(
        &client_a,
        &keys,
        "for _,k in ipairs(KEYS) do redis.call('UNLINK',k) end return 1",
        &[],
    )
    .await;
    let fingerprints = [
        Sha256::digest(b"rs_source_a\0synthetic-ciphertext").into(),
        Sha256::digest(b"rs_source_b").into(),
    ];
    a.lookup(&scope, Some(&shared), &[], deadline()).await;
    a.record(&scope, Some(&shared), source(1), &fingerprints[..1])
        .await;
    let request_b = shared.new_request();
    assert_eq!(
        b.lookup(&scope, Some(&request_b), &fingerprints, deadline())
            .await,
        vec![Some(source(1)), None]
    );
    b.record(&scope, Some(&request_b), source(2), &fingerprints[1..])
        .await;
    let both = a
        .lookup(
            &scope,
            Some(&shared.new_request()),
            &fingerprints,
            deadline(),
        )
        .await;
    assert_eq!(both, vec![Some(source(1)), Some(source(2))]);
    let sources = vec![(0, both[0].unwrap()), (1, both[1].unwrap())];
    let projection = ReasoningReplayProjection {
        sources: &sources,
        target: Some(source(1)),
        evidence_valid: true,
        ..Default::default()
    };
    assert!(projection.action(0) == ReasoningReplayAction::Preserve);
    assert!(projection.action(1) == ReasoningReplayAction::Foreign);
    let inspection = eval(&client_a, &keys,
        "return {redis.call('PTTL',KEYS[1]),redis.call('PTTL',KEYS[2]),redis.call('HGETALL',KEYS[1])}", &[]).await;
    let RedisValue::Array(values) = inspection else {
        panic!("inspection array")
    };
    for ttl in &values[..2] {
        assert!(matches!(ttl, RedisValue::Integer(ms) if (3_590_000..=3_600_000).contains(ms)));
    }
    let contents = eval(&client_a, &keys,
        "return {KEYS,redis.call('HGETALL',KEYS[1]),redis.call('ZRANGE',KEYS[2],0,-1),redis.call('SMEMBERS',KEYS[3]),redis.call('ZRANGE',KEYS[5],0,-1),redis.call('ZRANGE',KEYS[6],0,-1)}", &[]).await;
    assert_fingerprint_only(&contents);

    // Age just one fingerprint while the hash remains live. A read must retire it.
    eval(&client_a, &keys,
        "local t=redis.call('TIME');local now=tonumber(t[1])*1000+math.floor(tonumber(t[2])/1000);redis.call('ZADD',KEYS[6],now-3600001,ARGV[2]);return 1",
        &[fingerprints[0].iter().map(|b| format!("{b:02x}")).collect::<String>().into_bytes()]).await;
    let fresh = ReasoningStore::new(Some(client_b.clone()));
    assert_eq!(
        fresh
            .lookup(
                &scope,
                Some(&shared.new_request()),
                &fingerprints,
                deadline()
            )
            .await,
        vec![None, Some(source(2))]
    );
    assert_eq!(
        eval(
            &client_a,
            &keys,
            "return redis.call('HEXISTS',KEYS[1],ARGV[2])",
            &[fingerprints[0]
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
                .into_bytes()]
        )
        .await,
        RedisValue::Integer(0)
    );

    // Populate through the same bounded response batches used by deliveries.
    let mut fill = Vec::with_capacity(RETAINED_ITEMS + 1);
    for index in 0..=RETAINED_ITEMS {
        fill.push(Sha256::digest(index.to_be_bytes()).into());
    }
    fill.sort_unstable();
    for batch in fill.chunks(RESPONSE_ITEMS) {
        let request = shared.new_request();
        a.lookup(&scope, Some(&request), &[], deadline()).await;
        a.record(&scope, Some(&request), source(1), batch).await;
    }
    assert_eq!(
        eval(&client_a, &keys, "return redis.call('ZCARD',KEYS[2])", &[]).await,
        RedisValue::Integer(RETAINED_ITEMS as i64)
    );
    let cold = ReasoningStore::new(Some(client_b.clone()));
    assert_eq!(
        cold.lookup(&scope, Some(&shared.new_request()), &fill[..1], deadline())
            .await,
        vec![None]
    );
    assert_eq!(a.items.lock().sources.len(), RETAINED_ITEMS);

    let warm = ReasoningStore::new(Some(client_b.clone()));
    let surviving = [*fill.last().unwrap()];
    assert_eq!(
        warm.lookup(&scope, Some(&shared.new_request()), &surviving, deadline())
            .await,
        vec![Some(source(1))]
    );
    fixture.control("stop").await;
    let started = Instant::now();
    assert_eq!(
        warm.lookup(&scope, Some(&shared.new_request()), &surviving, deadline())
            .await,
        vec![Some(source(1))]
    );
    assert!(started.elapsed() < Duration::from_secs(1));
    let missing = ReasoningStore::new(Some(fixture.client()));
    assert_eq!(
        missing
            .lookup(&scope, Some(&shared.new_request()), &surviving, deadline())
            .await,
        vec![None]
    );
    for entry in warm.items.lock().sources.values_mut() {
        entry.expires = Some(Instant::now() - Duration::from_millis(1));
    }
    assert_eq!(
        warm.lookup(&scope, Some(&shared.new_request()), &surviving, deadline())
            .await,
        vec![None]
    );
    fixture.control("start").await;
    let restored = fixture.client();
    assert_cas_and_barrier(&restored, &a, &b, &scope, &shared, &keys).await;
    eval(
        &restored,
        &keys,
        "for _,k in ipairs(KEYS) do redis.call('UNLINK',k) end return 1",
        &[],
    )
    .await;
    eprintln!(
        "T27 Redis receipts: independent clients, mixed-source projection, 1h idle TTL, fingerprint-only state including op cache, bounded batches and 8192 eviction, stale CAS/conflict/deletion barrier, trusted outage mirror and missing/expired mirror conservative fallback"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires exclusive owned TLS Redis fixture; run with --test-threads=1"]
async fn real_redis_authoritative_reply_replaces_stale_mirror_and_removes_absent_fingerprint() {
    let fixture = Fixture::load();
    fixture.control("start").await;
    let redis = fixture.client();
    let writer = ReasoningStore::new(Some(redis.clone()));
    let reader = ReasoningStore::new(Some(fixture.client()));
    let scope = ContextHoldKey::for_runtime_test(171);
    let shared =
        SharedReasoningScope::for_test(&format!("t27-authoritative-{}", std::process::id()));
    let keys = shared.keys_for_test(&redis);
    let fingerprint = [Sha256::digest(b"canonical accepted reasoning").into()];
    let preparation = shared.new_request();
    writer
        .lookup(&scope, Some(&preparation), &[], deadline())
        .await;
    assert!(preparation.version_for_test().is_some());
    writer
        .record(&scope, Some(&preparation), source(1), &fingerprint)
        .await;
    // A stale local write/cache value must not poison a later authoritative read.
    reader.items.lock().record(
        &scope,
        &fingerprint,
        Some(source(2)),
        Some(Instant::now() + Duration::from_secs(60)),
        None,
    );
    let old = reader.projection_validities(&scope, &[(0, fingerprint[0])], &[Some(source(2))]);
    assert!(old[0].1.valid());
    assert_eq!(
        reader
            .lookup(
                &scope,
                Some(&shared.new_request()),
                &fingerprint,
                deadline()
            )
            .await,
        vec![Some(source(1))],
        "trusted Redis value supersedes conflicting stale local evidence instead of merging to unknown"
    );
    assert!(!old[0].1.valid());
    let trusted = reader.projection_validities(&scope, &[(0, fingerprint[0])], &[Some(source(1))]);
    eval(&redis,&keys,"redis.call('HDEL',KEYS[1],ARGV[2]);redis.call('ZREM',KEYS[2],ARGV[2]);redis.call('ZREM',KEYS[6],ARGV[2]);return 1", &[fingerprint[0].iter().map(|byte| format!("{byte:02x}")).collect::<String>().into_bytes()]).await;
    assert_eq!(
        reader
            .lookup(
                &scope,
                Some(&shared.new_request()),
                &fingerprint,
                deadline()
            )
            .await,
        vec![None],
        "a confirmed remote miss cannot fall back to an old mirror"
    );
    assert!(!trusted[0].1.valid());
    fixture.control("stop").await;
    assert_eq!(
        reader
            .lookup(
                &scope,
                Some(&shared.new_request()),
                &fingerprint,
                deadline()
            )
            .await,
        vec![None],
        "an offline read cannot resurrect the confirmed remote miss"
    );
    fixture.control("start").await;
    eval(
        &fixture.client(),
        &keys,
        "for _,key in ipairs(KEYS) do redis.call('UNLINK',key) end return 1",
        &[],
    )
    .await;
}

#[tokio::test]
#[ignore = "requires exclusive owned TLS Redis fixture; run with --test-threads=1"]
async fn real_reasoning_orphaned_index_rejects_reads_and_both_mutations() {
    let fixture = Fixture::load();
    fixture.control("start").await;
    let redis = fixture.client();
    let store = ReasoningStore::new(Some(redis.clone()));
    let scope = ContextHoldKey::for_runtime_test(219);
    let shared = SharedReasoningScope::for_test(&format!("t27-index-{}", std::process::id()));
    let keys = shared.keys_for_test(&redis);
    eval(
        &redis,
        &keys,
        "for _,k in ipairs(KEYS) do redis.call('UNLINK',k) end return 1",
        &[],
    )
    .await;
    let fingerprint = [Sha256::digest(b"indexed fingerprint").into()];
    store.lookup(&scope, Some(&shared), &[], deadline()).await;
    store
        .record(&scope, Some(&shared), source(1), &fingerprint)
        .await;
    assert_eq!(
        store
            .lookup(
                &scope,
                Some(&shared.new_request()),
                &fingerprint,
                deadline()
            )
            .await,
        vec![Some(source(1))]
    );
    let original = eval(
        &redis,
        &keys,
        "redis.call('DEL',KEYS[3]);return redis.call('HGETALL',KEYS[1])",
        &[],
    )
    .await;
    for script in [
        include_str!("read.lua"),
        include_str!("prepare.lua"),
        include_str!("write.lua"),
    ] {
        assert_eq!(
            eval(&redis, &keys, script, &[]).await,
            RedisValue::Integer(-4)
        );
    }
    assert_eq!(
        eval(&redis, &keys, "return redis.call('HGETALL',KEYS[1])", &[]).await,
        original
    );
    assert_eq!(
        store
            .lookup(
                &scope,
                Some(&shared.new_request()),
                &fingerprint,
                deadline()
            )
            .await,
        vec![None],
        "orphaned remote data must revoke the old local proof"
    );
    assert_eq!(
        eval(&redis, &keys, "return redis.call('EXISTS',KEYS[3])", &[]).await,
        RedisValue::Integer(0)
    );
    eval(
        &redis,
        &keys,
        "for _,k in ipairs(KEYS) do redis.call('UNLINK',k) end return 1",
        &[],
    )
    .await;
}
