use super::*;
use crate::server::remote::bundle::SharedStateIdentityKey;

impl RetainedItems {
    pub(super) fn record(
        &mut self,
        scope: &ContextHoldKey,
        fingerprints: &[Fingerprint],
        source: Option<ReasoningSource>,
        expires: Option<Instant>,
        validity: Option<Arc<SharedStateIdentityKey>>,
    ) {
        for fingerprint in fingerprints {
            let key = (scope.clone(), *fingerprint);
            let (source, proof, revoked) = if let Some(previous) = self.sources.remove(&key) {
                self.order.remove(&previous.position);
                let expired = previous
                    .expires
                    .is_some_and(|expiry| expiry <= Instant::now());
                if !expired && previous.source == source {
                    (source, previous.proof, previous.revoked)
                } else {
                    previous
                        .proof
                        .store(false, std::sync::atomic::Ordering::Release);
                    let merged = if expired { source } else { None };
                    (
                        merged,
                        Arc::new(std::sync::atomic::AtomicBool::new(true)),
                        Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    )
                }
            } else {
                if self.sources.len() == RETAINED_ITEMS {
                    let (_, oldest) = self.order.pop_first().expect("full reasoning store");
                    self.remove_source(&oldest);
                }
                *self.scopes.entry(scope.clone()).or_default() += 1;
                (
                    source,
                    Arc::new(std::sync::atomic::AtomicBool::new(true)),
                    Arc::new(std::sync::atomic::AtomicBool::new(false)),
                )
            };
            self.clock += 1;
            self.order.insert(self.clock, key.clone());
            self.sources.insert(
                key,
                CachedSource {
                    source,
                    position: self.clock,
                    expires,
                    validity: validity.clone(),
                    proof,
                    revoked,
                },
            );
        }
    }

    pub(super) fn get(&mut self, key: &ItemKey) -> Option<ReasoningSource> {
        let entry = self.sources.get(key)?;
        if entry.expires.is_some_and(|expiry| expiry <= Instant::now())
            || entry
                .validity
                .as_ref()
                .is_some_and(|identity| !identity.readable())
        {
            let position = entry.position;
            self.order.remove(&position);
            self.remove_source(key);
            return None;
        }
        let entry = self.sources.get_mut(key).expect("retained fingerprint");
        self.order.remove(&entry.position);
        self.clock += 1;
        entry.position = self.clock;
        self.order.insert(entry.position, key.clone());
        entry.source
    }

    pub(super) fn remove_source(&mut self, key: &ItemKey) {
        if let Some(entry) = self.sources.remove(key) {
            entry
                .proof
                .store(false, std::sync::atomic::Ordering::Release);
        }
        let count = self.scopes.get_mut(&key.0).expect("retained scope");
        *count -= 1;
        if *count == 0 {
            self.scopes.remove(&key.0);
            self.versions.remove(&key.0);
        }
    }

    pub(super) fn clear_scope(&mut self, scope: &ContextHoldKey) {
        self.clear_scope_inner(scope, false);
    }

    pub(super) fn revoke_scope(&mut self, scope: &ContextHoldKey) {
        self.clear_scope_inner(scope, true);
    }

    fn clear_scope_inner(&mut self, scope: &ContextHoldKey, revoke: bool) {
        self.sources.retain(|key, entry| {
            if &key.0 == scope {
                if revoke {
                    entry
                        .revoked
                        .store(true, std::sync::atomic::Ordering::Release);
                }
                entry
                    .proof
                    .store(false, std::sync::atomic::Ordering::Release);
                false
            } else {
                true
            }
        });
        self.order.retain(|_, key| &key.0 != scope);
        self.scopes.remove(scope);
        self.versions.remove(scope);
    }
}

impl RetainedItems {
    /// Redis already merged conflicts under CAS. Do not merge its answer again
    /// with a stale local guess, or fall back after its confirmed negative read.
    pub(super) fn replace_remote(
        &mut self,
        scope: &ContextHoldKey,
        fingerprint: Fingerprint,
        source: Option<Option<ReasoningSource>>,
        expires: Option<Instant>,
        validity: Option<Arc<SharedStateIdentityKey>>,
    ) {
        let key = (scope.clone(), fingerprint);
        if self
            .sources
            .get(&key)
            .is_some_and(|entry| source != Some(entry.source))
        {
            let position = self.sources[&key].position;
            self.order.remove(&position);
            self.remove_source(&key);
        }
        if let Some(source) = source {
            self.record(scope, &[fingerprint], source, expires, validity);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(value: u8) -> ReasoningSource {
        ReasoningSource {
            identity: [value; 32],
            openai_responses: false,
        }
    }

    fn fingerprint(index: usize) -> Fingerprint {
        let mut digest = [0; 32];
        digest[..8].copy_from_slice(&(index as u64).to_be_bytes());
        digest
    }

    #[test]
    fn local_lru_touch_preserves_hot_fingerprint_and_bounds_all_indexes() {
        let scope = ContextHoldKey::for_runtime_test(1);
        let mut items = RetainedItems::default();
        for index in 0..RETAINED_ITEMS {
            items.record(&scope, &[fingerprint(index)], Some(source(1)), None, None);
        }
        assert_eq!(items.get(&(scope.clone(), fingerprint(0))), Some(source(1)));
        let evicted_proof = Arc::clone(&items.sources[&(scope.clone(), fingerprint(1))].proof);
        items.record(
            &scope,
            &[fingerprint(RETAINED_ITEMS)],
            Some(source(1)),
            None,
            None,
        );
        assert!(!evicted_proof.load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(items.get(&(scope.clone(), fingerprint(1))), None);
        assert_eq!(items.get(&(scope.clone(), fingerprint(0))), Some(source(1)));
        assert_eq!(items.sources.len(), RETAINED_ITEMS);
        assert_eq!(items.order.len(), RETAINED_ITEMS);
        assert_eq!(items.scopes[&scope], RETAINED_ITEMS);
    }

    #[test]
    fn local_conflict_stays_ambiguous_and_read_does_not_extend_absolute_expiry() {
        let scope = ContextHoldKey::for_runtime_test(2);
        let mut items = RetainedItems::default();
        let expiry = Instant::now() + Duration::from_secs(1);
        items.record(&scope, &[[1; 32]], Some(source(1)), Some(expiry), None);
        assert_eq!(items.get(&(scope.clone(), [1; 32])), Some(source(1)));
        assert_eq!(
            items.sources[&(scope.clone(), [1; 32])].expires,
            Some(expiry)
        );
        items.record(&scope, &[[1; 32]], Some(source(2)), Some(expiry), None);
        items.record(&scope, &[[1; 32]], Some(source(1)), Some(expiry), None);
        assert_eq!(items.get(&(scope.clone(), [1; 32])), None);
        items
            .sources
            .get_mut(&(scope.clone(), [1; 32]))
            .unwrap()
            .expires = Some(Instant::now());
        assert_eq!(items.get(&(scope.clone(), [1; 32])), None);
        assert!(items.sources.is_empty());
        assert!(items.order.is_empty());
        assert!(items.scopes.is_empty());
    }
}

#[cfg(test)]
mod authoritative_tests {
    use super::*;

    #[test]
    fn authoritative_source_replaces_stale_merge_and_invalidates_prior_proof() {
        let scope = ContextHoldKey::for_runtime_test(172);
        let mut items = RetainedItems::default();
        let source = |value| ReasoningSource {
            identity: [value; 32],
            openai_responses: false,
        };
        items.record(&scope, &[[1; 32]], Some(source(2)), None, None);
        let old = Arc::clone(&items.sources[&(scope.clone(), [1; 32])].proof);
        items.replace_remote(&scope, [1; 32], Some(Some(source(1))), None, None);
        assert_eq!(items.get(&(scope.clone(), [1; 32])), Some(source(1)));
        assert!(!old.load(std::sync::atomic::Ordering::Acquire));
        let current = Arc::clone(&items.sources[&(scope.clone(), [1; 32])].proof);
        items.replace_remote(&scope, [1; 32], Some(Some(source(1))), None, None);
        assert!(current.load(std::sync::atomic::Ordering::Acquire));
        items.replace_remote(&scope, [1; 32], Some(None), None, None);
        assert_eq!(items.get(&(scope.clone(), [1; 32])), None);
        assert!(!current.load(std::sync::atomic::Ordering::Acquire));
        let ambiguous = Arc::clone(&items.sources[&(scope.clone(), [1; 32])].proof);
        items.replace_remote(&scope, [1; 32], None, None, None);
        assert!(!ambiguous.load(std::sync::atomic::Ordering::Acquire));
        assert!(items.sources.is_empty() && items.order.is_empty() && items.scopes.is_empty());
    }
}
