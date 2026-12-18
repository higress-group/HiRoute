use super::*;

#[test]
fn promotion_arguments_are_frozen_metadata_without_the_candidate_payload() {
    let store = AgentTurnHistoryStore::new(1_000_000, Duration::from_secs(60));
    let scope = AgentTurnHistoryKey([3; 32]);
    let reservation = store.reserve_shared_bytes(200_000, &scope).unwrap();
    let mut prepared = prepared::LocalPrepared {
        request_id: "request-original".into(),
        op_id: "prepare-original".into(),
        args: vec![
            b"workspace".to_vec(),
            b"control".to_vec(),
            b"3".to_vec(),
            b"0123456789abcdef0123456789abcdef".to_vec(),
            b"0".to_vec(),
            b"branch-original".to_vec(),
            b"request-original".to_vec(),
            vec![b'x'; 64 * 1024],
            b"a".repeat(64),
            b"60000".to_vec(),
            b"12345".to_vec(),
            Vec::new(),
        ],
        // Unknown prepare outcomes may still have a real indexed remote record.
        applied: false,
        _reservation: reservation,
    };
    let address = prepared.args[7].as_ptr();
    for boundary in [
        ResponseWriteCompletion::Http1Chunked,
        ResponseWriteCompletion::Http1ContentLength,
        ResponseWriteCompletion::Http2EndStream,
    ] {
        let args = promotion_arguments(&prepared, boundary).unwrap();
        assert_eq!(args.len(), 11);
        assert_eq!(
            args.iter().map(Vec::len).sum::<usize>(),
            9 + 7 + 1 + 32 + 1 + 15 + 16 + 16 + 64 + boundary.label().len()
        );
        assert_eq!(args[7], b"prepare-original");
        assert_eq!(args[8], b"a".repeat(64));
        assert_eq!(args[10], boundary.label().as_bytes());
        assert_eq!(prepared.args[7].as_ptr(), address);
    }
    prepared.request_id = "other-request".into();
    assert!(promotion_arguments(&prepared, ResponseWriteCompletion::Http2EndStream).is_none());
    drop(prepared);
    assert!(store.inner.lock().accounted_bytes < 200_000);
}

#[cfg(unix)]
mod real {
    use super::*;
    use crate::shared_redis::RedisConfig;
    const EPOCH: &str = "0123456789abcdef0123456789abcdef";

    struct Fixture {
        client: Arc<SharedRedis>,
        keys: [String; 5],
    }
    fn scope() -> ExecutionScope {
        ExecutionScope::new(
            Instant::now() + Duration::from_secs(5),
            tokio_util::sync::CancellationToken::new(),
        )
    }
    fn status(value: &RedisValue) -> &str {
        let RedisValue::Array(values) = value else {
            panic!("protocol array")
        };
        bytes(&values[0]).unwrap()
    }
    impl Fixture {
        fn load() -> Self {
            let manifest: serde_json::Value = serde_json::from_slice(
                &std::fs::read(
                    std::env::var_os("HIROUTE_REDIS_FIXTURE_MANIFEST")
                        .expect("owned TLS Redis fixture manifest"),
                )
                .unwrap(),
            )
            .unwrap();
            let user = &manifest["users"]["gateway"];
            let mut config = RedisConfig::new(
                manifest["url"].as_str().unwrap().into(),
                user["username"].as_str().unwrap().into(),
                user["password_file"].as_str().unwrap().into(),
                manifest["tls"]["ca_file"].as_str().unwrap().into(),
                manifest["prefix"].as_str().unwrap().into(),
            );
            config.operation_timeout = Duration::from_secs(2);
            let client = SharedRedis::new(config).unwrap();
            let base = format!(
                "{}session:t31-delivery-{}",
                client.prefix(),
                nonce().unwrap()
            );
            Self {
                client,
                keys: ["main", "index", "barrier", "gap", "prepared"]
                    .map(|suffix| format!("{base}:{suffix}")),
            }
        }
        async fn admin(&self, source: &str, args: &[Vec<u8>]) -> RedisValue {
            self.client
                .eval(
                    &RedisScript::new(source),
                    &self.keys,
                    args,
                    "test-admin",
                    &scope(),
                )
                .await
                .unwrap()
        }
        async fn now(&self) -> u64 {
            let value = self.admin("local t=redis.call('TIME');return string.format('%.0f',tonumber(t[1])*1000+math.floor(tonumber(t[2])/1000))", &[]).await;
            bytes(&value).unwrap().parse().unwrap()
        }
        async fn clear(&self) {
            self.admin("return redis.call('UNLINK',unpack(KEYS))", &[])
                .await;
        }
        async fn candidate(&self) -> Vec<u8> {
            self.client
                .get(&self.keys[4], &scope())
                .await
                .unwrap()
                .unwrap()
        }
        async fn ttl(&self) -> i64 {
            let RedisValue::Integer(ttl) =
                self.admin("return redis.call('PTTL',KEYS[5])", &[]).await
            else {
                panic!("TTL")
            };
            ttl
        }
        async fn prepare(&self, base: u64, op: &str, gap: &str, ttl: u64) -> Vec<Vec<u8>> {
            let payload = format!(
                "{{\"phase\":\"prepared\",\"request\":\"request-original\",\"private\":\"candidate-{op}\"}}"
            );
            let args = [
                "workspace".to_owned(),
                "control".into(),
                "3".into(),
                EPOCH.into(),
                base.to_string(),
                "branch-original".into(),
                "request-original".into(),
                payload.clone(),
                digest(payload.as_bytes()),
                ttl.to_string(),
                (self.now().await + ttl.min(5000)).to_string(),
                gap.into(),
            ]
            .map(String::into_bytes)
            .to_vec();
            let result = self
                .client
                .eval(
                    &RedisScript::new(include_str!("prepared.lua")),
                    &self.keys,
                    &args,
                    op,
                    &scope(),
                )
                .await
                .unwrap();
            assert_eq!(status(&result), "prepared");
            args
        }
        fn promotion_args(args: &[Vec<u8>], op: &str, boundary: &str) -> Vec<Vec<u8>> {
            let mut result = args[..7].to_vec();
            result.extend([
                op.as_bytes().to_vec(),
                args[8].clone(),
                args[11].clone(),
                boundary.as_bytes().to_vec(),
            ]);
            result
        }
        async fn promote(&self, args: &[Vec<u8>], op: &str) -> RedisValue {
            self.client
                .eval(
                    &RedisScript::new(include_str!("delivery.lua")),
                    &self.keys,
                    args,
                    &format!("delivered:{op}"),
                    &scope(),
                )
                .await
                .unwrap()
        }
        async fn main(&self, revision: u64, consumed: &str) -> Vec<u8> {
            let payload = b"main-payload-original";
            let cell = serde_json::json!({"schema_version":"hiroute.gateway.agent-history-cell/v1",
                "workspace":"workspace","control_epoch":"control","key_epoch":"3","state_epoch":EPOCH,
                "revision":revision.to_string(),"payload":std::str::from_utf8(payload).unwrap(),"sha256":digest(payload),
                "ops":[{"base":revision.saturating_sub(1).to_string(),"revision":revision.to_string(),
                    "branch_id":"branch-original","gap_token":consumed}]});
            let encoded = serde_json::to_vec(&cell).unwrap();
            self.admin("redis.call('SADD',KEYS[2],KEYS[1]);return redis.call('SET',KEYS[1],ARGV[2],'PX',60000)", std::slice::from_ref(&encoded)).await;
            encoded
        }
        async fn gap(&self, gap: &str) {
            self.admin("redis.call('SADD',KEYS[2],KEYS[4]);return redis.call('SET',KEYS[4],ARGV[2],'PX',60000)", &[gap.as_bytes().to_vec()]).await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires a running owned TLS Redis fixture; does not establish a real HTTP hop"]
    async fn real_delivery_promotes_exact_candidate_once_without_changing_payload_ttl_or_main() {
        let fixture = Fixture::load();
        for boundary in [
            ResponseWriteCompletion::Http1Chunked,
            ResponseWriteCompletion::Http1ContentLength,
            ResponseWriteCompletion::Http2EndStream,
        ] {
            fixture.clear().await;
            let prepared = fixture.prepare(0, "original-prepare", "", 60_000).await;
            let before: serde_json::Value =
                serde_json::from_slice(&fixture.candidate().await).unwrap();
            let ttl_before = fixture.ttl().await;
            let args = Fixture::promotion_args(&prepared, "original-prepare", boundary.label());
            assert_eq!(
                status(&fixture.promote(&args, "original-prepare").await),
                "delivered"
            );
            let delivered = fixture.candidate().await;
            let after: serde_json::Value = serde_json::from_slice(&delivered).unwrap();
            assert_eq!(after["phase"], "delivered");
            assert_eq!(after["payload"], before["payload"]);
            assert_eq!(after["sha256"], before["sha256"]);
            assert_eq!(after["delivery"]["boundary"], boundary.label());
            assert_eq!(after["delivery"]["hop_only"], true);
            assert!(after["delivery"]["confirmed_at_ms"].as_u64().unwrap() > 0);
            assert!(
                fixture
                    .client
                    .get(&fixture.keys[0], &scope())
                    .await
                    .unwrap()
                    .is_none()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
            assert_eq!(
                status(&fixture.promote(&args, "original-prepare").await),
                "delivered"
            );
            assert_eq!(fixture.candidate().await, delivered);
            assert!(
                fixture.ttl().await < ttl_before,
                "duplicate cannot renew TTL"
            );
            let retry = fixture
                .client
                .eval(
                    &RedisScript::new(include_str!("prepared.lua")),
                    &fixture.keys,
                    &prepared,
                    "original-prepare",
                    &scope(),
                )
                .await
                .unwrap();
            assert_eq!(status(&retry), "prepared");
            assert_eq!(
                fixture.candidate().await,
                delivered,
                "late prepare must not downgrade delivered"
            );
            let mut wrong = args.clone();
            wrong[8] = b"b".repeat(64);
            assert_eq!(
                status(&fixture.promote(&wrong, "original-prepare").await),
                "conflict"
            );
            wrong = args.clone();
            wrong[10] = b"http2_enqueued".to_vec();
            assert_eq!(
                status(&fixture.promote(&wrong, "original-prepare").await),
                "bad_input"
            );
            wrong = args.clone();
            wrong[10] = if boundary == ResponseWriteCompletion::Http2EndStream {
                b"http1_content_length".to_vec()
            } else {
                b"http2_end_stream".to_vec()
            };
            assert_eq!(
                status(&fixture.promote(&wrong, "original-prepare").await),
                "op_conflict"
            );
            let main = fixture.main(1, "").await;
            assert_eq!(
                status(&fixture.promote(&args, "original-prepare").await),
                "delivered"
            );
            assert_eq!(
                fixture
                    .client
                    .get(&fixture.keys[0], &scope())
                    .await
                    .unwrap()
                    .unwrap(),
                main
            );
            let latest = fixture.prepare(1, "new-prepare", "", 60_000).await;
            assert_eq!(
                status(&fixture.promote(&args, "original-prepare").await),
                "conflict"
            );
            let latest = Fixture::promotion_args(&latest, "new-prepare", boundary.label());
            assert_eq!(
                status(&fixture.promote(&latest, "new-prepare").await),
                "delivered"
            );
            assert_eq!(
                fixture
                    .client
                    .get(&fixture.keys[0], &scope())
                    .await
                    .unwrap()
                    .unwrap(),
                main
            );
            fixture
                .client
                .set(
                    &fixture.keys[2],
                    b"barrier",
                    Duration::from_secs(60),
                    &scope(),
                )
                .await
                .unwrap();
            assert_eq!(
                status(&fixture.promote(&latest, "new-prepare").await),
                "deleted"
            );
        }
        fixture.clear().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires a running owned TLS Redis fixture; does not establish a real HTTP hop"]
    async fn real_delivery_accepts_only_matching_main_gap_consumption_and_rejects_stale_or_corrupt_state()
     {
        let fixture = Fixture::load();
        let prepared = fixture.prepare(0, "original-prepare", "", 60_000).await;
        let args = Fixture::promotion_args(&prepared, "original-prepare", "http2_end_stream");
        fixture.gap("other-execution").await;
        assert_eq!(
            status(&fixture.promote(&args, "original-prepare").await),
            "gap_conflict"
        );
        fixture.clear().await;
        fixture.gap("own-gap").await;
        let prepared = fixture.prepare(0, "own-prepare", "own-gap", 60_000).await;
        let args = Fixture::promotion_args(&prepared, "own-prepare", "http1_chunked_terminal");
        fixture
            .admin(
                "redis.call('DEL',KEYS[4]);return redis.call('SREM',KEYS[2],KEYS[4])",
                &[],
            )
            .await;
        assert_eq!(
            status(&fixture.promote(&args, "own-prepare").await),
            "gap_conflict"
        );
        fixture.main(1, "unrelated-gap").await;
        assert_eq!(
            status(&fixture.promote(&args, "own-prepare").await),
            "gap_conflict"
        );
        fixture.main(1, "own-gap").await;
        assert_eq!(
            status(&fixture.promote(&args, "own-prepare").await),
            "delivered"
        );
        fixture.main(2, "").await;
        assert_eq!(
            status(&fixture.promote(&args, "own-prepare").await),
            "conflict"
        );
        fixture.clear().await;
        let prepared = fixture.prepare(0, "indexed", "", 60_000).await;
        let args = Fixture::promotion_args(&prepared, "indexed", "http1_content_length");
        fixture
            .admin("return redis.call('SREM',KEYS[2],KEYS[5])", &[])
            .await;
        assert_eq!(
            status(&fixture.promote(&args, "indexed").await),
            "corrupt_index"
        );
        fixture.clear().await;
        let prepared = fixture.prepare(0, "expired", "", 40).await;
        let args = Fixture::promotion_args(&prepared, "expired", "http2_end_stream");
        tokio::time::sleep(Duration::from_millis(70)).await;
        assert_eq!(status(&fixture.promote(&args, "expired").await), "missing");
        assert!(
            fixture
                .client
                .get(&fixture.keys[4], &scope())
                .await
                .unwrap()
                .is_none()
        );
        fixture.clear().await;
    }
}
