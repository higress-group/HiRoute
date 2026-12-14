//! Shared target health. Redis recovery always reads remote authority before new writes.
mod redis;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use parking_lot::Mutex;
use sha2::{Digest, Sha256};

use crate::ports::{
    CasOutcome, ExecutionScope, ProbeLeaseOutcome, RuntimeHealth, RuntimeStateEntry,
    RuntimeStateError, RuntimeStateKey, RuntimeStateStore,
};
use crate::shared_redis::{RedisScript, SharedRedis};

const LOCAL_GENERATION: u64 = 1 << 63;

/// Dispatches pinned workspace/control epochs into independent shared authorities.
pub struct RedisRuntimeStateStore {
    client: Arc<SharedRedis>,
    namespaces: Mutex<BTreeMap<String, Arc<NamespaceStore>>>,
}

impl RedisRuntimeStateStore {
    pub fn new(client: Arc<SharedRedis>) -> Self {
        Self {
            client,
            namespaces: Mutex::new(BTreeMap::new()),
        }
    }

    fn store(&self, namespace: &str) -> Result<Arc<NamespaceStore>, RuntimeStateError> {
        let mut stores = self.namespaces.lock();
        if let Some(store) = stores.get(namespace) {
            return Ok(store.clone());
        }
        let store = Arc::new(NamespaceStore::new(self.client.clone(), namespace)?);
        stores.insert(namespace.to_owned(), store.clone());
        Ok(store)
    }

    fn scoped_store(
        &self,
        scope: &ExecutionScope,
    ) -> Result<Arc<NamespaceStore>, RuntimeStateError> {
        self.store(
            scope
                .runtime_state_namespace()
                .ok_or(RuntimeStateError::Rejected)?,
        )
    }

    pub fn redis_keys(
        &self,
        key: &RuntimeStateKey,
        namespace: &str,
    ) -> Result<[String; 3], RuntimeStateError> {
        Ok(self.store(namespace)?.redis_keys(key))
    }
}

#[async_trait]
impl RuntimeStateStore for RedisRuntimeStateStore {
    async fn read(
        &self,
        key: &RuntimeStateKey,
        scope: &ExecutionScope,
    ) -> Result<RuntimeStateEntry, RuntimeStateError> {
        self.scoped_store(scope)?.read(key, scope).await
    }
    async fn compare_and_swap(
        &self,
        key: &RuntimeStateKey,
        expected: u64,
        next: RuntimeStateEntry,
        scope: &ExecutionScope,
    ) -> Result<CasOutcome, RuntimeStateError> {
        self.scoped_store(scope)?
            .compare_and_swap(key, expected, next, scope)
            .await
    }
    async fn acquire_probe_lease(
        &self,
        key: &RuntimeStateKey,
        expected: u64,
        now: Instant,
        duration: Duration,
        scope: &ExecutionScope,
    ) -> Result<ProbeLeaseOutcome, RuntimeStateError> {
        self.scoped_store(scope)?
            .acquire_probe_lease(key, expected, now, duration, scope)
            .await
    }
}

#[derive(Default)]
struct LocalState {
    entries: BTreeMap<RuntimeStateKey, RuntimeStateEntry>,
    generation: u64,
    owned_probes: BTreeMap<RuntimeStateKey, OwnedProbe>,
    probe_expiries: BTreeSet<(Instant, RuntimeStateKey, u64)>,
}

#[derive(Clone, Copy)]
struct OwnedProbe {
    generation: u64,
    until: Instant,
}

impl LocalState {
    fn expire_probes(&mut self, now: Instant) {
        // Bound foreground cleanup independently of unrelated state growth.
        for _ in 0..32 {
            let Some((until, key, generation)) = self.probe_expiries.first().cloned() else {
                break;
            };
            if until > now {
                break;
            }
            self.probe_expiries.pop_first();
            if self
                .owned_probes
                .get(&key)
                .is_some_and(|probe| probe.generation == generation)
            {
                self.owned_probes.remove(&key);
            }
        }
    }

    fn probe_until(&mut self, key: &RuntimeStateKey, now: Instant) -> Option<Instant> {
        self.expire_probes(now);
        self.owned_probes
            .get(key)
            .filter(|probe| probe.until > now)
            .map(|probe| probe.until)
    }

    fn finish_probe(&mut self, key: &RuntimeStateKey, generation: u64) {
        if self
            .owned_probes
            .get(key)
            .is_some_and(|probe| probe.generation == generation)
        {
            let probe = self
                .owned_probes
                .remove(key)
                .expect("checked owned generation");
            self.probe_expiries
                .remove(&(probe.until, key.clone(), generation));
        }
    }

    fn own_probe(&mut self, key: &RuntimeStateKey, generation: u64, until: Instant) -> bool {
        self.expire_probes(Instant::now());
        if self
            .owned_probes
            .get(key)
            .is_some_and(|probe| probe.generation > generation)
        {
            return false;
        }
        if let Some(previous) = self
            .owned_probes
            .insert(key.clone(), OwnedProbe { generation, until })
        {
            self.probe_expiries
                .remove(&(previous.until, key.clone(), previous.generation));
        }
        self.probe_expiries.insert((until, key.clone(), generation));
        true
    }
}

/// Independent local circuit state is never replayed into Redis after an outage.
/// Remote generations occupy the lower half of u64, outage generations the upper half.
/// Persistent remote generation metadata prevents ABA when cooldown/lease keys expire.
struct NamespaceStore {
    client: Arc<SharedRedis>,
    namespace: String,
    script: RedisScript,
    local: Mutex<LocalState>,
}

impl NamespaceStore {
    pub fn new(
        client: Arc<SharedRedis>,
        namespace: impl Into<String>,
    ) -> Result<Self, RuntimeStateError> {
        let namespace = namespace.into();
        if namespace.is_empty() || namespace.chars().any(char::is_control) {
            return Err(RuntimeStateError::Rejected);
        }
        Ok(Self {
            client,
            namespace: format!("{:x}", Sha256::digest(namespace.as_bytes())),
            script: RedisScript::new(redis::SCRIPT),
            local: Mutex::new(LocalState::default()),
        })
    }

    /// The three business keys are exposed for operational TTL inspection.
    pub fn redis_keys(&self, key: &RuntimeStateKey) -> [String; 3] {
        let mut digest = Sha256::new();
        match key {
            RuntimeStateKey::Binding { stable_binding_id } => {
                digest.update(b"binding");
                field(&mut digest, stable_binding_id);
            }
            RuntimeStateKey::Credential {
                stable_binding_id,
                credential_ref,
                key_id,
                credential_generation,
            } => {
                digest.update(b"credential");
                field(&mut digest, stable_binding_id);
                field(&mut digest, credential_ref);
                field(&mut digest, key_id);
                digest.update(credential_generation.to_be_bytes());
            }
        }
        let stem = format!(
            "{}runtime:{{{}}}:{:x}",
            self.client.prefix(),
            self.namespace,
            digest.finalize()
        );
        [
            format!("{stem}:state"),
            format!("{stem}:cooldown"),
            format!("{stem}:lease"),
        ]
    }

    fn local_read(&self, key: &RuntimeStateKey) -> Result<RuntimeStateEntry, RuntimeStateError> {
        let mut local = self.local.lock();
        if !local
            .entries
            .get(key)
            .is_some_and(|entry| entry.generation >= LOCAL_GENERATION)
        {
            local.generation = local
                .generation
                .checked_add(1)
                .ok_or(RuntimeStateError::Rejected)?;
            let mut entry = local.entries.get(key).cloned().unwrap_or_default();
            // A shared lease can belong to another replica. Keep its observed
            // cooldown, but allocate independent probe ownership in this branch.
            entry.probe_lease_until = None;
            entry.generation = LOCAL_GENERATION
                .checked_add(local.generation)
                .ok_or(RuntimeStateError::Rejected)?;
            local.entries.insert(key.clone(), entry);
        }
        let mut entry = local
            .entries
            .get(key)
            .cloned()
            .ok_or(RuntimeStateError::Rejected)?;
        let now = Instant::now();
        let owned_probe = local.probe_until(key, now);
        entry.probe_lease_until =
            owned_probe.or_else(|| entry.probe_lease_until.filter(|until| *until > now));
        if owned_probe.is_some() && matches!(entry.health, RuntimeHealth::Active) {
            // Active normally bypasses probe acquisition. A confirmed own probe
            // must remain an admission fence even if a cached read was older.
            entry.health = RuntimeHealth::CoolingDown { until: now };
        }
        Ok(entry)
    }

    fn remember_remote(&self, key: &RuntimeStateKey, entry: &RuntimeStateEntry) {
        let mut local = self.local.lock();
        if local.entries.get(key).is_some_and(|current| {
            current.generation < LOCAL_GENERATION && current.generation > entry.generation
        }) {
            return;
        }
        local.entries.insert(key.clone(), entry.clone());
    }

    fn remember_failed_mutation(
        &self,
        key: &RuntimeStateKey,
        mut next: RuntimeStateEntry,
    ) -> Result<(), RuntimeStateError> {
        if matches!(next.health, RuntimeHealth::Active) {
            return Ok(());
        }
        let mut local = self.local.lock();
        if local.entries.get(key).is_some_and(|current| {
            current.generation >= LOCAL_GENERATION || current.generation >= next.generation
        }) {
            return Ok(());
        }
        local.generation = local
            .generation
            .checked_add(1)
            .ok_or(RuntimeStateError::Rejected)?;
        next.generation = LOCAL_GENERATION
            .checked_add(local.generation)
            .ok_or(RuntimeStateError::Rejected)?;
        local.entries.insert(key.clone(), next);
        Ok(())
    }
}

fn field(digest: &mut Sha256, value: &str) {
    digest.update((value.len() as u64).to_be_bytes());
    digest.update(value.as_bytes());
}

#[async_trait]
impl RuntimeStateStore for NamespaceStore {
    async fn read(
        &self,
        key: &RuntimeStateKey,
        scope: &ExecutionScope,
    ) -> Result<RuntimeStateEntry, RuntimeStateError> {
        scope
            .ensure_active()
            .map_err(|_| RuntimeStateError::Rejected)?;
        match self.remote_read(key, scope).await {
            Ok(entry) => {
                self.remember_remote(key, &entry);
                Ok(entry)
            }
            Err(RuntimeStateError::Unavailable) => {
                scope
                    .ensure_active()
                    .map_err(|_| RuntimeStateError::Rejected)?;
                self.local_read(key)
            }
            Err(error) => Err(error),
        }
    }

    async fn compare_and_swap(
        &self,
        key: &RuntimeStateKey,
        expected_generation: u64,
        next: RuntimeStateEntry,
        scope: &ExecutionScope,
    ) -> Result<CasOutcome, RuntimeStateError> {
        scope
            .ensure_active()
            .map_err(|_| RuntimeStateError::Rejected)?;
        if expected_generation.checked_add(1) != Some(next.generation) {
            return Ok(CasOutcome::Conflict);
        }
        // Feedback is called after this probe's provider attempt finishes. Only
        // its exact generation can release local ownership, even while offline.
        if next.probe_lease_until.is_none() {
            self.local.lock().finish_probe(key, expected_generation);
        }
        if expected_generation >= LOCAL_GENERATION {
            // Any successful remote read supersedes the local branch. A local permit can
            // only update the disconnected branch while remote authority is unavailable.
            match self.remote_read(key, scope).await {
                Ok(entry) => {
                    self.remember_remote(key, &entry);
                    return Ok(CasOutcome::Conflict);
                }
                Err(RuntimeStateError::Unavailable) => {}
                Err(error) => return Err(error),
            }
            scope
                .ensure_active()
                .map_err(|_| RuntimeStateError::Rejected)?;
            let mut local = self.local.lock();
            if local.entries.get(key).map(|entry| entry.generation) != Some(expected_generation)
                || local
                    .entries
                    .get(key)
                    .and_then(|entry| entry.probe_lease_until)
                    .is_some_and(|until| until <= Instant::now())
            {
                return Ok(CasOutcome::Conflict);
            }
            local.generation = local.generation.max(next.generation - LOCAL_GENERATION);
            local.entries.insert(key.clone(), next.clone());
            return Ok(CasOutcome::Applied {
                generation: next.generation,
            });
        }
        if next.generation >= LOCAL_GENERATION {
            return Err(RuntimeStateError::Rejected);
        }
        if self
            .local
            .lock()
            .entries
            .get(key)
            .is_some_and(|entry| entry.generation >= LOCAL_GENERATION)
        {
            if let Ok(entry) = self.remote_read(key, scope).await {
                self.remember_remote(key, &entry);
            }
            return Ok(CasOutcome::Conflict);
        }
        match self
            .remote_cas(key, expected_generation, &next, scope)
            .await
        {
            Ok(outcome) => {
                if matches!(outcome, CasOutcome::Applied { .. }) {
                    self.remember_remote(key, &next);
                }
                Ok(outcome)
            }
            Err(RuntimeStateError::Unavailable) => {
                scope
                    .ensure_active()
                    .map_err(|_| RuntimeStateError::Rejected)?;
                self.remember_failed_mutation(key, next)?;
                Err(RuntimeStateError::Unavailable)
            }
            Err(error) => Err(error),
        }
    }

    async fn acquire_probe_lease(
        &self,
        key: &RuntimeStateKey,
        expected_generation: u64,
        now: Instant,
        lease_duration: Duration,
        scope: &ExecutionScope,
    ) -> Result<ProbeLeaseOutcome, RuntimeStateError> {
        scope
            .ensure_active()
            .map_err(|_| RuntimeStateError::Rejected)?;
        if lease_duration.is_zero() {
            return Err(RuntimeStateError::Rejected);
        }
        if expected_generation >= LOCAL_GENERATION {
            match self.remote_read(key, scope).await {
                Ok(entry) => {
                    self.remember_remote(key, &entry);
                    return Ok(ProbeLeaseOutcome::Conflict);
                }
                Err(RuntimeStateError::Unavailable) => {}
                Err(error) => return Err(error),
            }
            scope
                .ensure_active()
                .map_err(|_| RuntimeStateError::Rejected)?;
            let mut local = self.local.lock();
            if local.probe_until(key, Instant::now()).is_some() {
                return Ok(ProbeLeaseOutcome::Busy);
            }
            let Some(entry) = local.entries.get_mut(key) else {
                return Ok(ProbeLeaseOutcome::Conflict);
            };
            if entry.generation != expected_generation {
                return Ok(ProbeLeaseOutcome::Conflict);
            }
            if entry.probe_lease_until.is_some_and(|until| until > now)
                || matches!(entry.health, RuntimeHealth::CoolingDown { until } if until > now)
            {
                return Ok(ProbeLeaseOutcome::Busy);
            }
            entry.generation = entry
                .generation
                .checked_add(1)
                .ok_or(RuntimeStateError::Rejected)?;
            entry.probe_lease_until = Some(
                now.checked_add(lease_duration)
                    .ok_or(RuntimeStateError::Rejected)?,
            );
            let generation = entry.generation;
            local.generation = local.generation.max(generation - LOCAL_GENERATION);
            return Ok(ProbeLeaseOutcome::Acquired { generation });
        }
        if self
            .local
            .lock()
            .entries
            .get(key)
            .is_some_and(|entry| entry.generation >= LOCAL_GENERATION)
        {
            if let Ok(entry) = self.remote_read(key, scope).await {
                self.remember_remote(key, &entry);
            }
            return Ok(ProbeLeaseOutcome::Conflict);
        }
        let outcome = self
            .remote_lease(key, expected_generation, lease_duration, scope)
            .await?;
        if let ProbeLeaseOutcome::Acquired { generation } = outcome {
            let until = Instant::now()
                .checked_add(lease_duration)
                .ok_or(RuntimeStateError::Rejected)?
                .min(scope.deadline());
            let mut local = self.local.lock();
            // An independent local probe may have started while the Redis ACK
            // was pending. Do not send this older acquisition alongside it.
            if local.entries.get(key).is_some_and(|entry| {
                entry.generation >= LOCAL_GENERATION
                    && entry
                        .probe_lease_until
                        .is_some_and(|until| until > Instant::now())
            }) {
                return Ok(ProbeLeaseOutcome::Busy);
            }
            if !local.own_probe(key, generation, until) {
                return Ok(ProbeLeaseOutcome::Conflict);
            }
        }
        Ok(outcome)
    }
}

#[cfg(all(test, unix))]
mod native_tests;

#[cfg(test)]
mod tests;
