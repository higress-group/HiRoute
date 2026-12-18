//! Disposable fingerprint evidence. Redis owns shared conflict merges, while
//! exact replay fingerprints can use a bounded, absolutely expiring local mirror.
use super::*;
use crate::ports::ExecutionScope;
use crate::server::remote::bundle::{SessionIdentity, SessionIdentityKeys, SharedStateIdentityKey};
use crate::shared_redis::{RedisScript, RedisValue, SharedRedis};
use crate::shared_state::{SessionFamily, SessionKeys};

const IDLE_TTL: Duration = Duration::from_secs(60 * 60);
const STATE_WAIT: Duration = Duration::from_millis(150);

type SharedValue = Option<(Option<ReasoningSource>, Option<Arc<SharedStateIdentityKey>>)>;

#[derive(Clone)]
pub(super) struct SharedReasoningScope {
    identities: Option<SessionIdentityKeys>,
    addresses: Vec<SharedAddress>,
    invalidation: Arc<Mutex<Option<u64>>>,
    denied: Arc<std::sync::atomic::AtomicBool>,
    revoked: Arc<std::sync::atomic::AtomicBool>,
}

#[derive(Clone)]
struct SharedAddress {
    identity: Option<Arc<SharedStateIdentityKey>>,
    #[cfg(test)]
    digest: String,
    namespace: AddressNamespace,
    version: Arc<Mutex<Option<StateVersion>>>,
    delivery_id: Arc<Mutex<Option<String>>>,
}

#[derive(Clone)]
enum AddressNamespace {
    Shared(Arc<SessionIdentity>),
    #[cfg(test)]
    Fixture(String),
}

#[derive(Clone)]
struct StateVersion {
    epoch: String,
    revision: i64,
    exists: bool,
}

impl SharedReasoningScope {
    pub(super) fn is_revoked(&self) -> bool {
        self.revoked.load(std::sync::atomic::Ordering::Acquire)
    }
    fn allowed(&self, invalidation: u64) -> bool {
        !self.denied.load(std::sync::atomic::Ordering::Acquire)
            && self
                .invalidation
                .lock()
                .is_none_or(|observed| observed == invalidation)
            && self.addresses.first().is_none_or(SharedAddress::writable)
    }

    pub(super) fn revoke(&self) {
        self.revoked
            .store(true, std::sync::atomic::Ordering::Release);
        self.deny();
    }

    pub(super) fn deny(&self) {
        self.denied
            .store(true, std::sync::atomic::Ordering::Release);
    }

    #[cfg(test)]
    pub(super) fn for_test(session: &str) -> Self {
        let digest = hex(&Sha256::digest(session.as_bytes()));
        Self {
            invalidation: Arc::new(Mutex::new(None)),
            denied: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            revoked: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            identities: None,
            addresses: vec![SharedAddress {
                identity: None,
                digest: digest.clone(),
                namespace: AddressNamespace::Fixture(digest),
                version: Arc::new(Mutex::new(None)),
                delivery_id: Arc::new(Mutex::new(None)),
            }],
        }
    }

    #[cfg(test)]
    pub(super) fn version_for_test(&self) -> Option<(String, i64, bool)> {
        self.addresses
            .first()?
            .version
            .lock()
            .as_ref()
            .map(|v| (v.epoch.clone(), v.revision, v.exists))
    }

    #[cfg(test)]
    pub(super) fn keys_for_test(&self, redis: &SharedRedis) -> Vec<String> {
        self.addresses[0].keys(redis).expect("fixture address")
    }

    #[cfg(test)]
    pub(super) fn new_request(&self) -> Self {
        Self {
            invalidation: Arc::new(Mutex::new(None)),
            denied: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            revoked: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            identities: self.identities.clone(),
            addresses: self
                .addresses
                .iter()
                .map(|address| SharedAddress {
                    version: Arc::new(Mutex::new(None)),
                    delivery_id: Arc::new(Mutex::new(None)),
                    ..address.clone()
                })
                .collect(),
        }
    }

    pub(super) fn capture(
        authorized: &AuthorizedRequestPlan,
        identity: &ContextIdentityFacts,
    ) -> Option<Self> {
        let keys = SessionIdentityKeys::capture(
            authorized.request_snapshot()?,
            authorized,
            IngressProtocol::Responses,
            identity,
        )?;
        let addresses = keys
            .read_candidates()
            .into_iter()
            .filter_map(|session| {
                let identity = Arc::new(session.reasoning()?.clone());
                Some(SharedAddress {
                    #[cfg(test)]
                    digest: identity.digest().to_owned(),
                    identity: Some(identity),
                    namespace: AddressNamespace::Shared(Arc::new(session.clone())),
                    version: Arc::new(Mutex::new(None)),
                    delivery_id: Arc::new(Mutex::new(None)),
                })
            })
            .collect();
        Some(Self {
            identities: Some(keys),
            addresses,
            invalidation: Arc::new(Mutex::new(None)),
            denied: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            revoked: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        })
    }
}

impl SharedAddress {
    fn readable(&self) -> bool {
        self.identity
            .as_ref()
            .is_none_or(|identity| identity.readable())
    }

    fn writable(&self) -> bool {
        self.identity
            .as_ref()
            .is_none_or(|identity| identity.writable_for(identity.version()))
    }

    fn keys(&self, redis: &SharedRedis) -> Option<Vec<String>> {
        let (branch, index, barrier) = match &self.namespace {
            AddressNamespace::Shared(session) => {
                let namespace = SessionKeys::new(redis.prefix(), session).ok()?;
                (
                    namespace
                        .state(SessionFamily::Reasoning, self.identity.as_deref()?)
                        .ok()?,
                    namespace.index(),
                    namespace.barrier(),
                )
            }
            #[cfg(test)]
            AddressNamespace::Fixture(digest) => {
                let session = format!("{}session:{{{digest}}}:{digest}", redis.prefix());
                (
                    format!("{session}:reasoning:{}", self.digest),
                    format!("{session}:index"),
                    format!("{session}:barrier"),
                )
            }
        };
        Some(vec![
            branch.clone(),
            format!("{branch}:lru"),
            index,
            barrier,
            format!("{branch}:operations"),
            format!("{branch}:expiry"),
            format!("{branch}:prepared"),
        ])
    }
}

impl ReasoningStore {
    /// Synchronization has fenced and drained all request-owned deliveries.
    pub(crate) fn clear_local_mirrors(&self) {
        self.invalidation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        let mut items = self.items.lock();
        for entry in items.sources.values() {
            entry
                .proof
                .store(false, std::sync::atomic::Ordering::Release);
            entry
                .revoked
                .store(true, std::sync::atomic::Ordering::Release);
        }
        *items = RetainedItems::default();
    }

    pub(crate) fn new(redis: Option<Arc<SharedRedis>>) -> Self {
        Self {
            items: Mutex::new(RetainedItems::default()),
            redis,
            invalidation: std::sync::atomic::AtomicU64::new(0),
        }
    }

    pub(super) fn invalidation(&self) -> u64 {
        self.invalidation.load(std::sync::atomic::Ordering::Acquire)
    }

    fn invalidate_scope(&self, scope: &ContextHoldKey) {
        self.invalidation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.items.lock().clear_scope(scope);
    }

    fn revoke_scope(&self, scope: &ContextHoldKey) {
        self.invalidation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.items.lock().revoke_scope(scope);
    }

    pub(super) fn projection_validities(
        &self,
        scope: &ContextHoldKey,
        fingerprints: &[(usize, Fingerprint)],
        known: &[Option<ReasoningSource>],
    ) -> Vec<(usize, SourceValidity)> {
        let items = self.items.lock();
        let mut result = fingerprints
            .iter()
            .zip(known)
            .filter_map(|((index, digest), known)| {
                let source = (*known)?;
                let validity = match items.sources.get(&(scope.clone(), *digest)) {
                    Some(entry) if entry.source == Some(source) => SourceValidity {
                        expires: entry.expires,
                        identity: entry.validity.clone(),
                        proof: Some(Arc::clone(&entry.proof)),
                        revoked: Some(Arc::clone(&entry.revoked)),
                    },
                    _ => SourceValidity {
                        expires: Some(Instant::now()),
                        identity: None,
                        proof: None,
                        revoked: None,
                    },
                };
                Some((*index, validity))
            })
            .collect::<Vec<_>>();
        result.sort_unstable_by_key(|(index, _)| *index);
        result
    }

    pub(super) async fn prepare_delivery(
        &self,
        scope: &ContextHoldKey,
        shared: Option<&SharedReasoningScope>,
        fingerprints: &[Fingerprint],
    ) {
        let (Some(redis), Some(address)) = (
            &self.redis,
            shared.and_then(|scope| scope.addresses.first()),
        ) else {
            return;
        };
        if !shared.is_none_or(|shared| shared.allowed(self.invalidation())) {
            return;
        }
        if !address.writable() {
            self.invalidate_scope(scope);
            if let Some(shared) = shared {
                shared.deny();
            }
            return;
        }
        let Some(version) = address.version.lock().clone() else {
            // No confirmed read means no lineage for a prepared mutation.
            return;
        };
        let Some(op_id) = random_id() else {
            return;
        };
        *address.delivery_id.lock() = Some(op_id.clone());
        let mut args = vec![
            version.epoch.into_bytes(),
            version.revision.to_string().into_bytes(),
            IDLE_TTL.as_millis().to_string().into_bytes(),
            RETAINED_ITEMS.to_string().into_bytes(),
        ];
        args.extend(
            fingerprints
                .iter()
                .map(|fingerprint| hex(fingerprint).into_bytes()),
        );
        let Some(keys) = address.keys(redis) else {
            return;
        };
        let result = redis
            .eval(
                &RedisScript::new(include_str!("prepare.lua")),
                &keys,
                &args,
                &op_id,
                &execution_scope(Instant::now() + STATE_WAIT),
            )
            .await;
        if matches!(result, Ok(RedisValue::Integer(-1))) {
            self.revoke_scope(scope);
            if let Some(shared) = shared {
                shared.revoke();
            }
        } else if !address.readable() || matches!(result, Ok(RedisValue::Integer(-2 | -4))) {
            self.invalidate_scope(scope);
            if let Some(shared) = shared {
                shared.deny();
            }
        }
    }

    pub(super) async fn record(
        &self,
        scope: &ContextHoldKey,
        shared: Option<&SharedReasoningScope>,
        source: ReasoningSource,
        fingerprints: &[Fingerprint],
    ) {
        if fingerprints.is_empty() {
            return;
        }
        let invalidation = self.invalidation();
        let expires = self.redis.as_ref().map(|_| Instant::now() + IDLE_TTL);
        let remote =
            self.redis.is_some() && shared.and_then(|scope| scope.addresses.first()).is_some();
        if !remote {
            let mut items = self.items.lock();
            if !shared.is_none_or(|shared| shared.allowed(self.invalidation())) {
                return;
            }
            items.record(
                scope,
                fingerprints,
                Some(source),
                expires,
                shared
                    .and_then(|scope| scope.addresses.first())
                    .and_then(|address| address.identity.clone()),
            );
        }
        let (Some(redis), Some(address)) = (&self.redis, shared.and_then(|s| s.addresses.first()))
        else {
            return;
        };
        if !shared.is_none_or(|shared| shared.allowed(self.invalidation())) {
            return;
        }
        if !address.writable() {
            self.invalidate_scope(scope);
            if let Some(shared) = shared {
                shared.deny();
            }
            return;
        }
        let Some(version) = address.version.lock().clone() else {
            return;
        };
        let Some(op_id) = address.delivery_id.lock().clone().or_else(random_id) else {
            return;
        };
        let mut args = mutation_args(fingerprints, Some(source));
        args.insert(2, version.epoch.into_bytes());
        args.insert(3, version.revision.to_string().into_bytes());
        let started = Instant::now();
        let execution = execution_scope(started + STATE_WAIT);
        let Some(keys) = address.keys(redis) else {
            return;
        };
        let result = redis
            .eval(
                &RedisScript::new(include_str!("write.lua")),
                &keys,
                &args,
                &op_id,
                &execution,
            )
            .await;
        if matches!(result, Ok(RedisValue::Integer(-1))) {
            self.revoke_scope(scope);
            if let Some(shared) = shared {
                shared.revoke();
            }
        } else if !address.readable() || matches!(result, Ok(RedisValue::Integer(-2 | -4))) {
            self.invalidate_scope(scope);
            if let Some(shared) = shared {
                shared.deny();
            }
        } else if invalidation == self.invalidation()
            && let Ok(RedisValue::Array(values)) = result
            && let Some((version, values)) = parse_result(values)
        {
            if values.len() != fingerprints.len() {
                return;
            }
            let mut items = self.items.lock();
            if invalidation != self.invalidation()
                || items
                    .versions
                    .get(scope)
                    .is_some_and(|(epoch, revision, observed)| {
                        *observed > started
                            || epoch == &version.epoch && *revision > version.revision
                    })
            {
                return;
            }
            *address.version.lock() = Some(version.clone());
            for (fingerprint, value) in fingerprints.iter().zip(values) {
                if let Some(source) = decode_source(&value) {
                    items.replace_remote(
                        scope,
                        *fingerprint,
                        Some(source),
                        Some(started + IDLE_TTL),
                        address.identity.clone(),
                    );
                }
            }
            if items.scopes.contains_key(scope) {
                items.versions.insert(
                    scope.clone(),
                    (version.epoch, version.revision, Instant::now()),
                );
            }
        }
    }

    pub(super) async fn lookup(
        &self,
        scope: &ContextHoldKey,
        shared: Option<&SharedReasoningScope>,
        fingerprints: &[Fingerprint],
        deadline: Instant,
    ) -> Vec<Option<ReasoningSource>> {
        let invalidation = self.invalidation();
        if let Some(shared) = shared {
            shared.invalidation.lock().get_or_insert(invalidation);
            if !shared.allowed(invalidation) {
                return vec![None; fingerprints.len()];
            }
        }
        let started = Instant::now();
        let mut current_version = None;
        let mut observed_versions = Vec::new();
        let mut blocked = vec![false; fingerprints.len()];
        let mut shared_values: Vec<SharedValue> = vec![None; fingerprints.len()];
        if let (Some(redis), Some(shared)) = (&self.redis, shared) {
            if shared
                .addresses
                .first()
                .is_some_and(|address| !address.readable())
            {
                self.invalidate_scope(scope);
                shared.deny();
                return vec![None; fingerprints.len()];
            }
            let execution = execution_scope(deadline.min(Instant::now() + STATE_WAIT));
            if let Some(identities) = &shared.identities
                && crate::shared_state::SessionGovernance::new(redis.clone())
                    .link(identities, &execution)
                    .await
                    .is_err()
            {
                self.invalidate_scope(scope);
                shared.deny();
                return vec![None; fingerprints.len()];
            }
            for address in &shared.addresses {
                if !address.readable() {
                    continue;
                }
                let mut args = mutation_args(fingerprints, None);
                args.insert(
                    2,
                    if address.writable() {
                        b"1".to_vec()
                    } else {
                        b"0".to_vec()
                    },
                );
                let previous_blocks = blocked.clone();
                let mut result = read_address(redis, address, &args, &execution).await;
                if let Ok(RedisValue::Array(result)) = &result
                    && let Some(RedisValue::Array(values)) = result.get(2)
                {
                    for (blocked, value) in blocked.iter_mut().zip(values) {
                        *blocked |= matches!(value, RedisValue::Bytes(bytes) if bytes == b"~");
                    }
                }
                if has_prepared(&result) {
                    #[cfg(all(unix, debug_assertions, feature = "e2e-test-control"))]
                    if let Some(path) = crate::server::test_control::observation_marker(
                        "reasoning-delivery.waiting",
                    ) {
                        let _ = std::fs::write(path, b"");
                    }
                    let wait_until = execution
                        .deadline()
                        .min(Instant::now() + Duration::from_millis(50));
                    while has_prepared(&result) && Instant::now() < wait_until {
                        tokio::time::sleep_until(
                            (Instant::now() + Duration::from_millis(5))
                                .min(wait_until)
                                .into(),
                        )
                        .await;
                        result = read_address(redis, address, &args, &execution).await;
                    }
                }
                if matches!(result, Ok(RedisValue::Integer(-1))) {
                    self.revoke_scope(scope);
                    shared.revoke();
                    return vec![None; fingerprints.len()];
                }
                if !address.readable() || matches!(result, Ok(RedisValue::Integer(-4))) {
                    self.invalidate_scope(scope);
                    shared.deny();
                    return vec![None; fingerprints.len()];
                }
                if let Ok(RedisValue::Array(result)) = result {
                    let Some((version, values)) = parse_result(result) else {
                        continue;
                    };
                    if values.len() != fingerprints.len() {
                        continue;
                    }
                    if address.writable() {
                        current_version = Some(version.clone());
                    }
                    observed_versions.push((address.clone(), version));
                    for (((known, blocked), previous_blocked), value) in shared_values
                        .iter_mut()
                        .zip(&mut blocked)
                        .zip(previous_blocks)
                        .zip(values)
                    {
                        *blocked = previous_blocked;
                        if matches!(&value, RedisValue::Bytes(bytes) if bytes == b"~") {
                            *blocked = true;
                            continue;
                        }
                        if let Some(source) = decode_source(&value) {
                            let merged = match known.as_ref() {
                                Some((previous, _)) if *previous != source => None,
                                _ => source,
                            };
                            *known = Some((merged, address.identity.clone()));
                        }
                    }
                }
            }
        }
        if invalidation != self.invalidation() {
            return vec![None; fingerprints.len()];
        }
        let mut items = self.items.lock();
        if invalidation != self.invalidation()
            || items
                .versions
                .get(scope)
                .is_some_and(|(epoch, revision, observed)| {
                    *observed > started
                        || current_version
                            .as_ref()
                            .is_some_and(|version: &StateVersion| {
                                epoch == &version.epoch && *revision > version.revision
                            })
                })
        {
            return vec![None; fingerprints.len()];
        }
        if let Some(version) = &current_version
            && (!version.exists
                || items
                    .versions
                    .get(scope)
                    .is_some_and(|(epoch, revision, _)| {
                        epoch != &version.epoch || *revision != version.revision
                    }))
        {
            items.clear_scope(scope);
        }
        for (address, version) in observed_versions {
            *address.version.lock() = Some(version);
        }
        let expires = Some(started + IDLE_TTL);
        for ((fingerprint, source), blocked) in fingerprints.iter().zip(shared_values).zip(&blocked)
        {
            if let Some((source, validity)) = source {
                items.replace_remote(scope, *fingerprint, Some(source), expires, validity);
            } else if current_version.is_some() || *blocked {
                items.replace_remote(scope, *fingerprint, None, expires, None);
            }
        }
        if let Some(version) = current_version
            && items.scopes.contains_key(scope)
        {
            items.versions.insert(
                scope.clone(),
                (version.epoch, version.revision, Instant::now()),
            );
        }
        fingerprints
            .iter()
            .zip(blocked)
            .map(|(digest, blocked)| {
                if blocked {
                    None
                } else {
                    items.get(&(scope.clone(), *digest))
                }
            })
            .collect()
    }
}

async fn read_address(
    redis: &Arc<SharedRedis>,
    address: &SharedAddress,
    args: &[Vec<u8>],
    execution: &ExecutionScope,
) -> Result<RedisValue, crate::shared_redis::RedisError> {
    let keys = address.keys(redis).ok_or(crate::shared_redis::RedisError {
        code: crate::shared_redis::RedisErrorCode::InvalidKey,
        outcome: crate::shared_redis::RedisOutcome::NotExecuted,
    })?;
    redis
        .eval(
            &RedisScript::new(include_str!("read.lua")),
            &keys,
            args,
            "reasoning-read-v1",
            execution,
        )
        .await
}

fn has_prepared(result: &Result<RedisValue, crate::shared_redis::RedisError>) -> bool {
    let Ok(RedisValue::Array(result)) = result else {
        return false;
    };
    let Some(RedisValue::Array(values)) = result.get(2) else {
        return false;
    };
    values
        .iter()
        .any(|value| matches!(value, RedisValue::Bytes(bytes) if bytes == b"~"))
}

fn execution_scope(deadline: Instant) -> ExecutionScope {
    ExecutionScope::new(deadline, CancellationToken::new())
}

fn mutation_args(fingerprints: &[Fingerprint], source: Option<ReasoningSource>) -> Vec<Vec<u8>> {
    let mut args = vec![
        IDLE_TTL.as_millis().to_string().into_bytes(),
        RETAINED_ITEMS.to_string().into_bytes(),
    ];
    if let Some(source) = source {
        let mut encoded = hex(&source.identity);
        encoded.push(if source.openai_responses { '1' } else { '0' });
        args.push(encoded.into_bytes());
    }
    args.extend(fingerprints.iter().map(|digest| hex(digest).into_bytes()));
    args
}

fn decode_source(value: &RedisValue) -> Option<Option<ReasoningSource>> {
    let RedisValue::Bytes(bytes) = value else {
        return None;
    };
    if bytes == b"?" {
        return Some(None);
    }
    if bytes.len() != 65 || !matches!(bytes[64], b'0' | b'1') {
        return None;
    }
    let mut identity = [0; 32];
    for (output, chunk) in identity.iter_mut().zip(bytes[..64].chunks_exact(2)) {
        let text = std::str::from_utf8(chunk).ok()?;
        *output = u8::from_str_radix(text, 16).ok()?;
    }
    Some(Some(ReasoningSource {
        identity,
        openai_responses: bytes[64] == b'1',
    }))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn random_id() -> Option<String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).ok()?;
    Some(hex(&bytes))
}

fn parse_result(mut result: Vec<RedisValue>) -> Option<(StateVersion, Vec<RedisValue>)> {
    if result.len() != 3 {
        return None;
    }
    let RedisValue::Array(values) = result.pop()? else {
        return None;
    };
    let RedisValue::Integer(revision) = result.pop()? else {
        return None;
    };
    let RedisValue::Bytes(epoch) = result.pop()? else {
        return None;
    };
    let exists = !epoch.is_empty();
    let epoch = if epoch.is_empty() {
        random_id()?
    } else {
        String::from_utf8(epoch).ok()?
    };
    if epoch.len() != 32 || !epoch.bytes().all(|byte| byte.is_ascii_hexdigit()) || revision < 0 {
        return None;
    }
    Some((
        StateVersion {
            epoch,
            revision,
            exists,
        },
        values,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projection_cannot_outlive_a_missing_or_conflicting_mirror_entry() {
        let store = ReasoningStore::default();
        let scope = ContextHoldKey::for_runtime_test(3);
        let source = ReasoningSource {
            identity: [1; 32],
            openai_responses: false,
        };
        let fingerprints = [(0, [2; 32])];
        let known = [Some(source)];
        let missing = store.projection_validities(&scope, &fingerprints, &known);
        assert_eq!(missing.len(), 1);
        assert!(!missing[0].1.valid());
        let mut items = store.items.lock();
        items.record(&scope, &[[2; 32]], Some(source), None, None);
        drop(items);
        let retained = store.projection_validities(&scope, &fingerprints, &known);
        assert!(retained[0].1.valid());
        store
            .items
            .lock()
            .record(&scope, &[[2; 32]], Some(source), None, None);
        assert!(retained[0].1.valid());
        let mut items = store.items.lock();
        items.record(&scope, &[[2; 32]], None, None, None);
        drop(items);
        assert!(!retained[0].1.valid());
        let conflicting = store.projection_validities(&scope, &fingerprints, &known);
        assert_eq!(conflicting.len(), 1);
        assert!(!conflicting[0].1.valid());
    }
}
