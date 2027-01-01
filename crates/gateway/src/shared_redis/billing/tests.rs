use super::*;
use redis::Value;

fn s(value: &str) -> Value {
    Value::BulkString(value.as_bytes().to_vec())
}

fn message(fields: Value) -> Value {
    Value::Array(vec![s("12-3"), fields])
}

#[test]
fn decode_resp2_and_resp3_preserves_event_bytes() {
    let payload = vec![0, 1, 2, 255];
    for resp3 in [false, true] {
        let fields = vec![(s("event"), Value::BulkString(payload.clone()))];
        let fields = if resp3 {
            Value::Map(fields)
        } else {
            Value::Array(fields.into_iter().flat_map(|(k, v)| [k, v]).collect())
        };
        let entries = Value::Array(vec![message(fields)]);
        let reply = if resp3 {
            Value::Map(vec![(s("key"), entries)])
        } else {
            Value::Array(vec![Value::Array(vec![s("key"), entries])])
        };
        let result = decode::read(reply, "key").unwrap();
        assert_eq!(
            result[0],
            BillingMessage {
                id: "12-3".into(),
                payload: payload.clone(),
                valid: true
            }
        );
        assert!(!format!("{:?}", result[0]).contains("255"));
    }
    assert!(decode::read(Value::Nil, "key").unwrap().is_empty());
}

#[test]
fn malformed_fields_remain_deliverable_for_quarantine() {
    for fields in [
        Value::Nil,
        Value::Array(vec![s("other"), s("data")]),
        Value::Array(vec![s("event"), s("first"), s("event"), s("second")]),
    ] {
        let reply = Value::Map(vec![(s("key"), Value::Array(vec![message(fields)]))]);
        let result = decode::read(reply, "key").unwrap();
        assert_eq!(result[0].id, "12-3");
        assert!(!result[0].valid);
    }
}

#[test]
fn claim_reports_deleted_pending_entries_even_without_messages() {
    let reply = Value::Array(vec![
        s("42-0"),
        Value::Array(vec![]),
        Value::Array(vec![s("10-1")]),
    ]);
    let result = decode::claim(reply).unwrap();
    assert_eq!(result.cursor, "42-0");
    assert_eq!(result.deleted, ["10-1"]);
    assert!(result.messages.is_empty());
    assert!(decode::claim(Value::Array(vec![s("0-0"), Value::Array(vec![])])).is_err());
}

#[test]
fn identifiers_and_cross_stream_response_are_checked() {
    for id in ["0-0", "1-123", "18446744073709551615-0"] {
        assert!(decode::valid_id(id));
    }
    for id in [
        "",
        "-1",
        "1",
        "1-",
        "-1-0",
        "1-2-3",
        "18446744073709551616-0",
    ] {
        assert!(!decode::valid_id(id));
    }
    assert!(validate_consumer("", 1).is_err());
    assert!(validate_consumer("a\nb", 1).is_err());
    assert!(validate_consumer("a", 0).is_err());
    assert!(decode::read(Value::Map(vec![(s("other"), Value::Array(vec![]))]), "key").is_err());
}

#[tokio::test]
#[ignore = "requires an owned single-primary TLS Redis 7.2+ AOF fixture"]
async fn real_single_primary_fails_closed_and_pending_takeover_retains_entries() {
    use std::path::PathBuf;
    let _ = rustls::crypto::ring::default_provider().install_default();
    let path = std::env::var_os("HIROUTE_REDIS_FIXTURE_MANIFEST").unwrap();
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let user = manifest["users"]
        .get("billing")
        .unwrap_or(&manifest["users"]["operator"]);
    let mut config = RedisConfig::new(
        manifest["url"].as_str().unwrap().into(),
        user["username"].as_str().unwrap().into(),
        PathBuf::from(user["password_file"].as_str().unwrap()),
        PathBuf::from(manifest["tls"]["ca_file"].as_str().unwrap()),
        manifest["prefix"].as_str().unwrap().into(),
    );
    config.operation_timeout = Duration::from_millis(50);
    let mut admin = config
        .client()
        .await
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    let workspace = format!(
        "billing-test-{}-{}",
        std::process::id(),
        super::super::random_hex::<8>().unwrap()
    );
    let stream = BillingStream::new(config, &workspace)
        .unwrap()
        .with_claim_idle(Duration::ZERO);
    let missing = stream.append(b"missing").await.unwrap_err();
    assert_eq!(missing.outcome, super::super::RedisOutcome::NotExecuted);
    stream.ensure_group().await.unwrap();
    stream.ensure_group().await.unwrap();
    // The append reaches AOF, but this fixture has no replica. It cannot obtain
    // the required two-host durability and must not authorize a paid call.
    let uncertain = stream.append(b"original-event").await.unwrap_err();
    assert_eq!(uncertain.outcome, super::super::RedisOutcome::Unknown);
    let messages = stream.read("first-process", 32).await.unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].payload, b"original-event");
    assert!(messages[0].valid);
    let claimed = stream
        .claim("replacement-process", "0-0", 32)
        .await
        .unwrap();
    assert_eq!(claimed.messages, messages);
    assert!(claimed.deleted.is_empty());
    stream.ack(&messages[0].id).await.unwrap();
    stream.ack(&messages[0].id).await.unwrap();
    let retained: usize = redis::cmd("XLEN")
        .arg(stream.stream_key())
        .query_async(&mut admin)
        .await
        .unwrap();
    assert_eq!(retained, 1);
    assert!(
        stream
            .claim("third-process", "0-0", 32)
            .await
            .unwrap()
            .messages
            .is_empty()
    );
    // Removing a pending message is an integrity incident. Redis reports it
    // even though the claimed message list is empty.
    let id: String = redis::cmd("XADD")
        .arg(stream.stream_key())
        .arg("*")
        .arg("event")
        .arg("pending")
        .query_async(&mut admin)
        .await
        .unwrap();
    assert_eq!(stream.read("first-process", 32).await.unwrap().len(), 1);
    let _: usize = redis::cmd("XDEL")
        .arg(stream.stream_key())
        .arg(&id)
        .query_async(&mut admin)
        .await
        .unwrap();
    let loss = stream
        .claim("replacement-process", "0-0", 32)
        .await
        .unwrap();
    assert!(loss.messages.is_empty());
    assert_eq!(loss.deleted, [id]);
    let _: usize = redis::cmd("DEL")
        .arg(stream.stream_key())
        .query_async(&mut admin)
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an owned TLS Redis primary and AOF replica fixture"]
async fn real_primary_and_replica_confirm_concurrent_appends_before_ack() {
    use std::path::PathBuf;
    let _ = rustls::crypto::ring::default_provider().install_default();
    let path = std::env::var_os("HIROUTE_BILLING_REPLICA_FIXTURE_MANIFEST").unwrap();
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let user = &manifest["users"]["billing"];
    let mut config = RedisConfig::new(
        manifest["url"].as_str().unwrap().into(),
        user["username"].as_str().unwrap().into(),
        PathBuf::from(user["password_file"].as_str().unwrap()),
        PathBuf::from(manifest["tls"]["ca_file"].as_str().unwrap()),
        manifest["prefix"].as_str().unwrap().into(),
    );
    config.operation_timeout = Duration::from_millis(200);
    let mut admin = config
        .client()
        .await
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    let workspace = format!(
        "replica-billing-test-{}-{}",
        std::process::id(),
        super::super::random_hex::<8>().unwrap()
    );
    let stream = Arc::new(
        BillingStream::new(config, &workspace)
            .unwrap()
            .with_claim_idle(Duration::ZERO),
    );
    stream.ensure_group().await.unwrap();
    let mut tasks = Vec::new();
    for i in 0..16 {
        let stream = stream.clone();
        tasks.push(tokio::spawn(async move {
            stream
                .append(format!("event-{i}").as_bytes())
                .await
                .unwrap()
        }));
    }
    let mut ids = Vec::new();
    for task in tasks {
        ids.push(task.await.unwrap());
    }
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 16);
    let messages = stream.read("old-management-process", 32).await.unwrap();
    assert_eq!(messages.len(), 16);
    assert!(messages.iter().all(|m| m.valid));
    let claimed = stream
        .claim("new-management-process", "0-0", 32)
        .await
        .unwrap();
    assert_eq!(claimed.messages, messages);
    assert!(claimed.deleted.is_empty());
    // The caller durably commits each event before it requests acknowledgment.
    // Transport confirmation is independently idempotent and retains recovery data.
    for message in &messages {
        stream.ack(&message.id).await.unwrap();
        stream.ack(&message.id).await.unwrap();
    }
    assert!(
        stream
            .claim("third-management-process", "0-0", 32)
            .await
            .unwrap()
            .messages
            .is_empty()
    );
    assert!(
        stream
            .read("third-management-process", 32)
            .await
            .unwrap()
            .is_empty()
    );
    let retained: usize = redis::cmd("XLEN")
        .arg(stream.stream_key())
        .query_async(&mut admin)
        .await
        .unwrap();
    assert_eq!(retained, 16);
    let _: usize = redis::cmd("DEL")
        .arg(stream.stream_key())
        .query_async(&mut admin)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires an owned TLS Redis AOF replica fixture with restricted cleanup ACL"]
async fn real_shadow_cleanup_preserves_unread_and_denied_pending_messages() {
    use std::path::PathBuf;
    let _ = rustls::crypto::ring::default_provider().install_default();
    let path = std::env::var_os("HIROUTE_BILLING_REPLICA_FIXTURE_MANIFEST").unwrap();
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let config = |role: &str| {
        let user = &manifest["users"][role];
        let mut config = RedisConfig::new(
            manifest["url"].as_str().unwrap().into(),
            user["username"].as_str().unwrap().into(),
            PathBuf::from(user["password_file"].as_str().unwrap()),
            PathBuf::from(manifest["tls"]["ca_file"].as_str().unwrap()),
            manifest["prefix"].as_str().unwrap().into(),
        );
        config.operation_timeout = Duration::from_millis(200);
        config
    };
    let mut admin = config("billing")
        .client()
        .await
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    let workspace = format!(
        "shadow-cleanup-{}-{}",
        std::process::id(),
        super::super::random_hex::<8>().unwrap()
    );
    let stream = BillingStream::new(config("billing"), &workspace)
        .unwrap()
        .with_claim_idle(Duration::ZERO);
    let restricted = BillingStream::new(config("billing_no_delete"), &workspace).unwrap();
    stream.ensure_group().await.unwrap();
    let first = stream.append(b"first-confirmed-shadow").await.unwrap();
    let second = stream.append(b"second-confirmed-shadow").await.unwrap();
    // A known transport ID alone does not authorize deleting unread data.
    stream.finish_shadow(&first).await.unwrap();
    let retained: usize = redis::cmd("XLEN")
        .arg(stream.stream_key())
        .query_async(&mut admin)
        .await
        .unwrap();
    assert_eq!(retained, 2);
    let messages = stream.read("first-process", 32).await.unwrap();
    assert_eq!(messages.len(), 2);
    let error = restricted.finish_shadow(&first).await.unwrap_err();
    assert_eq!(error.code, RedisErrorCode::PermissionDenied);
    // Permission failure must occur before ACK. Both pending messages can be
    // recovered by another process rather than becoming unreachable residuals.
    let pending = stream
        .claim("replacement-process", "0-0", 32)
        .await
        .unwrap();
    assert_eq!(pending.messages, messages);
    stream.finish_shadow(&first).await.unwrap();
    stream.finish_shadow(&second).await.unwrap();
    stream.finish_shadow(&first).await.unwrap();
    assert!(
        stream
            .claim("third-process", "0-0", 32)
            .await
            .unwrap()
            .messages
            .is_empty()
    );
    let retained: usize = redis::cmd("XLEN")
        .arg(stream.stream_key())
        .query_async(&mut admin)
        .await
        .unwrap();
    assert_eq!(retained, 0);
    let _: usize = redis::cmd("DEL")
        .arg(stream.stream_key())
        .query_async(&mut admin)
        .await
        .unwrap();
}
