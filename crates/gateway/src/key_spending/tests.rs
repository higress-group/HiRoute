use super::*;
#[test]
fn workspace_recovery_epoch_and_period_do_not_share_accounts() {
    let key = digest(&["workspace", "epoch", "budget", "period"]);
    for parts in [
        ["other", "epoch", "budget", "period"],
        ["workspace", "other", "budget", "period"],
        ["workspace", "epoch", "budget", "other"],
    ] {
        assert_ne!(key, digest(&parts));
    }
}

use hiroute_domain::*;
fn estimate(source: &str) -> KeySpendEstimateV1 {
    let digest = CanonicalDigest::of_bytes(b"key-budget-test");
    let mut quote = FrozenPriceQuoteV1 {
        generation_ref: None,
        exact_target: PriceTargetV1 {
            workspace_id: WorkspaceId::default(),
            source_id: source.into(),
            source_identity_digest: digest.clone(),
            model_identity: PriceModelIdentityV1::LocalModel("model/one".into()),
            currency: "USD".into(),
            valuation_kind: PriceValuationKindV1::UsageEstimate,
        },
        actual_source_ref: source.into(),
        actual_offer_ref: None,
        reference_model_offer_ref: None,
        valuation_kind: PriceValuationKindV1::UsageEstimate,
        currency: "USD".into(),
        unit: PriceUnitV1::MicrosPerMillionTokens,
        rates: TokenRatesV1 {
            input_uncached: TokenRateV1::known(1_000_000),
            output: TokenRateV1::known(2_000_000),
            cache_read: TokenRateV1::known(100_000),
            cache_write: TokenRateV1::known(1_250_000),
        },
        origin: PriceOriginV1::Manual,
        applied_override_refs: vec![],
        selected_rule_refs: vec![],
        attempt_execution_at: 1,
        applied_schedule: None,
        billing_context: PriceBillingContextV1::StandardTokens,
        unknown_reasons: vec![],
        quote_digest: digest,
    };
    quote.quote_digest = quote.computed_digest().unwrap();
    KeySpendEstimateV1 {
        input_price_tiers: vec![],
        pricing: ExecutionPricingEvidenceV1 {
            schema_version: EXECUTION_PRICING_SCHEMA_V1.into(),
            request_generation: None,
            captured_at_ms: 1000,
            attempt_execution_at_ms: 1000,
            quote: Some(quote),
            reference_quote: None,
            unknown_reason: None,
            usage_semantics: UsageSemanticsV1 {
                frame_kind: UsageFrameKindV1::Cumulative,
                input: InputUsageMeaningV1::IncludesExclusiveCache,
                output: OutputUsageMeaningV1::IncludesReasoning,
                cache_buckets_exclusive: true,
            },
        },
        input_bound: 100,
        output_bound: 100,
    }
}
fn scope() -> ExecutionScope {
    ExecutionScope::new(
        std::time::Instant::now() + std::time::Duration::from_secs(5),
        tokio_util::sync::CancellationToken::new(),
    )
}
fn fixture() -> Arc<SharedRedis> {
    let path =
        std::env::var("HIROUTE_REDIS_FIXTURE_MANIFEST").expect("isolated real TLS Redis manifest");
    let m: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    SharedRedis::new(crate::shared_redis::RedisConfig::new(
        m["url"].as_str().unwrap().into(),
        m["users"]["gateway"]["username"].as_str().unwrap().into(),
        m["users"]["gateway"]["password_file"]
            .as_str()
            .unwrap()
            .into(),
        m["tls"]["ca_file"].as_str().unwrap().into(),
        m["prefix"].as_str().unwrap().into(),
    ))
    .unwrap()
}
fn configuration() -> Snapshot {
    Snapshot {
        schema_version: SCHEMA.into(),
        budgets: vec![Budget {
            definition: KeyBudgetDefinitionV1 {
                budget_id: "budget/fixture".into(),
                revision: 1,
                display_name: "Synthetic quota".into(),
                policy: KeyBudgetPolicyV1 {
                    currency: "USD".into(),
                    amount_micros: 325,
                    renewal: None,
                },
            },
            budget_epoch: 1,
            period_id: "period/fixture".into(),
            expires_at_unix_ms: u64::MAX / 1000,
        }],
        bindings: vec![Binding {
            key_id: "key/fixture".into(),
            generation: 1,
            source_id: "source/fixture".into(),
            budget_id: "budget/fixture".into(),
        }],
    }
}
async fn value(redis: &Arc<SharedRedis>, key: &str, field: &str) -> RedisValue {
    redis
        .eval(
            &RedisScript::new("return redis.call('HGET',KEYS[1],ARGV[2])"),
            &[key.into()],
            &[field.as_bytes().to_vec()],
            "read",
            &scope(),
        )
        .await
        .unwrap()
}

async fn assert_unsent_rejected(authority: &Authority, id: &str, redis: &Arc<SharedRedis>) {
    let keys = authority.keys(authority.locator(id).unwrap(), id, redis);
    let fields = [
        (0, "available"),
        (0, "occupied"),
        (1, "state"),
        (1, "settlement"),
    ];
    let mut before = Vec::new();
    for (key, field) in fields {
        before.push(value(redis, &keys[key], field).await);
    }
    assert!(
        authority
            .settle(id, &KeySpendSettlementV1::Unsent, &scope())
            .await
            .is_err()
    );
    for ((key, field), expected) in fields.into_iter().zip(before) {
        assert_eq!(value(redis, &keys[key], field).await, expected, "{field}");
    }
}

async fn cleanup(redis: &Arc<SharedRedis>, keys: &[String]) {
    let script = RedisScript::new(
        "local members=redis.call('SMEMBERS',KEYS[4]);for _,key in ipairs(members) do redis.call('DEL',key) end; return redis.call('DEL',KEYS[1],KEYS[3],KEYS[4])",
    );
    redis
        .eval(&script, keys, &[], "cleanup", &scope())
        .await
        .unwrap();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an isolated running TLS Redis fixture"]
async fn real_atomic_quota_last_credit_unsent_unknown_and_late_settlement() {
    let redis = fixture();
    let epoch = format!("test-{:?}", std::time::SystemTime::now());
    let first = Authority::new(configuration(), "workspace", &epoch, Some(redis.clone())).unwrap();
    let second = Authority::new(configuration(), "workspace", &epoch, Some(fixture())).unwrap();
    let a = first.reservation_id("key/fixture").unwrap();
    let b = second.reservation_id("key/fixture").unwrap();
    let account = first.locator(&a).unwrap();
    let keys = first.keys(account, &a, &redis);
    // A Gateway is never permitted to manufacture a missing ledger balance.
    let quote = estimate("source/fixture");
    assert_eq!(quote.upper_bound_micros(), Some(325));
    assert!(matches!(
        first
            .reserve(&a, "key/fixture", 1, Some(&quote), &scope())
            .await,
        Err(KeyBudgetGateErrorV1::Authority(_))
    ));
    redis.eval(&RedisScript::new("redis.call('HSET',KEYS[1],'policy',ARGV[2],'available','325','occupied','0','spent','0');return 1"),
        &[keys[0].clone()],&[account.policy.as_bytes().to_vec()],"management-seed",&scope()).await.unwrap();
    let sa = scope().with_spending_request_id(Some("request-a"));
    let sb = scope().with_spending_request_id(Some("request-b"));
    let (ra, rb) = tokio::join!(
        first.reserve(&a, "key/fixture", 1, Some(&quote), &sa),
        second.reserve(&b, "key/fixture", 1, Some(&quote), &sb)
    );
    assert_ne!(
        ra.is_ok(),
        rb.is_ok(),
        "only one instance reserves the last bound"
    );
    let (owner, id) = if ra.is_ok() {
        (&first, &a)
    } else {
        (&second, &b)
    };
    let reserved_key = first.keys(account, id, &redis)[1].clone();
    assert_eq!(
        value(&redis, &reserved_key, "request_id").await,
        RedisValue::Bytes(if id == &a {
            b"request-a".to_vec()
        } else {
            b"request-b".to_vec()
        })
    );
    owner.mark_sent(id, &scope()).await.unwrap();
    owner.mark_sent(id, &scope()).await.unwrap();
    owner
        .settle(id, &KeySpendSettlementV1::Unknown, &scope())
        .await
        .unwrap();
    assert_unsent_rejected(owner, id, &redis).await;
    let other = first.reservation_id("key/fixture").unwrap();
    assert!(matches!(
        first
            .reserve(&other, "key/fixture", 1, Some(&quote), &scope())
            .await,
        Err(KeyBudgetGateErrorV1::Exhausted)
    ));
    let reservation = first.keys(account, id, &redis)[1].clone();
    assert_eq!(
        value(&redis, &reservation, "state").await,
        RedisValue::Bytes(b"unknown".to_vec())
    );
    // Even an expired lease cannot release sent/Unknown occupancy.
    redis.eval(&RedisScript::new("redis.call('HSET',KEYS[2],'lease_until_ms','1');return redis.call('ZADD',KEYS[3],1,KEYS[2])"),
        &first.keys(account,id,&redis),&[],"expire",&scope()).await.unwrap();
    assert!(matches!(
        first
            .reserve(&other, "key/fixture", 1, Some(&quote), &scope())
            .await,
        Err(KeyBudgetGateErrorV1::Exhausted)
    ));
    let usage = KeySpendSettlementV1::Usage {
        usage: KeySpendUsageV1 {
            input_tokens: Some(1),
            output_tokens: Some(1),
            cache_read_tokens: Some(0),
            cache_write_tokens: Some(0),
            reasoning_tokens: Some(0),
        },
    };
    owner.settle(id, &usage, &scope()).await.unwrap();
    owner.settle(id, &usage, &scope()).await.unwrap();
    assert_eq!(
        value(&redis, &keys[0], "occupied").await,
        RedisValue::Bytes(b"0".to_vec())
    );
    assert_eq!(
        value(&redis, &keys[0], "spent").await,
        RedisValue::Bytes(b"3".to_vec())
    );
    assert!(
        owner
            .settle(id, &KeySpendSettlementV1::Unsent, &scope())
            .await
            .is_err()
    );
    let mut small = quote.clone();
    small.input_bound = 1;
    small.output_bound = 1;
    let unsent = first.reservation_id("key/fixture").unwrap();
    first
        .reserve(&unsent, "key/fixture", 1, Some(&small), &scope())
        .await
        .unwrap();
    first
        .settle(&unsent, &KeySpendSettlementV1::Unsent, &scope())
        .await
        .unwrap();
    first
        .settle(&unsent, &KeySpendSettlementV1::Unsent, &scope())
        .await
        .unwrap();
    assert!(first.mark_sent(&unsent, &scope()).await.is_err());
    assert!(
        first
            .reserve(&unsent, "key/fixture", 1, Some(&small), &scope())
            .await
            .is_err()
    );
    let cancelled = first.reservation_id("key/fixture").unwrap();
    first
        .settle(&cancelled, &KeySpendSettlementV1::Unsent, &scope())
        .await
        .unwrap();
    assert!(
        first
            .reserve(&cancelled, "key/fixture", 1, Some(&small), &scope())
            .await
            .is_err()
    );
    let expired = first.reservation_id("key/fixture").unwrap();
    first
        .reserve(&expired, "key/fixture", 1, Some(&small), &scope())
        .await
        .unwrap();
    let expired_keys = first.keys(account, &expired, &redis);
    redis
        .eval(
            &RedisScript::new("redis.call('HSET',KEYS[2],'lease_until_ms','1');return 1"),
            &expired_keys,
            &[],
            "expire",
            &scope(),
        )
        .await
        .unwrap();
    assert!(first.mark_sent(&expired, &scope()).await.is_err());
    assert_eq!(
        value(&redis, &keys[0], "available").await,
        RedisValue::Bytes(b"322".to_vec())
    );
    // Existing Local semantics admit a fully priced free request at zero
    // balance; an unpriced pending request at zero balance is still rejected.
    redis
        .eval(
            &RedisScript::new("return redis.call('HSET',KEYS[1],'available','0','spent','325')"),
            &[keys[0].clone()],
            &[],
            "zero",
            &scope(),
        )
        .await
        .unwrap();
    let mut free = small.clone();
    let q = free.pricing.quote.as_mut().unwrap();
    q.rates = TokenRatesV1 {
        input_uncached: TokenRateV1::known(0),
        output: TokenRateV1::known(0),
        cache_read: TokenRateV1::known(0),
        cache_write: TokenRateV1::known(0),
    };
    q.quote_digest = q.computed_digest().unwrap();
    assert_eq!(free.upper_bound_micros(), Some(0));
    let free_id = first.reservation_id("key/fixture").unwrap();
    first
        .reserve(&free_id, "key/fixture", 1, Some(&free), &scope())
        .await
        .unwrap();
    first
        .settle(&free_id, &KeySpendSettlementV1::Unsent, &scope())
        .await
        .unwrap();
    let unpriced = first.reservation_id("key/fixture").unwrap();
    assert!(matches!(
        first
            .reserve(&unpriced, "key/fixture", 1, None, &scope())
            .await,
        Err(KeyBudgetGateErrorV1::Exhausted)
    ));
    redis
        .eval(
            &RedisScript::new("return redis.call('HSET',KEYS[1],'available','322','spent','3')"),
            &[keys[0].clone()],
            &[],
            "restore",
            &scope(),
        )
        .await
        .unwrap();
    let overrun = first.reservation_id("key/fixture").unwrap();
    first
        .reserve(&overrun, "key/fixture", 1, Some(&small), &scope())
        .await
        .unwrap();
    first.mark_sent(&overrun, &scope()).await.unwrap();
    let large = KeySpendSettlementV1::Usage {
        usage: KeySpendUsageV1 {
            input_tokens: Some(MAX_KEY_BUDGET_MICROS + 1),
            output_tokens: Some(0),
            cache_read_tokens: Some(0),
            cache_write_tokens: Some(0),
            reasoning_tokens: Some(0),
        },
    };
    first.settle(&overrun, &large, &scope()).await.unwrap();
    assert_unsent_rejected(&first, &overrun, &redis).await;
    first
        .settle(&overrun, &KeySpendSettlementV1::Unknown, &scope())
        .await
        .unwrap();
    first.settle(&overrun, &large, &scope()).await.unwrap();
    let fresh = first.reservation_id("key/fixture").unwrap();
    assert!(matches!(
        first
            .reserve(&fresh, "key/fixture", 1, Some(&small), &scope())
            .await,
        Err(KeyBudgetGateErrorV1::Exhausted)
    ));
    let overrun_key = first.keys(account, &overrun, &redis)[1].clone();
    assert_eq!(
        value(&redis, &overrun_key, "known_charge_micros").await,
        RedisValue::Bytes(b"1000000000001".to_vec())
    );
    cleanup(&redis, &keys).await;
}

#[tokio::test]
#[ignore = "requires an isolated running TLS Redis fixture"]
async fn real_overdraw_keeps_replays_and_other_in_flight_settlements_live() {
    use crate::shared_redis::quota_balance::{QuotaBalance, RedisQuotaBalanceReader};

    let max = MAX_KEY_BUDGET_MICROS;
    let redis = fixture();
    let workspace = WorkspaceId::default();
    let epoch = format!("test-{:?}", std::time::SystemTime::now());
    let mut snapshot = configuration();
    snapshot.budgets[0].definition.policy.amount_micros = max;
    snapshot.budgets[0].expires_at_unix_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
        + 60_000;
    let budget = snapshot.budgets[0].clone();
    let authority =
        Authority::new(snapshot, workspace.as_str(), &epoch, Some(redis.clone())).unwrap();
    let first = authority.reservation_id("key/fixture").unwrap();
    let second = authority.reservation_id("key/fixture").unwrap();
    let unsent = authority.reservation_id("key/fixture").unwrap();
    let account = authority.locator(&first).unwrap();
    let keys = authority.keys(account, &first, &redis);
    let grant = format!("sha256:{}", "a".repeat(64));
    let mut quote = estimate("source/fixture");
    quote.input_bound = 1;
    quote.output_bound = 0;
    let frozen = quote.pricing.quote.as_mut().unwrap();
    frozen.rates.output = TokenRateV1::known(0);
    frozen.rates.cache_write = TokenRateV1::known(0);
    frozen.quote_digest = frozen.computed_digest().unwrap();
    assert_eq!(quote.upper_bound_micros(), Some(1));
    redis
        .eval(
            &RedisScript::new("return redis.call('HSET',KEYS[1],'policy',ARGV[2],'grant_digest',ARGV[3],'provision_schema','hiroute.management-quota-provision/v1','opening_micros',ARGV[4],'available',ARGV[4],'occupied','0','spent','0')"),
            &keys,
            &[account.policy.as_bytes().to_vec(), grant.as_bytes().to_vec(), max.to_string().into_bytes()],
            "management-seed",
            &scope(),
        )
        .await
        .unwrap();
    for id in [&first, &second, &unsent] {
        authority
            .reserve(id, "key/fixture", 1, Some(&quote), &scope())
            .await
            .unwrap();
        authority.mark_sent(id, &scope()).await.unwrap();
    }
    // Model earlier completed usage before closing these three in-flight holds.
    // The tuple still conserves the original grant: -MAX + 3 + (2*MAX - 3).
    redis
        .eval(
            &RedisScript::new(
                "return redis.call('HSET',KEYS[1],'available',ARGV[2],'spent',ARGV[3])",
            ),
            &keys,
            &[
                format!("-{max}").into_bytes(),
                (2 * max - 3).to_string().into_bytes(),
            ],
            "previous-usage",
            &scope(),
        )
        .await
        .unwrap();
    let usage = KeySpendSettlementV1::Usage {
        usage: KeySpendUsageV1 {
            input_tokens: Some(max),
            output_tokens: Some(0),
            cache_read_tokens: Some(0),
            cache_write_tokens: Some(0),
            reasoning_tokens: Some(0),
        },
    };
    authority.settle(&first, &usage, &scope()).await.unwrap();
    authority.settle(&first, &usage, &scope()).await.unwrap();
    authority.settle(&second, &usage, &scope()).await.unwrap();
    authority.settle(&second, &usage, &scope()).await.unwrap();
    for _ in 0..2 {
        authority
            .settle(&unsent, &KeySpendSettlementV1::Unsent, &scope())
            .await
            .unwrap();
    }
    let balance = RedisQuotaBalanceReader::new(redis.clone())
        .read(&workspace, &epoch, &budget, &grant, max, &scope())
        .await
        .unwrap();
    assert_eq!(
        balance,
        QuotaBalance {
            available_micros: -3 * max as i64 + 3,
            occupied_micros: 0,
            spent_micros: 4 * max - 3,
        }
    );
    let fresh = authority.reservation_id("key/fixture").unwrap();
    assert!(matches!(
        authority
            .reserve(&fresh, "key/fixture", 1, Some(&quote), &scope())
            .await,
        Err(KeyBudgetGateErrorV1::Exhausted)
    ));
    // The zero-priced exemption does not expand with the settlement range.
    assert_eq!(
        authority
            .apply(&fresh, "reserve", 0, true, "", "", "", 0, &scope())
            .await
            .unwrap(),
        -2
    );
    cleanup(&redis, &keys).await;
}

#[tokio::test]
#[ignore = "requires an isolated running TLS Redis fixture"]
async fn real_expired_period_blocks_reserve_and_send_but_preserves_settlement() {
    let redis = fixture();
    let epoch = format!("test-{:?}", std::time::SystemTime::now());
    let mut snapshot = configuration();
    snapshot.budgets[0].expires_at_unix_ms = 1;
    let authority = Authority::new(snapshot, "workspace", &epoch, Some(redis.clone())).unwrap();
    let sent = authority.reservation_id("key/fixture").unwrap();
    let reserved = authority.reservation_id("key/fixture").unwrap();
    let fresh = authority.reservation_id("key/fixture").unwrap();
    let account = authority.locator(&sent).unwrap();
    let keys = authority.keys(account, &sent, &redis);
    let reserved_keys = authority.keys(account, &reserved, &redis);
    let mut quote = estimate("source/fixture");
    quote.input_bound = 1;
    quote.output_bound = 1;
    let encoded = serde_json::to_vec(&Some(&quote)).unwrap();
    // Retained holds from before expiry remain in the original account. Seed
    // them directly so Redis TIME controls the test without a timing race.
    redis
        .eval(
            &RedisScript::new("redis.call('HSET',KEYS[1],'policy',ARGV[2],'available','319','occupied','6','spent','0'); for i=2,3 do redis.call('HSET',KEYS[i],'policy',ARGV[2],'state',i==2 and 'sent' or 'reserved','amount','3','estimate',ARGV[3],'lease_until_ms','9007199254740991');redis.call('SADD',KEYS[4],KEYS[i]) end; return 1"),
            &[keys[0].clone(), keys[1].clone(), reserved_keys[1].clone(), keys[3].clone()],
            &[account.policy.as_bytes().to_vec(), encoded],
            "retained-holds",
            &scope(),
        )
        .await
        .unwrap();
    for estimate in [Some(&quote), None] {
        assert!(matches!(
            authority
                .reserve(&fresh, "key/fixture", 1, estimate, &scope())
                .await,
            Err(KeyBudgetGateErrorV1::Authority(_))
        ));
    }
    assert_eq!(
        authority
            .apply(&fresh, "reserve", 0, true, "", "", "", 0, &scope())
            .await
            .unwrap(),
        -1,
        "zero-priced admission cannot bypass period expiry"
    );
    // This includes an idempotent mark-sent retry and an unsent reservation.
    assert!(authority.mark_sent(&sent, &scope()).await.is_err());
    assert!(authority.mark_sent(&reserved, &scope()).await.is_err());
    assert_eq!(
        value(&redis, &keys[0], "available").await,
        RedisValue::Bytes(b"319".to_vec())
    );
    assert_eq!(
        value(&redis, &keys[0], "occupied").await,
        RedisValue::Bytes(b"6".to_vec())
    );
    assert_eq!(
        value(&redis, &keys[0], "spent").await,
        RedisValue::Bytes(b"0".to_vec())
    );
    assert_eq!(
        value(&redis, &reserved_keys[1], "state").await,
        RedisValue::Bytes(b"reserved".to_vec())
    );
    authority
        .settle(&sent, &KeySpendSettlementV1::Unknown, &scope())
        .await
        .unwrap();
    let usage = KeySpendSettlementV1::Usage {
        usage: KeySpendUsageV1 {
            input_tokens: Some(1),
            output_tokens: Some(1),
            cache_read_tokens: Some(0),
            cache_write_tokens: Some(0),
            reasoning_tokens: Some(0),
        },
    };
    authority.settle(&sent, &usage, &scope()).await.unwrap();
    authority.settle(&sent, &usage, &scope()).await.unwrap();
    authority
        .settle(&reserved, &KeySpendSettlementV1::Unsent, &scope())
        .await
        .unwrap();
    assert_eq!(
        value(&redis, &keys[0], "available").await,
        RedisValue::Bytes(b"322".to_vec())
    );
    assert_eq!(
        value(&redis, &keys[0], "occupied").await,
        RedisValue::Bytes(b"0".to_vec())
    );
    assert_eq!(
        value(&redis, &keys[0], "spent").await,
        RedisValue::Bytes(b"3".to_vec())
    );
    cleanup(&redis, &keys).await;
}
