use super::*;
use crate::shared_redis::{RedisError, RedisErrorCode, RedisValue};

pub(super) const SCRIPT: &str = r#"
local operation = ARGV[2]
local generation = redis.call('HGET', KEYS[1], 'generation') or '0'
if operation == 'read' then
  return {generation, redis.call('HGET', KEYS[1], 'health') or 'active',
    redis.call('PTTL', KEYS[2]), redis.call('PTTL', KEYS[3]),
    redis.call('HGET', KEYS[1], 'backoff') or '0'}
end
if generation ~= ARGV[3] then return 0 end
if operation == 'lease' then
  if redis.call('EXISTS', KEYS[2]) == 1 or redis.call('EXISTS', KEYS[3]) == 1 then return 2 end
  redis.call('HSET', KEYS[1], 'generation', ARGV[4], 'probe_generation', ARGV[4])
  redis.call('SET', KEYS[3], ARGV[1], 'PX', ARGV[5])
  return 1
end
if redis.call('HGET', KEYS[1], 'probe_generation') == generation and redis.call('EXISTS', KEYS[3]) == 0 then return 0 end
redis.call('HDEL', KEYS[1], 'probe_generation')
redis.call('HSET', KEYS[1], 'generation', ARGV[4], 'health', ARGV[5], 'backoff', ARGV[6])
redis.call('DEL', KEYS[2], KEYS[3])
if tonumber(ARGV[7]) > 0 then redis.call('SET', KEYS[2], '1', 'PX', ARGV[7]) end
if tonumber(ARGV[8]) > 0 then
  redis.call('SET', KEYS[3], ARGV[1], 'PX', ARGV[8])
  redis.call('HSET', KEYS[1], 'probe_generation', ARGV[4])
end
return 1
"#;

impl NamespaceStore {
    pub(super) async fn remote_read(
        &self,
        key: &RuntimeStateKey,
        scope: &ExecutionScope,
    ) -> Result<RuntimeStateEntry, RuntimeStateError> {
        // Anchor before the round trip. Using remaining TTL against a later instant
        // would extend a lease by network time and allow a stale probe to complete.
        let anchor = Instant::now();
        let result = self
            .client
            .eval(
                &self.script,
                &self.redis_keys(key),
                &[b"read".to_vec()],
                "runtime-read",
                scope,
            )
            .await
            .map_err(map_error)?;
        let RedisValue::Array(values) = result else {
            return Err(RuntimeStateError::Rejected);
        };
        if values.len() != 5 {
            return Err(RuntimeStateError::Rejected);
        }
        let generation = text_u64(&values[0])?;
        if generation >= LOCAL_GENERATION {
            return Err(RuntimeStateError::Rejected);
        }
        let cooldown = integer(&values[2])?;
        let lease = integer(&values[3])?;
        let health = match bytes(&values[1])? {
            b"active" => RuntimeHealth::Active,
            b"disabled" => RuntimeHealth::Disabled,
            b"cooling" => RuntimeHealth::CoolingDown {
                until: deadline(anchor, cooldown)?,
            },
            _ => return Err(RuntimeStateError::Rejected),
        };
        Ok(RuntimeStateEntry {
            generation,
            health,
            probe_lease_until: if lease > 0 {
                Some(deadline(anchor, lease)?)
            } else {
                None
            },
            transient_backoff_step: u8::try_from(text_u64(&values[4])?)
                .map_err(|_| RuntimeStateError::Rejected)?,
        })
    }

    pub(super) async fn remote_cas(
        &self,
        key: &RuntimeStateKey,
        expected: u64,
        next: &RuntimeStateEntry,
        scope: &ExecutionScope,
    ) -> Result<CasOutcome, RuntimeStateError> {
        let now = Instant::now();
        let (health, cooldown) = match next.health {
            RuntimeHealth::Active => ("active", 0),
            RuntimeHealth::Disabled => ("disabled", 0),
            RuntimeHealth::CoolingDown { until } => ("cooling", remaining_millis(now, until)?),
        };
        let lease = next
            .probe_lease_until
            .map(|until| remaining_millis(now, until))
            .transpose()?
            .unwrap_or(0);
        let args = [
            b"cas".to_vec(),
            expected.to_string().into_bytes(),
            next.generation.to_string().into_bytes(),
            health.as_bytes().to_vec(),
            next.transient_backoff_step.to_string().into_bytes(),
            cooldown.to_string().into_bytes(),
            lease.to_string().into_bytes(),
        ];
        match self
            .client
            .eval(
                &self.script,
                &self.redis_keys(key),
                &args,
                "runtime-cas",
                scope,
            )
            .await
            .map_err(map_error)?
        {
            RedisValue::Integer(1) => Ok(CasOutcome::Applied {
                generation: next.generation,
            }),
            RedisValue::Integer(0) => Ok(CasOutcome::Conflict),
            _ => Err(RuntimeStateError::Rejected),
        }
    }

    pub(super) async fn remote_lease(
        &self,
        key: &RuntimeStateKey,
        expected: u64,
        duration: Duration,
        scope: &ExecutionScope,
    ) -> Result<ProbeLeaseOutcome, RuntimeStateError> {
        let next = expected
            .checked_add(1)
            .filter(|value| *value < LOCAL_GENERATION)
            .ok_or(RuntimeStateError::Rejected)?;
        let millis = duration.as_nanos().div_ceil(1_000_000);
        let millis = u64::try_from(millis)
            .ok()
            .filter(|value| *value > 0 && *value <= (i64::MAX / 2) as u64)
            .ok_or(RuntimeStateError::Rejected)?;
        let args = [
            b"lease".to_vec(),
            expected.to_string().into_bytes(),
            next.to_string().into_bytes(),
            millis.to_string().into_bytes(),
        ];
        match self
            .client
            .eval(
                &self.script,
                &self.redis_keys(key),
                &args,
                "runtime-lease",
                scope,
            )
            .await
            .map_err(map_error)?
        {
            RedisValue::Integer(1) => Ok(ProbeLeaseOutcome::Acquired { generation: next }),
            RedisValue::Integer(2) => Ok(ProbeLeaseOutcome::Busy),
            RedisValue::Integer(0) => Ok(ProbeLeaseOutcome::Conflict),
            _ => Err(RuntimeStateError::Rejected),
        }
    }
}

fn map_error(error: RedisError) -> RuntimeStateError {
    match error.code {
        RedisErrorCode::Unavailable | RedisErrorCode::Timeout => RuntimeStateError::Unavailable,
        _ => RuntimeStateError::Rejected,
    }
}

fn bytes(value: &RedisValue) -> Result<&[u8], RuntimeStateError> {
    match value {
        RedisValue::Bytes(value) => Ok(value),
        _ => Err(RuntimeStateError::Rejected),
    }
}

fn text_u64(value: &RedisValue) -> Result<u64, RuntimeStateError> {
    std::str::from_utf8(bytes(value)?)
        .ok()
        .and_then(|value| value.parse().ok())
        .ok_or(RuntimeStateError::Rejected)
}

fn integer(value: &RedisValue) -> Result<i64, RuntimeStateError> {
    match value {
        RedisValue::Integer(value) => Ok(*value),
        _ => Err(RuntimeStateError::Rejected),
    }
}

fn deadline(anchor: Instant, millis: i64) -> Result<Instant, RuntimeStateError> {
    anchor
        .checked_add(Duration::from_millis(millis.max(0) as u64))
        .ok_or(RuntimeStateError::Rejected)
}

fn remaining_millis(now: Instant, until: Instant) -> Result<u64, RuntimeStateError> {
    u64::try_from(
        until
            .saturating_duration_since(now)
            .as_nanos()
            .div_ceil(1_000_000),
    )
    .ok()
    .filter(|value| *value <= (i64::MAX / 2) as u64)
    .ok_or(RuntimeStateError::Rejected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared_redis::RedisOutcome;

    #[test]
    fn only_transport_loss_authorizes_independent_local_circuit_state() {
        for code in [RedisErrorCode::Unavailable, RedisErrorCode::Timeout] {
            assert_eq!(
                map_error(RedisError {
                    code,
                    outcome: RedisOutcome::Unknown
                }),
                RuntimeStateError::Unavailable
            );
        }
        for code in [
            RedisErrorCode::Busy,
            RedisErrorCode::PermissionDenied,
            RedisErrorCode::Remote,
            RedisErrorCode::ScriptMissing,
            RedisErrorCode::Authentication,
            RedisErrorCode::Tls,
            RedisErrorCode::Configuration,
            RedisErrorCode::Cancelled,
            RedisErrorCode::Protocol,
            RedisErrorCode::InvalidKey,
            RedisErrorCode::InvalidTtl,
            RedisErrorCode::Unverified,
        ] {
            assert_eq!(
                map_error(RedisError {
                    code,
                    outcome: RedisOutcome::NotExecuted
                }),
                RuntimeStateError::Rejected
            );
        }
    }
}
