//! Async persistence around the one local state machine. No memory lock crosses I/O.
use super::*;
use crate::ports::ExecutionScope;
use crate::server::remote::bundle::{IdentityKeyVersion, SessionIdentity, SharedStateIdentityKey};
use crate::shared_redis::{
    RedisError, RedisErrorCode, RedisOutcome, RedisScript, RedisValue, SharedRedis, random_hex,
};
use crate::shared_state::{SessionFamily, SessionKeys};
use sha2::Digest;
use std::sync::LazyLock;

static READ_SCRIPT: LazyLock<RedisScript> =
    LazyLock::new(|| RedisScript::new(include_str!("shared/read.lua")));
static CAS_SCRIPT: LazyLock<RedisScript> =
    LazyLock::new(|| RedisScript::new(include_str!("shared/cas.lua")));
static GAP_SCRIPT: LazyLock<RedisScript> =
    LazyLock::new(|| RedisScript::new(include_str!("shared/gap.lua")));

const SLOT_COUNT: usize = 64;
const MAX_SHARD_MIRRORS: usize = 16;
const OP_WINDOW: usize = 64;
const WRITE_WINDOW: Duration = Duration::from_secs(5);

pub(super) struct SharedSlots([Mutex<SlotShard>; SLOT_COUNT]);

impl SharedSlots {
    pub(super) fn clear_mirrors(&self) {
        for slot in &self.0 {
            slot.lock().mirrors.clear();
        }
    }
}

#[derive(Default)]
struct SlotShard {
    busy: std::collections::HashSet<AgentTurnHistoryKey>,
    mirrors: std::collections::HashMap<AgentTurnHistoryKey, Mirror>,
}
#[derive(Clone)]
struct Mirror {
    epoch: String,
    revision: u64,
    expires: Instant,
}

pub(crate) struct SharedHistoryLease {
    store: Arc<AgentTurnHistoryStore>,
    slots: Arc<SharedSlots>,
    slot: usize,
    scope: AgentTurnHistoryKey,
    redis: Arc<SharedRedis>,
    keys: [String; 4],
    identity: SharedStateIdentityKey,
    version: IdentityKeyVersion,
    epoch: String,
    revision: u64,
    redis_clock: Option<(u64, Instant)>,
    offline: bool,
    trusted_until: Option<Instant>,
    gap: String,
    settled: bool,
    active: bool,
}

impl AgentTurnHistoryStore {
    /// Busy/colliding slots lose only optional history, never the model execution.
    pub(crate) async fn checkout_shared(
        self: &Arc<Self>,
        redis: Arc<SharedRedis>,
        identity: &SessionIdentity,
        scope: &AgentTurnHistoryKey,
        execution: &ExecutionScope,
    ) -> Option<SharedHistoryLease> {
        let state_identity = identity.agent_history()?;
        if !state_identity.writable_for(identity.version()) {
            return None;
        }
        let namespace = SessionKeys::new(redis.prefix(), identity).ok()?;
        let state_key = namespace
            .state(SessionFamily::AgentHistory, state_identity)
            .ok()?;
        let keys = [
            state_key.clone(),
            namespace.index(),
            namespace.barrier(),
            format!("{state_key}:gap"),
        ];
        let slots = {
            let mut retained = self.shared_slots.lock();
            if let Some(slots) = retained.as_ref() {
                slots.clone()
            } else {
                let reserve = size_of::<SharedSlots>() + SLOT_COUNT * 32;
                let mut inner = self.inner.lock();
                inner.evict_to_budget(self.max_memory_bytes.saturating_sub(reserve), None);
                if inner.accounted_bytes.saturating_add(reserve) > self.max_memory_bytes {
                    return None;
                }
                inner.accounted_bytes += reserve;
                inner.note_peak();
                let slots = Arc::new(SharedSlots(std::array::from_fn(|_| {
                    Mutex::new(SlotShard::default())
                })));
                *retained = Some(slots.clone());
                slots
            }
        };
        let slot = usize::from(scope.0[0]) % SLOT_COUNT;
        let mirror = {
            let mut state = slots.0[slot].lock();
            if !state.busy.insert(scope.clone()) {
                None
            } else {
                let now = Instant::now();
                Some(
                    state
                        .mirrors
                        .get(scope)
                        .filter(|mirror| mirror.expires > now)
                        .cloned(),
                )
            }
        };
        let Some(mirror) = mirror else {
            mark_gap(&redis, &keys, self.idle_ttl, execution).await;
            return None;
        };
        let mut lease = SharedHistoryLease {
            store: self.clone(),
            slots,
            slot,
            scope: scope.clone(),
            redis,
            keys,
            identity: state_identity.clone(),
            version: identity.version().clone(),
            epoch: String::new(),
            revision: 0,
            redis_clock: None,
            offline: false,
            trusted_until: None,
            gap: String::new(),
            settled: false,
            active: false,
        };
        let started = Instant::now();
        let read = lease.read(execution).await;
        if read.is_ok() {
            // A positive Redis reply supersedes any stale offline mirror,
            // including unreadable content and deletion.
            lease.slots.0[slot].lock().mirrors.remove(scope);
        }
        match read {
            Ok(Read::Loaded {
                epoch,
                revision,
                payload,
                now_ms,
                captured_ms,
                ttl_ms,
                gap,
                ..
            }) => {
                let _reservation =
                    self.reserve_shared_bytes(payload.len().saturating_mul(8), scope)?;
                let payload = lease.redis.decode_content(&lease.keys[0], payload).ok()?;
                let snapshot = OwnedScopeSnapshot::decode(&payload, scope).ok()?;
                if !snapshot.matches_epoch(lease.version.key_epoch()) {
                    return None;
                }
                let elapsed = Duration::from_millis(now_ms.saturating_sub(captured_ms))
                    .saturating_add(started.elapsed());
                self.install_shared_scope(snapshot, elapsed, Instant::now())
                    .ok()?;
                if !gap.is_empty() {
                    self.note_capture_gap(scope);
                }
                lease.gap = gap;
                lease.epoch = epoch;
                lease.revision = revision;
                lease.redis_clock = Some((now_ms, started));
                let expires = started.checked_add(Duration::from_millis(ttl_ms))?;
                lease.trusted_until = Some(expires);
                lease.remember(expires);
            }
            Ok(Read::Missing { now_ms, gap }) => {
                // Expiry/recreation cannot resurrect a previous local tuple or branch.
                self.discard_shared_scope(scope)?;
                lease.epoch = random_hex::<16>()?;
                lease.redis_clock = Some((now_ms, started));
                lease.gap = gap;
            }
            Err(error)
                if matches!(
                    error.code,
                    RedisErrorCode::Unavailable | RedisErrorCode::Timeout
                ) =>
            {
                let mirror = mirror?;
                if mirror.expires <= Instant::now() {
                    return None;
                }
                lease.trusted_until = Some(mirror.expires);
                lease.epoch = mirror.epoch;
                lease.revision = mirror.revision;
                lease.offline = true;
            }
            Ok(Read::Rejected) | Err(_) => return None,
        }
        lease.active = true;
        Some(lease)
    }

    fn discard_shared_scope(&self, scope: &AgentTurnHistoryKey) -> Option<()> {
        let mut inner = self.inner.lock();
        if inner
            .scope_entries(scope)
            .any(|(_, entry)| entry.pending_request.is_some() || entry.snapshot_pins > 0)
        {
            return None;
        }
        let keys = inner
            .scope_entries(scope)
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();
        for key in keys {
            inner.remove(&key);
        }
        Some(())
    }
}

impl SharedHistoryLease {
    pub(crate) fn has_gap(&self) -> bool {
        !self.gap.is_empty()
    }
    /// Offline reuse needs this request's full accepted-response/tool proof, as well as
    /// the original trusted TTL. Mere session identity or a cached decision is insufficient.
    pub(crate) fn permits(
        &self,
        analyzed: &super::super::projection::AnalyzedRequest,
        inputs: &TurnDecisionInputs,
    ) -> bool {
        !self.offline
            || (self
                .trusted_until
                .is_some_and(|until| until > Instant::now())
                && self
                    .store
                    .shared_continuity_proven(&self.scope, analyzed, inputs))
    }

    async fn read(&self, execution: &ExecutionScope) -> Result<Read, RedisError> {
        let args = self.identity_args();
        let value = self
            .redis
            .eval(&READ_SCRIPT, &self.keys, &args, "read", execution)
            .await?;
        // Bad remote metadata is a positive rejection, never an offline cache hint.
        Ok(Self::validated_read(
            Read::parse(value).unwrap_or(Read::Rejected),
        ))
    }

    fn validated_read(read: Read) -> Read {
        match read {
            Read::Loaded {
                ref payload,
                ref hash,
                now_ms,
                captured_ms,
                ttl_ms,
                ..
            } if digest(payload) != *hash
                || captured_ms > now_ms
                || ttl_ms == 0
                || ttl_ms > 2_147_483_647 =>
            {
                Read::Rejected
            }
            read => read,
        }
    }

    fn identity_args(&self) -> Vec<Vec<u8>> {
        vec![
            self.version.workspace_id().as_bytes().to_vec(),
            self.version.control_epoch().as_bytes().to_vec(),
            self.version.key_epoch().to_string().into_bytes(),
        ]
    }
    fn remember(&self, expires: Instant) {
        let mut shard = self.slots.0[self.slot].lock();
        if !shard.mirrors.contains_key(&self.scope) && shard.mirrors.len() >= MAX_SHARD_MIRRORS {
            let now = Instant::now();
            shard.mirrors.retain(|_, mirror| mirror.expires > now);
            if shard.mirrors.len() >= MAX_SHARD_MIRRORS
                && let Some(oldest) = shard
                    .mirrors
                    .iter()
                    .min_by_key(|(_, mirror)| mirror.expires)
                    .map(|(key, _)| key.clone())
            {
                shard.mirrors.remove(&oldest);
            }
        }
        shard.mirrors.insert(
            self.scope.clone(),
            Mirror {
                epoch: self.epoch.clone(),
                revision: self.revision,
                expires,
            },
        );
    }

    /// Reconcile an unknown write only with the exact frozen operation and payload.
    /// CAS conflict never causes replay, merge or a fresh mutation identity.
    pub(crate) async fn commit(mut self, ticket: &AgentTurnTicket, execution: &ExecutionScope) {
        if self.write(ticket, execution).await {
            self.settled = true;
        } else {
            self.store.note_capture_gap(&self.scope);
            mark_gap(&self.redis, &self.keys, self.store.idle_ttl, execution).await;
            self.settled = true;
        }
    }

    async fn write(&mut self, ticket: &AgentTurnTicket, execution: &ExecutionScope) -> bool {
        if !self.identity.writable_for(&self.version) {
            return false;
        }
        let branch_id = {
            let inner = self.store.inner.lock();
            let Some(entry) = inner.entries.get(&ticket.key) else {
                return false;
            };
            if entry.entry_token != ticket.entry_token
                || entry.revision != ticket.revision
                || entry.active.agent_turn_id != ticket.agent_turn_id
                || entry.pending_request.is_some()
            {
                return false;
            }
            entry.branch_id.clone()
        };
        let (now_ms, gap) = if let Some((base_now_ms, anchor)) = self.redis_clock {
            let elapsed_ms = u64::try_from(anchor.elapsed().as_millis()).unwrap_or(u64::MAX);
            (base_now_ms.saturating_add(elapsed_ms), self.gap.clone())
        } else {
            // Offline mirror fallback has no Redis clock sample; verify live state first.
            let Ok(read) = self.read(execution).await else {
                return false;
            };
            match read {
                Read::Missing { now_ms, gap } if self.revision == 0 => (now_ms, gap),
                Read::Loaded {
                    epoch,
                    revision,
                    now_ms,
                    gap,
                    ..
                } if epoch == self.epoch && revision == self.revision => (now_ms, gap),
                _ => return false,
            }
        };
        if !gap.is_empty() {
            self.store.note_capture_gap(&self.scope);
        }
        let reservation_bytes = self
            .store
            .inner
            .lock()
            .scope_entries(&self.scope)
            .map(|(_, entry)| entry.accounted_bytes)
            .sum::<usize>()
            .saturating_mul(8);
        let Some(_reservation) = self
            .store
            .reserve_shared_bytes(reservation_bytes, &self.scope)
        else {
            return false;
        };
        let captured = Instant::now();
        let Ok(payload) = self
            .store
            .capture_shared_scope(&self.scope, captured)
            .and_then(|snapshot| snapshot.encode())
        else {
            return false;
        };
        let Ok(payload) = self.redis.encode_content(&self.keys[0], payload) else {
            return false;
        };
        let Some(op_id) = random_hex::<16>() else {
            return false;
        };
        let ttl = self.store.idle_ttl.as_millis().min(2_147_483_647) as u64;
        let hash = digest(&payload);
        let mut args = self.identity_args();
        args.extend([
            self.epoch.as_bytes().to_vec(),
            self.revision.to_string().into_bytes(),
            if self.revision == 0 {
                b"1".to_vec()
            } else {
                b"0".to_vec()
            },
            payload,
            hash.into_bytes(),
            ttl.to_string().into_bytes(),
            OP_WINDOW.to_string().into_bytes(),
            now_ms
                .saturating_add(ttl.min(WRITE_WINDOW.as_millis() as u64))
                .to_string()
                .into_bytes(),
            captured.elapsed().as_millis().to_string().into_bytes(),
            branch_id.as_bytes().to_vec(),
            gap.into_bytes(),
        ]);
        if !self.identity.writable_for(&self.version) {
            return false;
        }
        let script = &*CAS_SCRIPT;
        let result = self
            .redis
            .eval(script, &self.keys, &args, &op_id, execution)
            .await;
        let result = match result {
            Err(error) if error.outcome == RedisOutcome::Unknown => {
                if !self.identity.writable_for(&self.version) {
                    return false;
                }
                self.redis
                    .eval(script, &self.keys, &args, &op_id, execution)
                    .await
            }
            other => other,
        };
        if let Ok(RedisValue::Array(values)) = result
            && values.len() == 3
            && values[0].as_str() == Some("applied")
            && values[1].as_str() == Some(self.epoch.as_str())
            && let Some(revision) = values[2].as_u64_str()
            && Some(revision) == self.revision.checked_add(1)
        {
            self.revision = revision;
            self.remember(captured + self.store.idle_ttl);
            return true;
        }
        false
    }
}

impl Drop for SharedHistoryLease {
    fn drop(&mut self) {
        if !self.settled {
            self.store.note_capture_gap(&self.scope);
            if self.active
                && let Ok(runtime) = tokio::runtime::Handle::try_current()
            {
                let redis = self.redis.clone();
                let keys = self.keys.clone();
                let ttl = self.store.idle_ttl;
                runtime.spawn(async move {
                    let execution = ExecutionScope::new(
                        Instant::now() + Duration::from_millis(500),
                        tokio_util::sync::CancellationToken::new(),
                    );
                    mark_gap(&redis, &keys, ttl, &execution).await;
                });
            }
        }
        self.slots.0[self.slot].lock().busy.remove(&self.scope);
    }
}

enum Read {
    Missing {
        now_ms: u64,
        gap: String,
    },
    Loaded {
        epoch: String,
        revision: u64,
        payload: Vec<u8>,
        hash: String,
        now_ms: u64,
        captured_ms: u64,
        ttl_ms: u64,
        gap: String,
    },
    Rejected,
}
impl Read {
    fn parse(value: RedisValue) -> Result<Self, ()> {
        let RedisValue::Array(mut values) = value else {
            return Err(());
        };
        let number = |i: usize| values.get(i).and_then(RedisValue::as_u64_str).ok_or(());
        match values.first().and_then(RedisValue::as_str) {
            Some("missing") if values.len() == 3 => Ok(Self::Missing {
                now_ms: number(1)?,
                gap: values[2].as_str().ok_or(())?.into(),
            }),
            Some("loaded") if values.len() == 9 => {
                let epoch = values[1].as_str().ok_or(())?;
                if epoch.len() != 32
                    || !epoch
                        .bytes()
                        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
                {
                    return Ok(Self::Rejected);
                }
                let epoch = epoch.to_owned();
                let revision = number(2)?;
                let hash = values[4].as_str().ok_or(())?.to_owned();
                let now_ms = number(5)?;
                let captured_ms = number(6)?;
                let ttl_ms = number(7)?;
                let gap = values[8].as_str().ok_or(())?.to_owned();
                let RedisValue::Bytes(payload) = values.swap_remove(3) else {
                    return Ok(Self::Rejected);
                };
                Ok(Self::Loaded {
                    epoch,
                    revision,
                    payload,
                    hash,
                    now_ms,
                    captured_ms,
                    ttl_ms,
                    gap,
                })
            }
            _ => Ok(Self::Rejected),
        }
    }
}
fn digest(payload: &[u8]) -> String {
    format!("{:x}", Sha256::digest(payload))
}

#[cfg(all(test, unix))]
#[path = "shared/protocol_tests.rs"]
mod protocol_tests;

struct Reservation {
    inner: Weak<Mutex<StoreInner>>,
    bytes: usize,
}
impl Drop for Reservation {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.upgrade() {
            let mut inner = inner.lock();
            inner.accounted_bytes = inner.accounted_bytes.saturating_sub(self.bytes);
        }
    }
}
impl AgentTurnHistoryStore {
    fn reserve_shared_bytes(
        &self,
        bytes: usize,
        scope: &AgentTurnHistoryKey,
    ) -> Option<Reservation> {
        let mut inner = self.inner.lock();
        inner.evict_to_budget_with_scope(
            self.max_memory_bytes.saturating_sub(bytes),
            None,
            Some(scope),
        );
        if inner.accounted_bytes.saturating_add(bytes) > self.max_memory_bytes {
            return None;
        }
        inner.accounted_bytes += bytes;
        inner.note_peak();
        Some(Reservation {
            inner: Arc::downgrade(&self.inner),
            bytes,
        })
    }
}
async fn mark_gap(
    redis: &Arc<SharedRedis>,
    keys: &[String; 4],
    ttl: Duration,
    execution: &ExecutionScope,
) {
    let Some(op) = random_hex::<16>() else {
        return;
    };
    let args = [ttl.as_millis().min(2_147_483_647).to_string().into_bytes()];
    let _ = redis.eval(&GAP_SCRIPT, keys, &args, &op, execution).await;
}

#[cfg(test)]
mod budget_tests {
    use super::*;
    #[test]
    fn optional_snapshot_reservation_releases_without_exceeding_store_budget() {
        let store = AgentTurnHistoryStore::new(100_000, Duration::from_secs(60));
        let scope = AgentTurnHistoryKey([23; 32]);
        let before = store.inner.lock().accounted_bytes;
        let reservation = store.reserve_shared_bytes(20_000, &scope).unwrap();
        assert_eq!(store.inner.lock().accounted_bytes, before + 20_000);
        assert!(store.reserve_shared_bytes(100_000, &scope).is_none());
        assert!(store.inner.lock().peak_accounted_bytes <= 100_000);
        drop(reservation);
        assert_eq!(store.inner.lock().accounted_bytes, before);
    }
}
