use super::*;
use crate::shared_redis::{RedisConfig, RedisOutcome};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

async fn client() -> (Arc<SharedRedis>, tokio::io::DuplexStream) {
    let mut config = RedisConfig::new(
        "rediss://localhost:6379".into(),
        "test-user".into(),
        "unused-password-file".into(),
        "unused-ca-file".into(),
        "test:".into(),
    );
    config.max_in_flight = 1;
    config.operation_timeout = Duration::from_secs(1);
    let client = SharedRedis::new(config).unwrap();
    let (transport, server) = tokio::io::duplex(4096);
    static INFO: std::sync::LazyLock<redis::RedisConnectionInfo> =
        std::sync::LazyLock::new(|| redis::RedisConnectionInfo::default().set_skip_set_lib_name());
    let (multiplexed, driver) = redis::aio::MultiplexedConnection::new(&INFO, transport)
        .await
        .unwrap();
    tokio::spawn(driver);
    *client.connection.write() = Some(Arc::new(Connection {
        multiplexed,
        failed: std::sync::atomic::AtomicBool::new(false),
    }));
    (client, server)
}

#[tokio::test]
async fn cancelled_and_dropped_callers_retain_wire_permits_and_record_completion() {
    for cancel_scope in [true, false] {
        let (client, mut server) = client().await;
        let cancellation = CancellationToken::new();
        let token = cancellation.clone();
        let actor = client.clone();
        let pending = tokio::spawn(async move {
            let scope = ExecutionScope::new(Instant::now() + Duration::from_secs(2), token);
            actor.get("test:key", &scope).await
        });
        let command = redis::cmd("GET").arg("test:key").get_packed_command();
        let mut request = vec![0; command.len()];
        server.read_exact(&mut request).await.unwrap();
        assert_eq!(request, command);
        if cancel_scope {
            cancellation.cancel();
            let error = pending.await.unwrap().unwrap_err();
            assert_eq!(error.code, RedisErrorCode::Cancelled);
            assert_eq!(error.outcome, RedisOutcome::Unknown);
        } else {
            pending.abort();
            assert!(pending.await.unwrap_err().is_cancelled());
        }
        assert_eq!(client.diagnostics().in_flight, 1);
        server.write_all(b"$5\r\nvalue\r\n").await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            while client.diagnostics().in_flight != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(client.diagnostics().successes, 1);
        assert_eq!(client.diagnostics().failures, 0);
    }
}

#[tokio::test]
async fn script_reload_retries_the_original_command_once() {
    use crate::shared_redis::RedisValue;

    for repeated_miss in [false, true] {
        let (client, mut server) = client().await;
        let source = "return redis.call('GET',KEYS[1])";
        let script = RedisScript::new(source);
        let hash = script.hash().to_owned();
        let actor = client.clone();
        let pending = tokio::spawn(async move {
            let scope = ExecutionScope::new(
                Instant::now() + Duration::from_secs(2),
                CancellationToken::new(),
            );
            actor
                .eval(&script, &["test:key".into()], &[], "original-op", &scope)
                .await
        });
        let command = redis::cmd("EVALSHA")
            .arg(&hash)
            .arg(1)
            .arg("test:key")
            .arg("original-op")
            .get_packed_command();
        let mut request = vec![0; command.len()];
        server.read_exact(&mut request).await.unwrap();
        assert_eq!(request, command);
        server.write_all(b"-NOSCRIPT missing\r\n").await.unwrap();
        let load = redis::cmd("SCRIPT")
            .arg("LOAD")
            .arg(source)
            .get_packed_command();
        let mut request = vec![0; load.len()];
        server.read_exact(&mut request).await.unwrap();
        assert_eq!(request, load);
        server
            .write_all(format!("$40\r\n{hash}\r\n").as_bytes())
            .await
            .unwrap();
        let mut request = vec![0; command.len()];
        server.read_exact(&mut request).await.unwrap();
        assert_eq!(request, command);
        server
            .write_all(if repeated_miss {
                b"-NOSCRIPT missing\r\n"
            } else {
                b":1\r\n"
            })
            .await
            .unwrap();
        let result = pending.await.unwrap();
        if repeated_miss {
            let error = result.unwrap_err();
            assert_eq!(error.code, RedisErrorCode::ScriptMissing);
            assert_eq!(error.outcome, RedisOutcome::NotExecuted);
        } else {
            assert_eq!(result.unwrap(), RedisValue::Integer(1));
        }
        assert_eq!(client.diagnostics().script_reloads, 1);
        assert_eq!(client.diagnostics().in_flight, 0);
    }
}

#[tokio::test]
async fn pipeline_preserves_reply_order_under_a_single_wire_permit() {
    let (client, mut server) = client().await;
    let mut commands = redis::pipe();
    commands.cmd("GET").arg("test:key");
    commands.cmd("PTTL").arg("test:key");
    commands.cmd("TIME");
    let packed = commands.get_packed_pipeline();
    let actor = client.clone();
    let pending = tokio::spawn(async move {
        let scope = ExecutionScope::new(
            Instant::now() + Duration::from_secs(2),
            CancellationToken::new(),
        );
        actor.execute_pipeline(commands, &scope).await
    });
    let mut request = vec![0; packed.len()];
    server.read_exact(&mut request).await.unwrap();
    assert_eq!(request, packed);
    server
        .write_all(b"$5\r\nvalue\r\n:-1\r\n*2\r\n$2\r\n10\r\n$1\r\n0\r\n")
        .await
        .unwrap();
    assert_eq!(
        pending.await.unwrap().unwrap(),
        redis::Value::Array(vec![
            redis::Value::BulkString(b"value".to_vec()),
            redis::Value::Int(-1),
            redis::Value::Array(vec![
                redis::Value::BulkString(b"10".to_vec()),
                redis::Value::BulkString(b"0".to_vec()),
            ]),
        ])
    );
    assert_eq!(client.diagnostics().successes, 1);
    assert_eq!(client.diagnostics().in_flight, 0);
}
