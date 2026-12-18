//! Explicit real TLS Redis checks for the opaque history-cell protocol.
use crate::ports::ExecutionScope;
use crate::shared_redis::{RedisConfig, RedisOutcome, RedisScript, RedisValue, SharedRedis};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

// Reuse the transport fault injector: TLS still terminates at the actual Redis.
use crate::shared_redis::native_tests::proxy;

struct Fixture {
    manifest: serde_json::Value,
    client: Arc<SharedRedis>,
    admin: Arc<SharedRedis>,
}

impl Fixture {
    fn load() -> Self {
        let path = std::env::var_os("HIROUTE_REDIS_FIXTURE_MANIFEST")
            .expect("real history protocol tests require HIROUTE_REDIS_FIXTURE_MANIFEST");
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let root = PathBuf::from(manifest["root"].as_str().unwrap());
        assert_eq!(
            std::fs::read_to_string(root.join(".hiroute-redis-fixture"))
                .unwrap()
                .trim(),
            "hiroute.redis-fixture/v1"
        );
        Self {
            client: SharedRedis::new(Self::config(&manifest, "gateway")).unwrap(),
            admin: SharedRedis::new(Self::config(&manifest, "operator")).unwrap(),
            manifest,
        }
    }

    fn config(manifest: &serde_json::Value, role: &str) -> RedisConfig {
        let user = &manifest["users"][role];
        let mut config = RedisConfig::new(
            manifest["url"].as_str().unwrap().into(),
            user["username"].as_str().unwrap().into(),
            PathBuf::from(user["password_file"].as_str().unwrap()),
            PathBuf::from(manifest["tls"]["ca_file"].as_str().unwrap()),
            manifest["prefix"].as_str().unwrap().into(),
        );
        config.operation_timeout = Duration::from_secs(2);
        config
    }

    fn keys(&self, label: &str) -> Vec<String> {
        let base = format!(
            "{}session:t25-{}-{label}",
            self.client.prefix(),
            std::process::id()
        );
        vec![
            format!("{base}:state"),
            format!("{base}:index"),
            format!("{base}:deleted"),
            format!("{base}:gap"),
        ]
    }

    async fn admin(&self, source: &str, keys: &[String], args: &[Vec<u8>]) -> RedisValue {
        self.admin
            .eval(
                &RedisScript::new(source),
                keys,
                args,
                "test-administration",
                &scope(),
            )
            .await
            .unwrap()
    }

    async fn now(&self) -> u64 {
        let value = self
            .admin("local t=redis.call('TIME');return t", &[], &[])
            .await;
        let RedisValue::Array(values) = value else {
            panic!("Redis TIME array")
        };
        number(&values[0]) * 1000 + number(&values[1]) / 1000
    }

    async fn clear(&self, keys: &[String]) {
        self.admin("return redis.call('UNLINK',unpack(KEYS))", keys, &[])
            .await;
    }
}

fn scope() -> ExecutionScope {
    ExecutionScope::new(
        Instant::now() + Duration::from_secs(5),
        CancellationToken::new(),
    )
}

fn number(value: &RedisValue) -> u64 {
    let RedisValue::Bytes(value) = value else {
        panic!("decimal byte string")
    };
    std::str::from_utf8(value).unwrap().parse().unwrap()
}

fn array(value: RedisValue) -> Vec<RedisValue> {
    let RedisValue::Array(value) = value else {
        panic!("protocol array")
    };
    value
}

fn status(value: &RedisValue) -> &str {
    let RedisValue::Array(value) = value else {
        panic!("protocol array")
    };
    let RedisValue::Bytes(value) = &value[0] else {
        panic!("protocol status")
    };
    std::str::from_utf8(value).unwrap()
}

fn arguments(
    epoch: &str,
    base: &str,
    create: bool,
    payload: &str,
    now: u64,
    ttl: u64,
) -> Vec<Vec<u8>> {
    let hash = format!("{:x}", Sha256::digest(payload.as_bytes()));
    [
        "workspace".into(),
        "control".into(),
        "7".into(),
        epoch.into(),
        base.into(),
        if create { "1".into() } else { "0".into() },
        payload.into(),
        hash,
        ttl.to_string(),
        "2".into(),
        (now + ttl.min(5000)).to_string(),
        "0".into(),
        "branch-original".into(),
        String::new(),
    ]
    .into_iter()
    .map(String::into_bytes)
    .collect()
}

async fn cas(client: &Arc<SharedRedis>, keys: &[String], args: &[Vec<u8>], op: &str) -> RedisValue {
    client
        .eval(
            &RedisScript::new(include_str!("cas.lua")),
            keys,
            args,
            op,
            &scope(),
        )
        .await
        .unwrap()
}

async fn read(client: &Arc<SharedRedis>, keys: &[String]) -> RedisValue {
    let args = [b"workspace".to_vec(), b"control".to_vec(), b"7".to_vec()];
    client
        .eval(
            &RedisScript::new(include_str!("read.lua")),
            keys,
            &args,
            "read-only",
            &scope(),
        )
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a running owned TLS Redis fixture manifest"]
async fn real_history_cell_cas_expiry_window_and_barrier() {
    let fixture = Fixture::load();
    let keys = fixture.keys("cas");
    fixture.clear(&keys).await;
    let epoch = "0123456789abcdef0123456789abcdef";
    let now = fixture.now().await;
    assert_eq!(status(&read(&fixture.client, &keys).await), "missing");
    let first = arguments(epoch, "0", true, "private-first", now, 60_000);
    let applied = cas(&fixture.client, &keys, &first, "create").await;
    assert_eq!(status(&applied), "applied");
    assert_eq!(number(&array(applied)[2]), 1);
    assert_eq!(status(&read(&fixture.client, &keys).await), "loaded");
    let before = fixture
        .admin(
            "return tostring(redis.call('PTTL',KEYS[1]))",
            &keys[..1],
            &[],
        )
        .await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        number(&array(cas(&fixture.client, &keys, &first, "create").await)[2]),
        1
    );
    let after = fixture
        .admin(
            "return tostring(redis.call('PTTL',KEYS[1]))",
            &keys[..1],
            &[],
        )
        .await;
    assert!(
        number(&after) < number(&before),
        "deduplication must not renew idle TTL"
    );
    let mut changed_branch = first.clone();
    changed_branch[12] = b"other-branch".to_vec();
    assert_eq!(
        status(&cas(&fixture.client, &keys, &changed_branch, "create").await),
        "op_conflict"
    );
    let contender = arguments(epoch, "1", false, "private-second", now, 60_000);
    let other = SharedRedis::new(Fixture::config(&fixture.manifest, "gateway")).unwrap();
    let (left, right) = tokio::join!(
        cas(&fixture.client, &keys, &contender, "contender-a"),
        cas(&other, &keys, &contender, "contender-b")
    );
    let statuses = [status(&left), status(&right)];
    assert!(statuses.contains(&"applied") && statuses.contains(&"conflict"));
    let third = arguments(epoch, "2", false, "private-third", now, 60_000);
    assert_eq!(
        status(&cas(&fixture.client, &keys, &third, "third").await),
        "applied"
    );
    assert_eq!(
        status(&cas(&fixture.client, &keys, &first, "create").await),
        "op_expired"
    );

    // The same-width decimal comparison must work above Lua's exact integer range.
    let raw = fixture
        .client
        .get(&keys[0], &scope())
        .await
        .unwrap()
        .unwrap();
    let mut cell: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    cell["revision"] = "9007199254740994".into();
    cell["ops"] = serde_json::json!([
        {"id":"large-a","base":"9007199254740992","revision":"9007199254740993","hash":"a".repeat(64),"create":"0","branch_id":"branch-original","gap_token":""},
        {"id":"large-b","base":"9007199254740993","revision":"9007199254740994","hash":"b".repeat(64),"create":"0","branch_id":"branch-original","gap_token":""}
    ]);
    fixture
        .admin(
            "return redis.call('SET',KEYS[1],ARGV[2],'PX',60000)",
            &keys[..1],
            &[serde_json::to_vec(&cell).unwrap()],
        )
        .await;
    let stale = arguments(epoch, "9007199254740991", false, "old", now, 60_000);
    assert_eq!(
        status(&cas(&fixture.client, &keys, &stale, "expired-large").await),
        "op_expired"
    );
    let large = arguments(epoch, "9007199254740994", false, "large", now, 60_000);
    let result = array(cas(&fixture.client, &keys, &large, "next-large").await);
    assert_eq!(number(&result[2]), 9_007_199_254_740_995);

    fixture
        .admin("return redis.call('SREM',KEYS[2],KEYS[1])", &keys, &[])
        .await;
    assert_eq!(status(&read(&fixture.client, &keys).await), "corrupt_index");
    assert_eq!(
        status(&cas(&fixture.client, &keys, &large, "next-large").await),
        "corrupt_index"
    );
    fixture
        .admin("return redis.call('SADD',KEYS[2],KEYS[1])", &keys, &[])
        .await;
    fixture
        .admin(
            "return redis.call('SET',KEYS[1],'barrier')",
            &keys[2..],
            &[],
        )
        .await;
    assert_eq!(status(&read(&fixture.client, &keys).await), "deleted");
    assert_eq!(
        status(&cas(&fixture.client, &keys, &large, "next-large").await),
        "deleted"
    );
    fixture.clear(&keys).await;

    let expiring = arguments(epoch, "0", true, "expires", fixture.now().await, 80);
    assert_eq!(
        status(&cas(&fixture.client, &keys, &expiring, "old-create").await),
        "applied"
    );
    tokio::time::sleep(Duration::from_millis(110)).await;
    assert_eq!(
        status(&cas(&fixture.client, &keys, &expiring, "old-create").await),
        "expired"
    );
    let new_epoch = "fedcba9876543210fedcba9876543210";
    let recreated = arguments(
        new_epoch,
        "0",
        true,
        "new-generation",
        fixture.now().await,
        60_000,
    );
    assert_eq!(
        status(&cas(&fixture.client, &keys, &recreated, "new-create").await),
        "applied"
    );
    assert_eq!(
        status(&cas(&fixture.client, &keys, &expiring, "old-create").await),
        "conflict"
    );
    fixture.clear(&keys).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a running owned TLS Redis fixture manifest"]
async fn real_history_lost_ack_reconciles_only_identical_operation() {
    let fixture = Fixture::load();
    let keys = fixture.keys("lost-ack");
    fixture.clear(&keys).await;
    let address = std::net::SocketAddr::new(
        fixture.manifest["host"].as_str().unwrap().parse().unwrap(),
        fixture.manifest["port"].as_u64().unwrap() as u16,
    );
    let proxy = proxy::Proxy::start(address).await;
    let mut config = Fixture::config(&fixture.manifest, "gateway");
    config.endpoint = proxy.endpoint.clone();
    config.operation_timeout = Duration::from_millis(150);
    let client = SharedRedis::new(config).unwrap();
    client.ping(&scope()).await.unwrap();
    // Load the script before holding replies so NOSCRIPT is not the interrupted command.
    assert_eq!(
        status(&cas(&fixture.client, &keys, &[], "preload").await),
        "bad_input"
    );
    let args = arguments(
        "0123456789abcdef0123456789abcdef",
        "0",
        true,
        "private-ack",
        fixture.now().await,
        60_000,
    );
    proxy.hold.store(true, Ordering::Release);
    let actor = client.clone();
    let actor_keys = keys.clone();
    let actor_args = args.clone();
    let pending = tokio::spawn(async move {
        actor
            .eval(
                &RedisScript::new(include_str!("cas.lua")),
                &actor_keys,
                &actor_args,
                "lost-ack-original",
                &scope(),
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), proxy.held.notified())
        .await
        .unwrap();
    assert_eq!(number(&array(read(&fixture.client, &keys).await)[2]), 1);
    assert_eq!(
        pending.await.unwrap().unwrap_err().outcome,
        RedisOutcome::Unknown
    );
    proxy.resume();
    let recovered = array(cas(&fixture.client, &keys, &args, "lost-ack-original").await);
    assert_eq!(number(&recovered[2]), 1);
    let cell: serde_json::Value = serde_json::from_slice(
        &fixture
            .client
            .get(&keys[0], &scope())
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(cell["revision"], "1");
    assert_eq!(cell["ops"].as_array().unwrap().len(), 1);
    proxy.shutdown().await;
    fixture.clear(&keys).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a running owned TLS Redis fixture manifest"]
async fn real_history_gap_fence_rejects_frozen_complete_state() {
    let fixture = Fixture::load();
    let keys = fixture.keys("gap-fence");
    fixture.clear(&keys).await;
    let epoch = "0123456789abcdef0123456789abcdef";
    let first = arguments(
        epoch,
        "0",
        true,
        "initial-state",
        fixture.now().await,
        60_000,
    );
    assert_eq!(
        status(&cas(&fixture.client, &keys, &first, "initial").await),
        "applied"
    );
    let frozen = arguments(
        epoch,
        "1",
        false,
        "frozen-complete",
        fixture.now().await,
        60_000,
    );
    assert_eq!(
        array(read(&fixture.client, &keys).await)[8],
        RedisValue::Bytes(Vec::new())
    );
    let gap_script = RedisScript::new(include_str!("gap.lua"));
    let gap_args = [b"60000".to_vec()];
    let marked = fixture
        .client
        .eval(&gap_script, &keys, &gap_args, "omitted-execution", &scope())
        .await
        .unwrap();
    assert_eq!(status(&marked), "marked");
    assert_eq!(
        fixture.client.get(&keys[3], &scope()).await.unwrap(),
        Some(b"omitted-execution".to_vec())
    );
    let membership = fixture
        .admin("return redis.call('SISMEMBER',KEYS[2],KEYS[4])", &keys, &[])
        .await;
    assert_eq!(membership, RedisValue::Integer(1));
    assert_eq!(
        status(&cas(&fixture.client, &keys, &frozen, "frozen").await),
        "gap_conflict"
    );
    // Even an older applied operation must not acknowledge through a newer fence.
    assert_eq!(
        status(&cas(&fixture.client, &keys, &first, "initial").await),
        "gap_conflict"
    );
    let loaded = array(read(&fixture.client, &keys).await);
    assert_eq!(loaded[8], RedisValue::Bytes(b"omitted-execution".to_vec()));
    let mut partial = arguments(
        epoch,
        "1",
        false,
        r#"{"history_partial":true}"#,
        fixture.now().await,
        60_000,
    );
    partial[13] = b"omitted-execution".to_vec();
    let applied = cas(&fixture.client, &keys, &partial, "explicit-partial").await;
    assert_eq!(status(&applied), "applied");
    assert_eq!(number(&array(applied)[2]), 2);
    assert!(
        fixture
            .client
            .get(&keys[3], &scope())
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        fixture
            .admin("return redis.call('SISMEMBER',KEYS[2],KEYS[4])", &keys, &[])
            .await,
        RedisValue::Integer(0)
    );
    // A lost ACK reconciles the exact partial write after its own fence was cleared.
    assert_eq!(
        number(&array(cas(&fixture.client, &keys, &partial, "explicit-partial").await)[2]),
        2
    );
    assert_eq!(
        status(&cas(&fixture.client, &keys, &partial, "unseen-partial").await),
        "gap_conflict"
    );
    let remarked = fixture
        .client
        .eval(&gap_script, &keys, &gap_args, "later-omitted", &scope())
        .await
        .unwrap();
    assert_eq!(status(&remarked), "marked");
    assert_eq!(
        status(&cas(&fixture.client, &keys, &partial, "explicit-partial").await),
        "gap_conflict"
    );
    assert_eq!(
        fixture.client.get(&keys[3], &scope()).await.unwrap(),
        Some(b"later-omitted".to_vec())
    );
    fixture.clear(&keys).await;
    let missing = array(read(&fixture.client, &keys).await);
    assert_eq!(missing.len(), 3);
    assert_eq!(missing[2], RedisValue::Bytes(Vec::new()));
}
