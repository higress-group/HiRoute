//! Redis owns expiry and CAS. Process-local Instants never cross this boundary.
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::ports::ExecutionScope;
use crate::server::remote::bundle::{SessionIdentity, SharedStateIdentityKey};
use crate::shared_redis::{RedisError, RedisScript, RedisValue, SharedRedis};
use crate::shared_state::{SessionFamily, SessionKeys};

use super::store::SharedHoldValue;

const MAX_VALUE_BYTES: usize = 16 * 1024;
const MAX_IDLE_TTL: Duration = Duration::from_secs(3600);

/// T24 validity remains live, including for a captured previous-generation read.
#[derive(Clone, Debug)]
pub(crate) struct SharedHoldAddress {
    identity: SharedStateIdentityKey,
    session: SessionIdentity,
    branch: String,
    pub(super) source_revision: u64,
}

impl SharedHoldAddress {
    pub(crate) fn new(
        session: &SessionIdentity,
        identity: &SharedStateIdentityKey,
        branch: &str,
        source_revision: u64,
    ) -> Option<Self> {
        if source_revision == 0
            || !identity.readable()
            || identity.version() != session.version()
            || session.context_hold()?.digest() != identity.digest()
            || !is_digest(identity.digest())
            || !is_digest(branch)
        {
            return None;
        }
        Some(Self {
            identity: identity.clone(),
            session: session.clone(),
            branch: branch.to_owned(),
            source_revision,
        })
    }

    fn keys(&self, prefix: &str) -> Result<Vec<String>, SharedHoldError> {
        let keys = SessionKeys::new(prefix, &self.session)
            .map_err(|_| SharedHoldError::InvalidIdentity)?;
        let state = keys
            .state(SessionFamily::ContextHold, &self.identity)
            .map_err(|_| SharedHoldError::InvalidIdentity)?;
        Ok(vec![
            format!("{state}:{}", self.branch),
            keys.index(),
            keys.barrier(),
        ])
    }

    pub(crate) fn readable(&self) -> bool {
        self.identity.readable()
    }

    pub(crate) fn writable(&self) -> bool {
        self.identity.writable_for(self.identity.version())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SharedHoldVersion {
    pub(crate) state_epoch: String,
    pub(crate) branch_id: String,
    pub(crate) revision: u64,
    pub(crate) deletion_generation: String,
}

#[derive(Clone, Debug)]
pub(crate) struct SharedHoldRecord {
    pub(crate) value: SharedHoldValue,
    pub(crate) version: SharedHoldVersion,
    pub(crate) remaining_ttl: Duration,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum SharedHoldWrite {
    Applied(SharedHoldVersion),
    Duplicate(SharedHoldVersion),
    Conflict,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SharedHoldError {
    Redis(RedisError),
    InvalidIdentity,
    InvalidValue,
}

pub(crate) struct SharedHoldStore {
    redis: Arc<SharedRedis>,
    read: RedisScript,
    write: RedisScript,
}

impl SharedHoldStore {
    pub(super) fn governance(&self) -> crate::shared_state::SessionGovernance {
        crate::shared_state::SessionGovernance::new(self.redis.clone())
    }

    pub(crate) fn new(redis: Arc<SharedRedis>) -> Self {
        Self {
            redis,
            read: RedisScript::new(READ),
            write: RedisScript::new(WRITE),
        }
    }

    pub(crate) async fn load(
        &self,
        address: &SharedHoldAddress,
        scope: &ExecutionScope,
    ) -> Result<Option<SharedHoldRecord>, SharedHoldError> {
        if !address.readable() {
            return Err(SharedHoldError::InvalidIdentity);
        }
        let started = Instant::now();
        let response = self
            .redis
            .eval(
                &self.read,
                &address.keys(self.redis.prefix())?,
                &[],
                "read",
                scope,
            )
            .await
            .map_err(SharedHoldError::Redis)?;
        if !address.readable() {
            return Err(SharedHoldError::InvalidIdentity);
        }
        let RedisValue::Array(fields) = response else {
            return Err(SharedHoldError::InvalidValue);
        };
        if fields.is_empty() {
            return Ok(None);
        }
        let [epoch, branch, revision, deletion, payload, ttl] = fields.as_slice() else {
            return Err(SharedHoldError::InvalidValue);
        };
        let version = decode_version(epoch, branch, revision, deletion)?;
        let RedisValue::Bytes(payload) = payload else {
            return Err(SharedHoldError::InvalidValue);
        };
        let RedisValue::Integer(ttl) = ttl else {
            return Err(SharedHoldError::InvalidValue);
        };
        if payload.len() > MAX_VALUE_BYTES || *ttl <= 0 || version.branch_id != address.branch {
            return Err(SharedHoldError::InvalidValue);
        }
        let value: SharedHoldValue =
            serde_json::from_slice(payload).map_err(|_| SharedHoldError::InvalidValue)?;
        if !value.valid_for_epoch(address.identity.version().key_epoch()) {
            return Err(SharedHoldError::InvalidValue);
        }
        let Some(remaining_ttl) = Duration::from_millis((*ttl as u64).min(3_600_000))
            .checked_sub(started.elapsed())
            .filter(|remaining| !remaining.is_zero())
        else {
            return Ok(None);
        };
        Ok(Some(SharedHoldRecord {
            value,
            version,
            remaining_ttl,
        }))
    }

    pub(crate) async fn compare_and_set(
        &self,
        address: &SharedHoldAddress,
        expected: Option<&SharedHoldVersion>,
        value: &SharedHoldValue,
        ttl: Duration,
        op_id: &str,
        scope: &ExecutionScope,
    ) -> Result<SharedHoldWrite, SharedHoldError> {
        if !address.writable() {
            return Err(SharedHoldError::InvalidIdentity);
        }
        if !value.valid_for_epoch(address.identity.version().key_epoch())
            || ttl.as_millis() == 0
            || ttl > MAX_IDLE_TTL
            || !is_digest(op_id)
            || expected.is_some_and(|version| version.revision >= i64::MAX as u64)
        {
            return Err(SharedHoldError::InvalidValue);
        }
        let payload = serde_json::to_vec(value).map_err(|_| SharedHoldError::InvalidValue)?;
        if payload.len() > MAX_VALUE_BYTES {
            return Err(SharedHoldError::InvalidValue);
        }
        let epoch = match expected {
            Some(version) if version.branch_id == address.branch => version.state_epoch.clone(),
            Some(_) => return Err(SharedHoldError::InvalidValue),
            None => new_op_id().ok_or(SharedHoldError::InvalidValue)?,
        };
        let args = vec![
            epoch.into_bytes(),
            address.branch.as_bytes().to_vec(),
            expected
                .map_or(0, |value| value.revision)
                .to_string()
                .into_bytes(),
            expected
                .map_or("0", |value| value.deletion_generation.as_str())
                .as_bytes()
                .to_vec(),
            payload,
            ttl.as_millis().to_string().into_bytes(),
            u8::from(expected.is_none()).to_string().into_bytes(),
            address.source_revision.to_string().into_bytes(),
        ];
        let response = self
            .redis
            .eval(
                &self.write,
                &address.keys(self.redis.prefix())?,
                &args,
                op_id,
                scope,
            )
            .await
            .map_err(SharedHoldError::Redis)?;
        let RedisValue::Array(fields) = response else {
            return Err(SharedHoldError::InvalidValue);
        };
        let Some(RedisValue::Integer(outcome)) = fields.first() else {
            return Err(SharedHoldError::InvalidValue);
        };
        if *outcome == 0 {
            return Ok(SharedHoldWrite::Conflict);
        }
        let [_, epoch, branch, revision, deletion] = fields.as_slice() else {
            return Err(SharedHoldError::InvalidValue);
        };
        let version = decode_version(epoch, branch, revision, deletion)?;
        match outcome {
            1 => Ok(SharedHoldWrite::Applied(version)),
            2 => Ok(SharedHoldWrite::Duplicate(version)),
            _ => Err(SharedHoldError::InvalidValue),
        }
    }
}

pub(crate) fn new_op_id() -> Option<String> {
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes).ok()?;
    Some(hex(&bytes))
}

fn is_digest(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn hex(value: &[u8]) -> String {
    value.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn decode_version(
    epoch: &RedisValue,
    branch: &RedisValue,
    revision: &RedisValue,
    deletion: &RedisValue,
) -> Result<SharedHoldVersion, SharedHoldError> {
    let bytes = |value: &RedisValue| match value {
        RedisValue::Bytes(value) => {
            String::from_utf8(value.clone()).map_err(|_| SharedHoldError::InvalidValue)
        }
        _ => Err(SharedHoldError::InvalidValue),
    };
    let state_epoch = bytes(epoch)?;
    let branch_id = bytes(branch)?;
    let revision = bytes(revision)?
        .parse()
        .map_err(|_| SharedHoldError::InvalidValue)?;
    let deletion_generation = bytes(deletion)?;
    if !is_digest(&state_epoch)
        || !is_digest(&branch_id)
        || revision == 0
        || deletion_generation.len() > 128
    {
        return Err(SharedHoldError::InvalidValue);
    }
    Ok(SharedHoldVersion {
        state_epoch,
        branch_id,
        revision,
        deletion_generation,
    })
}

// Reads return Redis' remaining idle lifetime without refreshing it. Only an
// admitted mutation refreshes TTL, so rejected or disconnected reads cannot
// extend a mirror's last trusted synchronization deadline.
const READ: &str = r#"
if redis.call('EXISTS', KEYS[3]) == 1 then return {-1} end
local index_type = redis.call('TYPE', KEYS[2]).ok
if index_type ~= 'none' and index_type ~= 'set' then return {-1} end
local barrier = '0'
if redis.call('EXISTS', KEYS[1]) == 0 then return {} end
if redis.call('TYPE', KEYS[1]).ok ~= 'hash' or index_type ~= 'set'
  or redis.call('SISMEMBER', KEYS[2], KEYS[1]) ~= 1 then return {-1} end
local value = redis.call('HMGET', KEYS[1], 'state_epoch', 'branch_id', 'revision', 'deletion_generation', 'payload')
local ttl = redis.call('PTTL', KEYS[1])
if ttl == 0 or ttl == -2 then return {} end
if ttl < 0 or value[4] ~= barrier then return {-1} end
for i = 1, 5 do if not value[i] then return {-1} end end
value[6] = ttl
return value
"#;

const WRITE: &str = r#"
if redis.call('EXISTS', KEYS[3]) == 1 then return {0} end
local barrier = '0'
if barrier ~= ARGV[5] then return {0} end
local index_type = redis.call('TYPE', KEYS[2]).ok
if index_type ~= 'none' and index_type ~= 'set' then return {0} end
local proof_epoch = ARGV[8] == '1' and '' or ARGV[2]
local fingerprint = redis.sha1hex(proof_epoch .. ':' .. ARGV[3] .. ':' .. ARGV[4] .. ':' .. ARGV[5] .. ':' .. ARGV[6] .. ':' .. ARGV[8] .. ':' .. ARGV[9])
local exists = redis.call('EXISTS', KEYS[1]) == 1
if exists then
  if redis.call('TYPE', KEYS[1]).ok ~= 'hash' or index_type ~= 'set'
    or redis.call('SISMEMBER', KEYS[2], KEYS[1]) ~= 1 then return {0} end
  local current = redis.call('HMGET', KEYS[1], 'state_epoch', 'branch_id', 'revision', 'deletion_generation')
  if current[2] ~= ARGV[3] or current[4] ~= barrier then return {0} end
  local duplicate = redis.call('HGET', KEYS[1], 'op:' .. ARGV[1])
  if duplicate then
    if redis.call('HGET', KEYS[1], 'proof:' .. ARGV[1]) ~= fingerprint then return {0} end
    return {2, current[1], current[2], duplicate, barrier}
  end
  if ARGV[8] == '1' or current[1] ~= ARGV[2] or current[3] ~= ARGV[4] then return {0} end
elseif ARGV[8] ~= '1' or ARGV[4] ~= '0' then
  return {0}
end
redis.call('HSET', KEYS[1], 'state_epoch', ARGV[2], 'branch_id', ARGV[3], 'revision', ARGV[4], 'deletion_generation', barrier, 'payload', ARGV[6], 'source_revision', ARGV[9])
redis.call('HINCRBY', KEYS[1], 'revision', 1)
local revision = redis.call('HGET', KEYS[1], 'revision')
redis.call('HSET', KEYS[1], 'op:' .. ARGV[1], revision, 'proof:' .. ARGV[1], fingerprint)
local cursor = tonumber(redis.call('HGET', KEYS[1], 'op_cursor') or '0')
local slot = 'slot:' .. tostring(cursor % 32)
local previous = redis.call('HGET', KEYS[1], slot)
if previous then redis.call('HDEL', KEYS[1], 'op:' .. previous, 'proof:' .. previous) end
redis.call('HSET', KEYS[1], slot, ARGV[1], 'op_cursor', tostring((cursor + 1) % 32))
redis.call('PEXPIRE', KEYS[1], ARGV[7])
redis.call('SADD', KEYS[2], KEYS[1])
local index_ttl = redis.call('PTTL', KEYS[2])
if index_ttl < tonumber(ARGV[7]) then redis.call('PEXPIRE', KEYS[2], ARGV[7]) end
return {1, ARGV[2], ARGV[3], revision, barrier}
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared_redis::RedisConfig;
    use std::path::PathBuf;
    use tokio_util::sync::CancellationToken;

    fn scope() -> ExecutionScope {
        ExecutionScope::new(
            Instant::now() + Duration::from_secs(5),
            CancellationToken::new(),
        )
    }

    fn fixture_client() -> Arc<SharedRedis> {
        let manifest = std::env::var_os("HIROUTE_REDIS_FIXTURE_MANIFEST")
            .expect("real Redis acceptance requires its isolated fixture manifest");
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(manifest).unwrap()).unwrap();
        let user = &manifest["users"]["gateway"];
        let config = RedisConfig::new(
            manifest["url"].as_str().unwrap().into(),
            user["username"].as_str().unwrap().into(),
            PathBuf::from(user["password_file"].as_str().unwrap()),
            PathBuf::from(manifest["tls"]["ca_file"].as_str().unwrap()),
            manifest["prefix"].as_str().unwrap().into(),
        );
        SharedRedis::new(config).unwrap()
    }

    fn args(
        epoch: &str,
        branch: &str,
        revision: u64,
        payload: &[u8],
        create: bool,
    ) -> Vec<Vec<u8>> {
        vec![
            epoch.as_bytes().to_vec(),
            branch.as_bytes().to_vec(),
            revision.to_string().into_bytes(),
            b"0".to_vec(),
            payload.to_vec(),
            b"3600000".to_vec(),
            u8::from(create).to_string().into_bytes(),
            b"1".to_vec(),
        ]
    }

    fn status(value: &RedisValue) -> i64 {
        let RedisValue::Array(values) = value else {
            panic!("expected script outcome array");
        };
        let RedisValue::Integer(status) = values[0] else {
            panic!("expected script outcome status");
        };
        status
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires an isolated running TLS Redis fixture manifest"]
    async fn real_hold_cas_ttl_idempotence_privacy_and_deletion() {
        let first = fixture_client();
        let second = fixture_client();
        let script = RedisScript::new(WRITE);
        let read = RedisScript::new(READ);
        let epoch = new_op_id().unwrap();
        let branch = new_op_id().unwrap();
        let root = format!("{}session:{{t26-native}}:{epoch}", first.prefix());
        let keys = vec![
            format!("{root}:hold:{branch}"),
            format!("{root}:index"),
            format!("{root}:barrier"),
        ];
        let digest = [42_u8; 32];
        let value: SharedHoldValue = serde_json::from_value(serde_json::json!({
            "schema": 1, "fingerprint_stamp": {"algorithm":"hmac-sha256","input_version":1,"key_epoch":1}, "cycle": 1, "checkpoint_revision": 1, "value_version": 1,
            "instruction_digest": digest, "message_count": 2,
            "history_digest": digest, "semantic_history_digest": digest,
            "native": {"turn": digest, "checkpoint": digest, "generation": 1,
                "compacted": false, "requires_checkpoint": false, "user_origin": 0,
                "branch_leaf": null, "branch_path": null},
            "preference_digest": digest, "hint_valid": true, "cleaned_prefix_len": 1
        }))
        .unwrap();
        let payload = serde_json::to_vec(&value).unwrap();
        let create = args(&epoch, &branch, 0, &payload, true);
        let op_id = new_op_id().unwrap();
        let result = first
            .eval(&script, &keys, &create, &op_id, &scope())
            .await
            .unwrap();
        assert_eq!(status(&result), 1);
        let duplicate = second
            .eval(&script, &keys, &create, &op_id, &scope())
            .await
            .unwrap();
        assert_eq!(
            status(&duplicate),
            2,
            "lost ACK returns the original revision"
        );
        let mut changed = create.clone();
        changed[4] = b"different-payload".to_vec();
        assert_eq!(
            status(
                &second
                    .eval(&script, &keys, &changed, &op_id, &scope())
                    .await
                    .unwrap()
            ),
            0
        );

        let loaded = second
            .eval(&read, &keys, &[], "read", &scope())
            .await
            .unwrap();
        let RedisValue::Array(fields) = loaded else {
            panic!("expected read array")
        };
        assert_eq!(fields[4], RedisValue::Bytes(payload.clone()));
        assert!(matches!(fields[5], RedisValue::Integer(ttl) if (1..=3_600_000).contains(&ttl)));
        let inspect = RedisScript::new(
            "return {redis.call('PTTL',KEYS[1]),redis.call('PTTL',KEYS[2]),redis.call('SCARD',KEYS[2]),redis.call('HGETALL',KEYS[1])}",
        );
        let inspected = second
            .eval(&inspect, &keys, &[], "inspect", &scope())
            .await
            .unwrap();
        let RedisValue::Array(inspected) = inspected else {
            panic!("expected inspection array")
        };
        assert!(matches!(inspected[0], RedisValue::Integer(ttl) if (1..=3_600_000).contains(&ttl)));
        assert!(matches!(inspected[1], RedisValue::Integer(ttl) if (1..=3_600_000).contains(&ttl)));
        assert_eq!(inspected[2], RedisValue::Integer(1));
        let text = std::str::from_utf8(&payload).unwrap();
        assert!(
            !text.contains("prompt")
                && !text.contains("candidate_id")
                && !text.contains("credential")
        );

        let update = args(&epoch, &branch, 1, &payload, false);
        let op_a = new_op_id().unwrap();
        let op_b = new_op_id().unwrap();
        let scope_a = scope();
        let scope_b = scope();
        let (a, b) = tokio::join!(
            first.eval(&script, &keys, &update, &op_a, &scope_a),
            second.eval(&script, &keys, &update, &op_b, &scope_b)
        );
        let mut outcomes = [status(&a.unwrap()), status(&b.unwrap())];
        outcomes.sort();
        assert_eq!(outcomes, [0, 1], "one concurrent base revision wins");

        // The bounded recent window must not silently reapply an old operation.
        for revision in 2..=34 {
            let update = args(&epoch, &branch, revision, &payload, false);
            let op = new_op_id().unwrap();
            assert_eq!(
                status(
                    &first
                        .eval(&script, &keys, &update, &op, &scope())
                        .await
                        .unwrap()
                ),
                1
            );
        }
        assert_eq!(
            status(
                &second
                    .eval(&script, &keys, &create, &op_id, &scope())
                    .await
                    .unwrap()
            ),
            0
        );
        let counts = RedisScript::new(
            "return {redis.call('HLEN',KEYS[1]),redis.call('HGET',KEYS[1],'revision')}",
        );
        let count = first
            .eval(&counts, &keys, &[], "count", &scope())
            .await
            .unwrap();
        assert_eq!(
            count,
            RedisValue::Array(vec![
                RedisValue::Integer(103),
                RedisValue::Bytes(b"35".to_vec())
            ])
        );

        let expire = RedisScript::new("return redis.call('PEXPIRE',KEYS[1],1)");
        first
            .eval(&expire, &keys, &[], "expire", &scope())
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(
            second
                .eval(&read, &keys, &[], "read", &scope())
                .await
                .unwrap(),
            RedisValue::Array(vec![])
        );
        let old = args(&epoch, &branch, 35, &payload, false);
        assert_eq!(
            status(
                &first
                    .eval(&script, &keys, &old, &new_op_id().unwrap(), &scope())
                    .await
                    .unwrap()
            ),
            0
        );
        let next_epoch = new_op_id().unwrap();
        let recreated = args(&next_epoch, &branch, 0, &payload, true);
        assert_eq!(
            status(
                &second
                    .eval(&script, &keys, &recreated, &new_op_id().unwrap(), &scope())
                    .await
                    .unwrap()
            ),
            1
        );
        assert_eq!(
            status(
                &first
                    .eval(&script, &keys, &old, &new_op_id().unwrap(), &scope())
                    .await
                    .unwrap()
            ),
            0
        );
        let orphan = RedisScript::new(
            "redis.call('SREM',KEYS[2],KEYS[1]);return redis.call('HGETALL',KEYS[1])",
        );
        let retained = first
            .eval(&orphan, &keys, &[], "orphan", &scope())
            .await
            .unwrap();
        assert_eq!(
            second
                .eval(&read, &keys, &[], "read", &scope())
                .await
                .unwrap(),
            RedisValue::Array(vec![RedisValue::Integer(-1)])
        );
        let current = args(&next_epoch, &branch, 1, &payload, false);
        assert_eq!(
            status(
                &first
                    .eval(&script, &keys, &current, &new_op_id().unwrap(), &scope())
                    .await
                    .unwrap()
            ),
            0
        );
        let inspect = RedisScript::new("return redis.call('HGETALL',KEYS[1])");
        assert_eq!(
            first
                .eval(&inspect, &keys, &[], "inspect", &scope())
                .await
                .unwrap(),
            retained
        );
        let reindex = RedisScript::new("return redis.call('SADD',KEYS[2],KEYS[1])");
        first
            .eval(&reindex, &keys, &[], "reindex", &scope())
            .await
            .unwrap();
        first
            .set(
                &keys[2],
                b"deleted-generation-1",
                Duration::from_secs(60),
                &scope(),
            )
            .await
            .unwrap();
        assert_eq!(
            second
                .eval(&read, &keys, &[], "read", &scope())
                .await
                .unwrap(),
            RedisValue::Array(vec![RedisValue::Integer(-1)])
        );
        let current = args(&next_epoch, &branch, 1, &payload, false);
        assert_eq!(
            status(
                &first
                    .eval(&script, &keys, &current, &new_op_id().unwrap(), &scope())
                    .await
                    .unwrap()
            ),
            0
        );
        let cleanup = RedisScript::new("return redis.call('DEL',KEYS[1],KEYS[2],KEYS[3])");
        first
            .eval(&cleanup, &keys, &[], "cleanup", &scope())
            .await
            .unwrap();
    }
}
