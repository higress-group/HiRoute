use std::fmt;

use serde::Serialize;
use thiserror::Error;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RedisErrorCode {
    Unverified,
    Configuration,
    InvalidKey,
    InvalidTtl,
    Busy,
    Cancelled,
    Timeout,
    Unavailable,
    Authentication,
    PermissionDenied,
    Tls,
    ScriptMissing,
    Protocol,
    Remote,
}

/// Unknown never authorizes a new mutation identity or an optimistic reservation release.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RedisOutcome {
    NotExecuted,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[error("Redis operation {code:?} ({outcome:?})")]
pub struct RedisError {
    pub code: RedisErrorCode,
    pub outcome: RedisOutcome,
}

impl RedisError {
    pub(super) fn new(code: RedisErrorCode, submitted: bool) -> Self {
        Self {
            code,
            outcome: if submitted {
                RedisOutcome::Unknown
            } else {
                RedisOutcome::NotExecuted
            },
        }
    }
}

#[derive(Clone, Eq, PartialEq)]
pub enum RedisValue {
    Nil,
    Integer(i64),
    Bytes(Vec<u8>),
    Array(Vec<Self>),
    Boolean(bool),
}

impl RedisValue {
    pub(crate) fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Bytes(value) => Some(value),
            _ => None,
        }
    }

    pub(crate) fn as_str(&self) -> Option<&str> {
        std::str::from_utf8(self.as_bytes()?).ok()
    }

    pub(crate) fn as_u64_str(&self) -> Option<u64> {
        self.as_str()?.parse().ok()
    }

    pub(crate) fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Integer(value) => Some(*value),
            _ => None,
        }
    }
}

impl fmt::Debug for RedisValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Nil => f.write_str("Nil"),
            Self::Integer(value) => f.debug_tuple("Integer").field(value).finish(),
            Self::Bytes(value) => f.debug_struct("Bytes").field("len", &value.len()).finish(),
            Self::Array(value) => f.debug_struct("Array").field("len", &value.len()).finish(),
            Self::Boolean(value) => f.debug_tuple("Boolean").field(value).finish(),
        }
    }
}

impl TryFrom<redis::Value> for RedisValue {
    type Error = RedisError;

    fn try_from(value: redis::Value) -> Result<Self, Self::Error> {
        match value {
            redis::Value::Nil => Ok(Self::Nil),
            redis::Value::Int(value) => Ok(Self::Integer(value)),
            redis::Value::BulkString(value) => Ok(Self::Bytes(value)),
            redis::Value::SimpleString(value) => Ok(Self::Bytes(value.into_bytes())),
            redis::Value::Okay => Ok(Self::Bytes(b"OK".to_vec())),
            redis::Value::Array(value) => value
                .into_iter()
                .map(Self::try_from)
                .collect::<Result<Vec<_>, _>>()
                .map(Self::Array),
            redis::Value::Boolean(value) => Ok(Self::Boolean(value)),
            _ => Err(RedisError::new(RedisErrorCode::Protocol, true)),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RedisStatus {
    Local,
    Healthy,
    Degraded,
}

/// This public diagnostic contains no endpoint, user, prefix, key or raw server error.
#[derive(Clone, Debug, Serialize)]
pub struct RedisDiagnostics {
    pub schema_version: &'static str,
    pub status: RedisStatus,
    pub error_code: Option<RedisErrorCode>,
    pub successes: u64,
    pub failures: u64,
    pub connections: u64,
    pub script_reloads: u64,
    pub in_flight: usize,
}

impl RedisDiagnostics {
    pub fn local() -> Self {
        Self {
            schema_version: "hiroute.gateway.redis/v1",
            status: RedisStatus::Local,
            error_code: None,
            successes: 0,
            failures: 0,
            connections: 0,
            script_reloads: 0,
            in_flight: 0,
        }
    }
}
