use super::{RedisError, RedisErrorCode};
use redis::Value;

/// Invalid field layouts are delivered with their message ID for durable quarantine.
/// Debug output deliberately excludes accounting contents.
#[derive(Clone, Eq, PartialEq)]
pub struct BillingMessage {
    pub id: String,
    pub payload: Vec<u8>,
    pub valid: bool,
}

impl std::fmt::Debug for BillingMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BillingMessage")
            .field("id", &self.id)
            .field("payload_len", &self.payload.len())
            .field("valid", &self.valid)
            .finish()
    }
}

#[derive(Debug)]
pub struct BillingClaim {
    pub cursor: String,
    pub messages: Vec<BillingMessage>,
    pub deleted: Vec<String>,
}

pub(super) fn valid_id(id: &str) -> bool {
    id.split_once('-').is_some_and(|(a, b)| {
        !a.is_empty()
            && !b.is_empty()
            && a.bytes().all(|c| c.is_ascii_digit())
            && b.bytes().all(|c| c.is_ascii_digit())
            && a.parse::<u64>().is_ok()
            && b.parse::<u64>().is_ok()
    })
}

fn protocol() -> RedisError {
    RedisError::new(RedisErrorCode::Protocol, true)
}

fn bytes(value: Value) -> Result<Vec<u8>, RedisError> {
    match value {
        Value::BulkString(v) => Ok(v),
        Value::SimpleString(v) => Ok(v.into_bytes()),
        _ => Err(protocol()),
    }
}

fn text(value: Value) -> Result<String, RedisError> {
    String::from_utf8(bytes(value)?).map_err(|_| protocol())
}

fn pairs(value: Value) -> Result<Vec<(Value, Value)>, RedisError> {
    match value {
        Value::Map(v) => Ok(v),
        Value::Array(mut v) if v.len() % 2 == 0 => {
            let mut out = Vec::with_capacity(v.len() / 2);
            v.reverse();
            while let Some(a) = v.pop() {
                out.push((a, v.pop().ok_or_else(protocol)?));
            }
            Ok(out)
        }
        _ => Err(protocol()),
    }
}

fn messages(value: Value) -> Result<Vec<BillingMessage>, RedisError> {
    let Value::Array(entries) = value else {
        return Err(protocol());
    };
    entries
        .into_iter()
        .map(|entry| {
            let Value::Array(mut fields) = entry else {
                return Err(protocol());
            };
            if fields.len() != 2 {
                return Err(protocol());
            }
            let body = fields.pop().ok_or_else(protocol)?;
            let id = text(fields.pop().ok_or_else(protocol)?)?;
            if !valid_id(&id) {
                return Err(protocol());
            }
            let mut payload = Vec::new();
            let mut valid = false;
            if let Ok(fields) = pairs(body) {
                let single = fields.len() == 1;
                for (key, value) in fields {
                    if bytes(key).is_ok_and(|v| v == b"event")
                        && let Ok(value) = bytes(value)
                    {
                        valid = single;
                        payload = value;
                    }
                }
            }
            Ok(BillingMessage { id, payload, valid })
        })
        .collect()
}

pub(super) fn read(value: Value, expected_key: &str) -> Result<Vec<BillingMessage>, RedisError> {
    if value == Value::Nil {
        return Ok(Vec::new());
    }
    // RESP2 represents streams as an array of [key, entries], RESP3 as a map.
    let streams = match value {
        Value::Map(streams) => streams,
        Value::Array(streams) => streams
            .into_iter()
            .map(|v| {
                let Value::Array(mut v) = v else {
                    return Err(protocol());
                };
                if v.len() != 2 {
                    return Err(protocol());
                }
                let entries = v.pop().ok_or_else(protocol)?;
                Ok((v.pop().ok_or_else(protocol)?, entries))
            })
            .collect::<Result<Vec<_>, _>>()?,
        _ => return Err(protocol()),
    };
    if streams.len() != 1 {
        return Err(protocol());
    }
    let (key, entries) = streams.into_iter().next().ok_or_else(protocol)?;
    if text(key)? != expected_key {
        return Err(protocol());
    }
    messages(entries)
}

pub(super) fn claim(value: Value) -> Result<BillingClaim, RedisError> {
    let Value::Array(mut reply) = value else {
        return Err(protocol());
    };
    // Redis >= 7 adds deleted PEL IDs. Requiring this field makes missing-data
    // detection explicit and rejects silently degraded older-server replies.
    if reply.len() != 3 {
        return Err(protocol());
    }
    let Value::Array(deleted) = reply.pop().ok_or_else(protocol)? else {
        return Err(protocol());
    };
    let deleted = deleted
        .into_iter()
        .map(|v| text(v).and_then(|v| valid_id(&v).then_some(v).ok_or_else(protocol)))
        .collect::<Result<Vec<_>, _>>()?;
    let messages = messages(reply.pop().ok_or_else(protocol)?)?;
    let cursor = text(reply.pop().ok_or_else(protocol)?)?;
    if !valid_id(&cursor) {
        return Err(protocol());
    }
    Ok(BillingClaim {
        cursor,
        messages,
        deleted,
    })
}
