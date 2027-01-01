//! One durability confirmation covers all writes submitted in a group.
use std::time::Duration;

use redis::{Value, aio::MultiplexedConnection};
use tokio::sync::{mpsc, oneshot};

use super::{RedisConfig, RedisError, RedisErrorCode, decode, open};
use crate::shared_redis::RedisOutcome;

pub(super) struct Pending {
    payload: Vec<u8>,
    reply: oneshot::Sender<Result<String, RedisError>>,
}

pub(super) fn start(config: RedisConfig, key: String) -> mpsc::Sender<Pending> {
    let (sender, receiver) = mpsc::channel(config.max_in_flight);
    tokio::spawn(run(config, key, receiver));
    sender
}

pub(super) async fn append(
    sender: &mpsc::Sender<Pending>,
    payload: &[u8],
    timeout: Duration,
) -> Result<String, RedisError> {
    let (reply, result) = oneshot::channel();
    let pending = Pending {
        payload: payload.to_vec(),
        reply,
    };
    // Cancellation never cancels a submitted group's durability check. If the
    // outcome is lost, retry the same business event rather than new inference.
    sender.try_send(pending).map_err(|error| {
        let code = match error {
            mpsc::error::TrySendError::Full(_) => RedisErrorCode::Busy,
            mpsc::error::TrySendError::Closed(_) => RedisErrorCode::Unavailable,
        };
        RedisError::new(code, false)
    })?;
    tokio::time::timeout(timeout, async {
        result
            .await
            .map_err(|_| RedisError::new(RedisErrorCode::Unavailable, true))?
    })
    .await
    .unwrap_or_else(|_| Err(RedisError::new(RedisErrorCode::Timeout, true)))
}

async fn run(config: RedisConfig, key: String, mut receiver: mpsc::Receiver<Pending>) {
    let mut connection: Option<MultiplexedConnection> = None;
    while let Some(first) = receiver.recv().await {
        // Give concurrently runnable producers a turn without adding a timed
        // delay to sparse traffic. Drain a bounded group before issuing WAITAOF.
        tokio::task::yield_now().await;
        let mut group = vec![first];
        while group.len() < config.max_in_flight {
            match receiver.try_recv() {
                Ok(next) => group.push(next),
                Err(_) => break,
            }
        }
        group.retain(|item| !item.reply.is_closed());
        if group.is_empty() {
            continue;
        }
        if connection.is_none() {
            match open(&config).await {
                Ok(conn) => connection = Some(conn),
                Err(error) => {
                    for item in group {
                        let _ = item.reply.send(Err(error));
                    }
                    continue;
                }
            }
        }
        let mut pipeline = redis::pipe();
        for item in &group {
            pipeline
                .cmd("XADD")
                .arg(&key)
                .arg("NOMKSTREAM")
                .arg("*")
                .arg("event")
                .arg(&item.payload);
        }
        let conn = connection.as_mut().expect("connected writer");
        let result: redis::RedisResult<Vec<Value>> = async {
            // Returning to Redis's event loop after XADD lets AOF fsync and
            // replication progress before WAITAOF blocks this same connection.
            let mut values = pipeline.query_async::<Vec<Value>>(&mut *conn).await?;
            let confirmation = redis::cmd("WAITAOF")
                .arg(1)
                .arg(1)
                .arg(config.operation_timeout.as_millis().max(1))
                .query_async::<Value>(&mut *conn)
                .await?;
            values.push(confirmation);
            Ok(values)
        }
        .await;
        let replies = match result {
            Ok(values) => decode_group(values, group.len()),
            Err(error) => {
                connection = None;
                let mut error = crate::shared_redis::connection::sdk_error(&error, true);
                // A later WAITAOF error, including NOPERM, does not imply that
                // preceding XADDs were rejected. Preserve uncertainty for all.
                error.outcome = RedisOutcome::Unknown;
                Err(error)
            }
        };
        match replies {
            Ok(replies) => {
                for (item, reply) in group.into_iter().zip(replies) {
                    let _ = item.reply.send(reply);
                }
            }
            Err(error) => {
                for item in group {
                    let _ = item.reply.send(Err(error));
                }
            }
        }
    }
}

fn decode_group(
    mut values: Vec<Value>,
    count: usize,
) -> Result<Vec<Result<String, RedisError>>, RedisError> {
    let protocol = || RedisError::new(RedisErrorCode::Protocol, true);
    if values.len() != count + 1 {
        return Err(protocol());
    }
    let (local, replicas): (i64, i64) =
        redis::from_redis_value(values.pop().ok_or_else(protocol)?).map_err(|_| protocol())?;
    values
        .into_iter()
        .map(|value| {
            let id: Option<String> = redis::from_redis_value(value).map_err(|_| protocol())?;
            Ok(match id {
                None => Err(RedisError::new(RedisErrorCode::Remote, false)),
                Some(id) if !decode::valid_id(&id) => Err(protocol()),
                Some(id) if local >= 1 && replicas >= 1 => Ok(id),
                Some(_) => Err(RedisError::new(RedisErrorCode::Timeout, true)),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn confirmation_covers_each_successful_append_and_missing_stream_stays_absent() {
        let v = |s: &str| Value::BulkString(s.as_bytes().to_vec());
        let replies = decode_group(
            vec![
                v("1-0"),
                Value::Nil,
                v("2-0"),
                Value::Array(vec![Value::Int(1), Value::Int(1)]),
            ],
            3,
        )
        .unwrap();
        assert_eq!(replies[0], Ok("1-0".into()));
        assert_eq!(
            replies[1].as_ref().unwrap_err().outcome,
            RedisOutcome::NotExecuted
        );
        assert_eq!(replies[2], Ok("2-0".into()));
        let replies = decode_group(
            vec![v("1-0"), Value::Array(vec![Value::Int(1), Value::Int(0)])],
            1,
        )
        .unwrap();
        assert_eq!(
            replies[0].as_ref().unwrap_err().outcome,
            RedisOutcome::Unknown
        );
        assert!(decode_group(vec![v("1-0")], 1).is_err());
    }
    #[tokio::test]
    async fn full_and_closed_queue_reject_without_unbounded_submitters() {
        let (sender, mut receiver) = mpsc::channel(1);
        let (reply, _result) = oneshot::channel();
        assert!(
            sender
                .try_send(Pending {
                    payload: b"first".to_vec(),
                    reply
                })
                .is_ok()
        );
        let error = append(&sender, b"overflow", Duration::from_secs(1))
            .await
            .unwrap_err();
        assert_eq!(error.code, RedisErrorCode::Busy);
        assert_eq!(error.outcome, RedisOutcome::NotExecuted);
        assert_eq!(receiver.try_recv().unwrap().payload, b"first");
        assert!(receiver.try_recv().is_err());
        drop(receiver);
        let error = append(&sender, b"closed", Duration::from_secs(1))
            .await
            .unwrap_err();
        assert_eq!(error.code, RedisErrorCode::Unavailable);
        assert_eq!(error.outcome, RedisOutcome::NotExecuted);
    }
}
