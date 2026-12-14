use super::*;
use std::path::PathBuf;

fn config() -> RedisConfig {
    RedisConfig::new(
        "rediss://localhost:6379".into(),
        "private-user-sentinel".into(),
        PathBuf::from("private-password-path-sentinel"),
        PathBuf::from("private-ca-path-sentinel"),
        "test:{workspace}:".into(),
    )
}

#[test]
fn secure_origin_and_local_defaults_are_explicit() {
    for endpoint in [
        "redis://localhost:6379",
        "rediss://user:secret@localhost:6379",
        "rediss://localhost:6379/#insecure",
        "rediss://localhost:6379?insecure=true",
        "rediss://localhost:0",
        "rediss://localhost:bad",
        "rediss://localhost/not-a-db",
    ] {
        let mut value = config();
        value.endpoint = endpoint.into();
        assert_eq!(value.validate(), Err(RedisConfigError::Endpoint));
    }
    for endpoint in [
        "rediss://localhost",
        "rediss://localhost:6379/0",
        "rediss://[::1]:6379",
    ] {
        let mut value = config();
        value.endpoint = endpoint.into();
        value.validate().unwrap();
    }
    assert_eq!(RedisDiagnostics::local().status, RedisStatus::Local);
}

#[test]
fn invalid_prefix_and_zero_resource_limits_are_rejected() {
    for prefix in ["", "tenant", "tenant:*:", "tenant:\n"] {
        let mut value = config();
        value.prefix = prefix.into();
        assert_eq!(value.validate(), Err(RedisConfigError::Prefix));
    }
    let mut value = config();
    value.max_in_flight = 0;
    assert_eq!(value.validate(), Err(RedisConfigError::Limits));
    let mut value = config();
    value.max_in_flight = usize::MAX;
    assert_eq!(value.validate(), Err(RedisConfigError::Limits));
    let mut value = config();
    value.operation_timeout = Duration::ZERO;
    assert_eq!(value.validate(), Err(RedisConfigError::Limits));
}

#[test]
fn diagnostics_debug_and_replies_redact_material() {
    let value = config();
    let text = format!("{value:?}");
    for secret in [&value.endpoint, &value.username, &value.prefix] {
        assert!(!text.contains(secret));
    }
    assert!(!text.contains("password-path-sentinel"));
    let client = SharedRedis::new(value).unwrap();
    let diagnostic = serde_json::to_string(&client.diagnostics()).unwrap();
    assert!(!diagnostic.contains("localhost"));
    assert!(!diagnostic.contains("private-user"));
    let reply = RedisValue::Bytes(b"private-conversation-sentinel".to_vec());
    assert!(!format!("{reply:?}").contains("private-conversation"));
    let script = RedisScript::new("return 'private-lua-sentinel'");
    assert!(!format!("{script:?}").contains("private-lua"));
}

#[test]
fn server_errors_preserve_uncertain_lua_writes_and_safe_noscript() {
    let script = redis::RedisError::from((
        redis::ErrorKind::Server(redis::ServerErrorKind::NoScript),
        "private-error",
    ));
    assert_eq!(
        connection::sdk_error(&script, true).outcome,
        RedisOutcome::NotExecuted
    );
    let script = redis::RedisError::from((
        redis::ErrorKind::Server(redis::ServerErrorKind::ResponseError),
        "private-error",
    ));
    let error = connection::sdk_error(&script, true);
    assert_eq!(error.outcome, RedisOutcome::Unknown);
    assert!(!error.to_string().contains("private-error"));
    let io = redis::RedisError::from(std::io::Error::new(
        std::io::ErrorKind::BrokenPipe,
        "private-io-error",
    ));
    assert_eq!(
        connection::sdk_error(&io, true).outcome,
        RedisOutcome::Unknown
    );
    assert_eq!(
        connection::sdk_error(&io, false).outcome,
        RedisOutcome::NotExecuted
    );
}

#[tokio::test]
async fn cancelled_or_invalid_calls_do_not_connect_or_read_credentials() {
    let client = SharedRedis::new(config()).unwrap();
    let scope = ExecutionScope::new(
        Instant::now() + Duration::from_secs(1),
        CancellationToken::new(),
    );
    assert_eq!(
        client
            .get("other-prefix:key", &scope)
            .await
            .unwrap_err()
            .code,
        RedisErrorCode::InvalidKey
    );
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let scope = ExecutionScope::new(Instant::now() + Duration::from_secs(1), cancellation);
    let error = client
        .get("test:{workspace}:session:key", &scope)
        .await
        .unwrap_err();
    assert_eq!(error.code, RedisErrorCode::Cancelled);
    assert_eq!(error.outcome, RedisOutcome::NotExecuted);
    assert_eq!(client.diagnostics().connections, 0);
    assert_eq!(client.diagnostics().in_flight, 0);
}

#[test]
fn typed_reply_retains_large_owned_payloads_without_a_transport_target_cap() {
    let payload = vec![b'x'; 2 * 1024 * 1024];
    let reply = RedisValue::try_from(redis::Value::BulkString(payload)).unwrap();
    assert!(matches!(reply, RedisValue::Bytes(value) if value.len() == 2 * 1024 * 1024));
}

#[test]
fn cancellation_and_submission_have_one_atomic_truth_boundary() {
    let queued = operation::Submission::default();
    assert!(!queued.cancel());
    assert!(
        !queued.begin(),
        "a NotExecuted cancellation must prevent later submission"
    );
    queued.proven_unexecuted();
    assert!(
        !queued.begin(),
        "a cancelled state must never be reopened by a stale proof"
    );
    let issued = operation::Submission::default();
    assert!(issued.begin());
    assert!(issued.cancel(), "already submitted work retains Unknown");
    assert!(issued.possible());
    issued.proven_unexecuted();
    assert!(!issued.cancel());
    assert!(!issued.begin());
}
