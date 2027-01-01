use super::*;

fn text(value: &str) -> redis::Value {
    redis::Value::BulkString(value.as_bytes().to_vec())
}

fn account() -> Vec<redis::Value> {
    [
        "policy",
        "grant",
        "hiroute.management-quota-provision/v1",
        "1000",
        "770",
        "200",
        "30",
    ]
    .into_iter()
    .map(text)
    .chain([redis::Value::Nil])
    .collect()
}

fn read(fields: Vec<redis::Value>) -> Result<QuotaBalance, QuotaBalanceError> {
    decode(redis::Value::Array(fields), "policy", "grant", 1000)
}

#[test]
fn preserves_atomic_available_occupied_and_spent_without_double_subtraction() {
    let balance = read(account()).unwrap();
    assert_eq!(
        balance,
        QuotaBalance {
            available_micros: 770,
            occupied_micros: 200,
            spent_micros: 30
        }
    );
    let mut fields = account();
    fields[4] = text("-150");
    fields[6] = text("950");
    assert_eq!(read(fields).unwrap().available_micros, -150);
    let fields = [
        "policy",
        "grant",
        "hiroute.management-quota-provision/v1",
        "0",
        "0",
        "0",
        "0",
    ]
    .into_iter()
    .map(text)
    .chain([redis::Value::Nil])
    .collect();
    assert_eq!(
        decode(redis::Value::Array(fields), "policy", "grant", 0)
            .unwrap()
            .available_micros,
        0
    );
}

#[test]
fn rejects_missing_misbound_corrupt_and_nonconserving_accounts() {
    for (index, bad) in [
        (0, "other-policy"),
        (1, "other-grant"),
        (2, "other-schema"),
        (3, "999"),
        (4, "769"),
        (4, "1000000000001"),
        (4, "-2000000000001"),
        (4, "770.0"),
        (4, "+770"),
        (4, "0770"),
        (4, " 770"),
        (4, "NaN"),
        (5, "-0"),
        (5, "-1"),
        (5, "1000000000001"),
        (6, "-1"),
        (6, "3000000000001"),
        (6, "18446744073709551616"),
        (7, "0"),
    ] {
        let mut fields = account();
        fields[index] = text(bad);
        assert_eq!(
            read(fields),
            Err(QuotaBalanceError::InvalidAccount),
            "index={index} value={bad}"
        );
    }
    for index in 0..7 {
        let mut fields = account();
        fields[index] = redis::Value::Nil;
        assert_eq!(read(fields), Err(QuotaBalanceError::InvalidAccount));
    }
    assert_eq!(
        read(vec![redis::Value::Nil; 8]),
        Err(QuotaBalanceError::InvalidAccount)
    );
    assert_eq!(read(vec![]), Err(QuotaBalanceError::InvalidAccount));
    assert_eq!(
        decode(redis::Value::Nil, "policy", "grant", 1000),
        Err(QuotaBalanceError::InvalidAccount)
    );
}

#[test]
fn imported_accounts_reuse_the_same_live_conservation_rule() {
    let mut fields = account();
    fields[2] = text("hiroute.offline-quota-opening/v1");
    assert_eq!(read(fields).unwrap().spent_micros, 30);
    let mut fields = account();
    fields[7] = text("1");
    assert_eq!(read(fields), Err(QuotaBalanceError::ReconciliationRequired));
}

#[test]
fn preserves_gateway_settlement_post_state_beyond_admission_bounds() {
    let fields = [
        "policy",
        "grant",
        "hiroute.management-quota-provision/v1",
        "1000000000000",
        "-2000000000000",
        "0",
        "3000000000000",
    ]
    .into_iter()
    .map(text)
    .chain([redis::Value::Nil])
    .collect();
    assert_eq!(
        decode(
            redis::Value::Array(fields),
            "policy",
            "grant",
            1_000_000_000_000
        )
        .unwrap(),
        QuotaBalance {
            available_micros: -2_000_000_000_000,
            occupied_micros: 0,
            spent_micros: 3_000_000_000_000
        }
    );
}

#[test]
fn validates_redis_clock_bytes_without_overflow_or_fractional_rounding() {
    assert_eq!(
        server_time_ms(redis::Value::Array(vec![
            text("2000000000"),
            text("999999")
        ])),
        Ok(2_000_000_000_999)
    );
    for parts in [
        vec![],
        vec![text("1")],
        vec![text("-1"), text("0")],
        vec![text("1"), text("1000000")],
        vec![text("9223372036854775807"), text("0")],
    ] {
        assert_eq!(
            server_time_ms(redis::Value::Array(parts)),
            Err(QuotaBalanceError::InvalidAccount)
        );
    }
    assert!(!digest("sha256:ABC"));
    assert!(digest(&format!("sha256:{}", "a".repeat(64))));
}

#[test]
fn pipelined_observation_checks_retention_and_live_expiry() {
    let fields = redis::Value::Array(account());
    let time = redis::Value::Array(vec![text("10"), text("500000")]);
    let live =
        |ttl| redis::Value::Array(vec![fields.clone(), redis::Value::Int(ttl), time.clone()]);
    assert_eq!(
        account_observation(live(-1), Some(10_501)),
        Ok(fields.clone())
    );
    assert_eq!(
        account_observation(live(-1), Some(10_500)),
        Err(QuotaBalanceError::InvalidAccount)
    );
    for ttl in [-2, 0, 60_000] {
        assert_eq!(
            account_observation(live(ttl), Some(10_501)),
            Err(QuotaBalanceError::InvalidAccount)
        );
    }
    let historical = redis::Value::Array(vec![fields.clone(), redis::Value::Int(-1)]);
    assert_eq!(
        account_observation(historical.clone(), None),
        Ok(fields.clone())
    );
    for (reply, expiry) in [
        (historical, Some(10_501)),
        (live(-1), None),
        (redis::Value::Nil, None),
        (redis::Value::Array(vec![]), None),
        (
            redis::Value::Array(vec![
                redis::Value::Nil,
                redis::Value::Int(-1),
                redis::Value::Nil,
            ]),
            Some(10_501),
        ),
    ] {
        assert_eq!(
            account_observation(reply, expiry),
            Err(QuotaBalanceError::InvalidAccount)
        );
    }
}

#[tokio::test]
#[ignore = "requires an exclusive owned TLS Redis fixture manifest"]
async fn real_tls_account_read_rejects_missing_expired_misbound_and_acl_denied() {
    use super::super::RedisConfig;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
    use tokio_util::sync::CancellationToken;

    let path = std::env::var_os("HIROUTE_REDIS_FIXTURE_MANIFEST").unwrap();
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let config = |role: &str| {
        let user = &manifest["users"][role];
        let mut config = RedisConfig::new(
            manifest["url"].as_str().unwrap().into(),
            user["username"].as_str().unwrap().into(),
            user["password_file"].as_str().unwrap().into(),
            manifest["tls"]["ca_file"].as_str().unwrap().into(),
            manifest["prefix"].as_str().unwrap().into(),
        );
        config.operation_timeout = Duration::from_secs(2);
        config
    };
    let shared = SharedRedis::new(config("gateway")).unwrap();
    let reader = RedisQuotaBalanceReader::new(shared.clone());
    let mut admin = config("operator")
        .client()
        .await
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    let workspace = WorkspaceId::default();
    let budget: KeySpendingBudgetV1 = serde_json::from_value(serde_json::json!({
        "definition": {"budget_id": format!("reader-fixture-{}", std::process::id()),
            "revision": 1, "display_name": "Fixture", "policy": {
                "currency": "USD", "amount_micros": 1000, "renewal": null}},
        "budget_epoch": 1, "period_id": "period-1",
        "expires_at_unix_ms": SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64 + 60_000,
    })).unwrap();
    let grant = format!("sha256:{}", "a".repeat(64));
    let scope = ExecutionScope::new(
        Instant::now() + Duration::from_secs(20),
        CancellationToken::new(),
    );
    let key = format!(
        "{}quota:{}",
        shared.prefix(),
        budget.ledger_address(workspace.as_str(), "epoch-1")
    );
    redis::cmd("UNLINK")
        .arg(&key)
        .query_async::<u64>(&mut admin)
        .await
        .unwrap();
    assert_eq!(
        reader
            .read(&workspace, "epoch-1", &budget, &grant, 1000, &scope)
            .await,
        Err(QuotaBalanceError::InvalidAccount)
    );
    let policy = budget.ledger_policy_digest().unwrap();
    redis::cmd("HSET")
        .arg(&key)
        .arg(&[
            ("policy", policy.as_str()),
            ("grant_digest", grant.as_str()),
            ("provision_schema", "hiroute.management-quota-provision/v1"),
            ("opening_micros", "1000"),
            ("available", "770"),
            ("occupied", "200"),
            ("spent", "30"),
        ])
        .query_async::<u64>(&mut admin)
        .await
        .unwrap();
    let before: std::collections::BTreeMap<String, String> = redis::cmd("HGETALL")
        .arg(&key)
        .query_async(&mut admin)
        .await
        .unwrap();
    assert_eq!(
        reader
            .read(&workspace, "epoch-1", &budget, &grant, 1000, &scope)
            .await
            .unwrap()
            .available_micros,
        770
    );
    assert_eq!(shared.diagnostics().connections, 1);
    assert_eq!(
        reader
            .read(
                &workspace,
                "epoch-1",
                &budget,
                &format!("sha256:{}", "b".repeat(64)),
                1000,
                &scope
            )
            .await,
        Err(QuotaBalanceError::InvalidAccount)
    );
    let mut changed = budget.clone();
    changed.budget_epoch = 2;
    assert_eq!(
        reader
            .read(&workspace, "epoch-1", &changed, &grant, 1000, &scope)
            .await,
        Err(QuotaBalanceError::InvalidAccount)
    );
    let denied = RedisQuotaBalanceReader::new(SharedRedis::new(config("management")).unwrap());
    assert_eq!(
        denied
            .read(&workspace, "epoch-1", &budget, &grant, 1000, &scope)
            .await,
        Err(QuotaBalanceError::Unavailable)
    );
    let after: std::collections::BTreeMap<String, String> = redis::cmd("HGETALL")
        .arg(&key)
        .query_async(&mut admin)
        .await
        .unwrap();
    assert_eq!(
        before, after,
        "all reader paths must preserve the account bytes"
    );
    redis::cmd("PEXPIRE")
        .arg(&key)
        .arg(60_000)
        .query_async::<u64>(&mut admin)
        .await
        .unwrap();
    assert_eq!(
        reader
            .read(&workspace, "epoch-1", &budget, &grant, 1000, &scope)
            .await,
        Err(QuotaBalanceError::InvalidAccount)
    );
    redis::cmd("PERSIST")
        .arg(&key)
        .query_async::<u64>(&mut admin)
        .await
        .unwrap();
    let mut expired = budget.clone();
    expired.expires_at_unix_ms = 1;
    redis::cmd("HSET")
        .arg(&key)
        .arg("policy")
        .arg(expired.ledger_policy_digest().unwrap().as_str())
        .query_async::<u64>(&mut admin)
        .await
        .unwrap();
    assert_eq!(
        reader
            .read(&workspace, "epoch-1", &expired, &grant, 1000, &scope)
            .await,
        Err(QuotaBalanceError::InvalidAccount)
    );
    assert_eq!(
        reader
            .read_historical(&workspace, "epoch-1", &expired, &grant, 1000, &scope)
            .await
            .unwrap()
            .spent_micros,
        30
    );
    assert_eq!(
        reader
            .read_historical(&workspace, "epoch-1", &expired, &grant, 999, &scope)
            .await,
        Err(QuotaBalanceError::InvalidAccount)
    );
    redis::cmd("PEXPIRE")
        .arg(&key)
        .arg(60_000)
        .query_async::<u64>(&mut admin)
        .await
        .unwrap();
    assert_eq!(
        reader
            .read_historical(&workspace, "epoch-1", &expired, &grant, 1000, &scope)
            .await,
        Err(QuotaBalanceError::InvalidAccount)
    );
    redis::cmd("UNLINK")
        .arg(&key)
        .query_async::<u64>(&mut admin)
        .await
        .unwrap();
}
