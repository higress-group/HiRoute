//! Explicit real Redis tests. The supplied owned fixture is stopped/restarted by this module.
use super::*;
use sha2::{Digest, Sha256};

mod fixture;
pub(crate) mod proxy;
#[cfg(all(feature = "e2e-test-control", debug_assertions))]
mod reasoning_journey;
use fixture::*;

static EXCLUSIVE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an exclusive owned TLS Redis fixture manifest"]
async fn real_tls_acl_ttl_reuse_and_noscript_keep_operation_identity() {
    let _exclusive = EXCLUSIVE.lock().await;
    let fixture = Fixture::load();
    fixture.control("start").await;
    let mut config = fixture.config("gateway");
    config.operation_timeout = Duration::from_secs(2);
    let client = SharedRedis::new(config).unwrap();
    client.ping(&scope()).await.unwrap();
    let key = fixture.key("payload");
    let payload = vec![b'x'; 2 * 1024 * 1024];
    client
        .set(&key, &payload, Duration::from_secs(20), &scope())
        .await
        .unwrap();
    let read = client.get(&key, &scope()).await.unwrap().unwrap();
    assert_eq!(read.len(), payload.len());
    assert_eq!(Sha256::digest(&read), Sha256::digest(&payload));
    let script = RedisScript::new("return {ARGV[1],redis.call('PTTL',KEYS[1]),redis.call('TIME')}");
    for _ in 0..2 {
        let result = client
            .eval(
                &script,
                std::slice::from_ref(&key),
                &[],
                "same-original-op-id",
                &scope(),
            )
            .await
            .unwrap();
        let RedisValue::Array(values) = result else {
            panic!("expected array");
        };
        assert_eq!(
            values[0],
            RedisValue::Bytes(b"same-original-op-id".to_vec())
        );
        assert!(matches!(values[1], RedisValue::Integer(ttl) if (1..=20_000).contains(&ttl)));
        assert!(matches!(values[2], RedisValue::Array(ref time) if time.len() == 2));
        let mut admin = fixture.admin().await;
        redis::cmd("SCRIPT")
            .arg("FLUSH")
            .arg("SYNC")
            .query_async::<()>(&mut admin)
            .await
            .unwrap();
    }
    for _ in 0..10 {
        assert!(client.get(&key, &scope()).await.unwrap().is_some());
    }
    assert_eq!(client.diagnostics().connections, 1);
    assert!(client.diagnostics().script_reloads >= 2);
    let counter_key = fixture.key("noscript-counter");
    let counter =
        RedisScript::new("local n=redis.call('HINCRBY',KEYS[1],'n',1);return {ARGV[1],n}");
    for (number, op_id) in [(1, "first-mutation"), (2, "second-mutation")] {
        let mut admin = fixture.admin().await;
        redis::cmd("SCRIPT")
            .arg("FLUSH")
            .arg("SYNC")
            .query_async::<()>(&mut admin)
            .await
            .unwrap();
        let value = client
            .eval(
                &counter,
                std::slice::from_ref(&counter_key),
                &[],
                op_id,
                &scope(),
            )
            .await
            .unwrap();
        assert_eq!(
            value,
            RedisValue::Array(vec![
                RedisValue::Bytes(op_id.as_bytes().to_vec()),
                RedisValue::Integer(number)
            ])
        );
        let observed: i64 = redis::cmd("HGET")
            .arg(&counter_key)
            .arg("n")
            .query_async(&mut admin)
            .await
            .unwrap();
        assert_eq!(
            observed, number,
            "NOSCRIPT recovery must execute each requested mutation once"
        );
    }
    let management = SharedRedis::new(fixture.config("management")).unwrap();
    assert!(management.get(&key, &scope()).await.unwrap().is_some());
    let denied = management
        .get(&format!("{}quota:forbidden", management.prefix()), &scope())
        .await
        .unwrap_err();
    assert_eq!(denied.code, RedisErrorCode::PermissionDenied);
    assert_eq!(denied.outcome, RedisOutcome::NotExecuted);
    management.ping(&scope()).await.unwrap();
    assert_eq!(management.diagnostics().status, RedisStatus::Degraded);
    let mut bad_prefix = fixture.config("gateway");
    bad_prefix.prefix = "other-tenant:".into();
    let denied = SharedRedis::new(bad_prefix)
        .unwrap()
        .get("other-tenant:session:key", &scope())
        .await
        .unwrap_err();
    assert_eq!(denied.code, RedisErrorCode::PermissionDenied);
    let wrong_password = fixture.root.join("wrong-password");
    tokio::fs::write(&wrong_password, b"SYNTHETIC-WRONG-PASSWORD")
        .await
        .unwrap();
    let mut bad = fixture.config("gateway");
    bad.password_file = wrong_password.clone();
    let denied = SharedRedis::new(bad)
        .unwrap()
        .ping(&scope())
        .await
        .unwrap_err();
    assert_eq!(denied.code, RedisErrorCode::Authentication);
    assert_eq!(denied.outcome, RedisOutcome::NotExecuted);
    let mut bad = fixture.config("gateway");
    bad.ca_file = fixture.root.join("tls/wrong-ca.pem");
    let denied = SharedRedis::new(bad)
        .unwrap()
        .ping(&scope())
        .await
        .unwrap_err();
    assert!(matches!(
        denied.code,
        RedisErrorCode::Tls | RedisErrorCode::Unavailable
    ));
    assert_eq!(denied.outcome, RedisOutcome::NotExecuted);
    let mut admin = fixture.admin().await;
    redis::cmd("UNLINK")
        .arg(&key)
        .arg(&counter_key)
        .query_async::<u64>(&mut admin)
        .await
        .unwrap();
    tokio::fs::remove_file(wrong_password).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an exclusive owned TLS Redis fixture manifest"]
async fn lost_replies_and_cancellation_do_not_replay_writes_or_block_model_probes() {
    let _exclusive = EXCLUSIVE.lock().await;
    let fixture = Fixture::load();
    fixture.control("start").await;
    let proxy = proxy::Proxy::start(fixture.address()).await;
    let mut config = fixture.config("gateway");
    config.endpoint = proxy.endpoint.clone();
    config.max_in_flight = 1;
    config.operation_timeout = Duration::from_millis(400);
    let client = SharedRedis::new(config).unwrap();
    client.ping(&scope()).await.unwrap();
    let script = RedisScript::new(
        "local n=redis.call('HINCRBY',KEYS[1],'count',1);redis.call('HSET',KEYS[1],'op_id',ARGV[1]);return n",
    );
    let mut admin = fixture.admin().await;
    script.0.load_async(&mut admin).await.unwrap();
    let monitor_successes = client.diagnostics().successes;
    let mut gateway = gateway(client.clone()).await;
    let deadline = Instant::now() + Duration::from_secs(2);
    while client.diagnostics().in_flight != 0 || client.diagnostics().successes <= monitor_successes
    {
        assert!(Instant::now() < deadline);
        tokio::task::yield_now().await;
    }
    for cancel in [true, false] {
        let key = fixture.key(if cancel {
            "cancelled-write"
        } else {
            "timeout-write"
        });
        proxy.hold.store(true, Ordering::Release);
        let cancellation = CancellationToken::new();
        let token = cancellation.clone();
        let actor = client.clone();
        let script = script.clone();
        let keys = vec![key.clone()];
        let pending = tokio::spawn(async move {
            let scope = ExecutionScope::new(Instant::now() + Duration::from_secs(2), token);
            actor
                .eval(&script, &keys, &[], "original-mutation-id", &scope)
                .await
        });
        tokio::time::timeout(Duration::from_secs(2), proxy.held.notified())
            .await
            .unwrap();
        let count: u64 = redis::cmd("HGET")
            .arg(&key)
            .arg("count")
            .query_async(&mut admin)
            .await
            .unwrap();
        assert_eq!(
            count, 1,
            "independent Redis witness proves the mutation executed"
        );
        let op_id: String = redis::cmd("HGET")
            .arg(&key)
            .arg("op_id")
            .query_async(&mut admin)
            .await
            .unwrap();
        assert_eq!(op_id, "original-mutation-id");
        if cancel {
            cancellation.cancel();
        }
        let busy = client.get(&key, &scope()).await.unwrap_err();
        assert_eq!(busy.code, RedisErrorCode::Busy);
        assert_eq!(busy.outcome, RedisOutcome::NotExecuted);
        let started = Instant::now();
        let (status, ready) = http(&gateway, "/_hiroute/ready").await;
        assert_eq!(status, 200);
        assert_eq!(ready["status"], "ready");
        assert_eq!(
            ready.as_object().unwrap().len(),
            5,
            "ready v2 fields remain exact"
        );
        assert_eq!(http(&gateway, "/v1/models").await.0, 200);
        assert!(started.elapsed() < Duration::from_millis(300));
        let error = pending.await.unwrap().unwrap_err();
        assert_eq!(error.outcome, RedisOutcome::Unknown);
        assert_eq!(
            error.code,
            if cancel {
                RedisErrorCode::Cancelled
            } else {
                RedisErrorCode::Timeout
            }
        );
        if cancel {
            assert_eq!(
                client.diagnostics().in_flight,
                1,
                "a cancelled caller cannot release a still-pending wire slot"
            );
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while client.diagnostics().in_flight != 0 {
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let count: u64 = redis::cmd("HGET")
            .arg(&key)
            .arg("count")
            .query_async(&mut admin)
            .await
            .unwrap();
        assert_eq!(
            count, 1,
            "lost reply never causes automatic mutation replay"
        );
        proxy.resume();
        wait_healthy(&client).await;
        let recovered: u64 = redis::cmd("HGET")
            .arg(&key)
            .arg("count")
            .query_async(&mut admin)
            .await
            .unwrap();
        assert_eq!(
            recovered, 1,
            "reconnection cannot replay an uncertain write"
        );
        redis::cmd("UNLINK")
            .arg(&key)
            .query_async::<u64>(&mut admin)
            .await
            .unwrap();
    }
    gateway.shutdown();
    gateway.join(Duration::from_secs(5)).unwrap();
    proxy.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an exclusive owned TLS Redis fixture manifest"]
async fn redis_disconnect_recovery_preserves_gateway_model_readiness() {
    let _exclusive = EXCLUSIVE.lock().await;
    let fixture = Fixture::load();
    fixture.control("start").await;
    let mut config = fixture.config("gateway");
    config.probe_interval = Duration::from_millis(100);
    let client = SharedRedis::new(config).unwrap();
    let mut gateway = gateway(client.clone()).await;
    wait_healthy(&client).await;
    let key = fixture.key("restart-witness");
    client
        .set(&key, b"persisted", Duration::from_secs(30), &scope())
        .await
        .unwrap();
    fixture.control("stop").await;
    assert!(client.ping(&scope()).await.is_err());
    assert_eq!(client.diagnostics().status, RedisStatus::Degraded);
    assert_eq!(http(&gateway, "/_hiroute/ready").await.0, 200);
    assert_eq!(http(&gateway, "/v1/models").await.0, 200);
    let (_, diagnostics) = http(&gateway, "/_hiroute/redis").await;
    assert_eq!(diagnostics["status"], "degraded");
    let text = diagnostics.to_string();
    for forbidden in [client.prefix(), "rediss://", "password", "username"] {
        assert!(!text.contains(forbidden));
    }
    fixture.control("start").await;
    wait_healthy(&client).await;
    assert_eq!(
        client.get(&key, &scope()).await.unwrap(),
        Some(b"persisted".to_vec())
    );
    assert_eq!(http(&gateway, "/_hiroute/ready").await.0, 200);
    assert_eq!(
        http(&gateway, "/_hiroute/redis").await.1["status"],
        "healthy"
    );
    let mut admin = fixture.admin().await;
    redis::cmd("UNLINK")
        .arg(&key)
        .query_async::<u64>(&mut admin)
        .await
        .unwrap();
    gateway.shutdown();
    gateway.join(Duration::from_secs(5)).unwrap();
}
