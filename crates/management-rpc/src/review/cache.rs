//! Short-lived positive authentication decisions. Tokens and JWT claims are never stored.
use super::*;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::time::Instant;

/// Local performance bounds, independent of unverified JWT claims.
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct KubeReviewCacheConfig {
    /// Zero keeps per-call TokenReview. Positive entries never slide on reads.
    pub positive_ttl_ms: u64,
    pub capacity: usize,
    /// Maximum time to reuse the management caller's projected token.
    pub bearer_refresh_ms: u64,
}

impl Default for KubeReviewCacheConfig {
    fn default() -> Self {
        Self {
            positive_ttl_ms: 15_000,
            capacity: 1_024,
            bearer_refresh_ms: 30_000,
        }
    }
}

impl KubeReviewCacheConfig {
    pub fn validate(&self) -> Result<(), ReviewError> {
        if self.positive_ttl_ms > 60_000
            || !(1..=65_536).contains(&self.capacity)
            || self.bearer_refresh_ms > 60_000
        {
            return Err(ReviewError::Configuration);
        }
        Ok(())
    }

    pub(super) fn disabled() -> Self {
        Self {
            positive_ttl_ms: 0,
            bearer_refresh_ms: 0,
            ..Self::default()
        }
    }
}

pub(crate) type CacheKey = [u8; 32];

pub(super) fn cache_key(
    token: &str,
    allowed: &AllowedServiceAccount,
    binding_generation: u64,
    claimed: Option<&InstanceIdentity>,
) -> Option<CacheKey> {
    let claimed = claimed?;
    let mut hash = Sha256::new();
    hash.update(b"hiroute.kube-token-review-cache/v2\0");
    hash.update(binding_generation.to_be_bytes());
    for part in [
        token,
        AUDIENCE,
        &allowed.namespace,
        &allowed.service_account,
        &claimed.namespace,
        &claimed.service_account,
        &claimed.pod_name,
        &claimed.pod_uid,
    ] {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
    Some(hash.finalize().into())
}

struct Positive {
    identity: Arc<WorkloadIdentity>,
    expires: Instant,
}

pub(super) enum Lookup {
    Hit(Arc<WorkloadIdentity>),
    Expired,
    Miss,
}

#[derive(Default)]
pub(super) struct PositiveCache {
    entries: BTreeMap<CacheKey, Positive>,
    expiry: BTreeSet<(Instant, CacheKey)>,
}

impl PositiveCache {
    pub(super) fn peek(&self, key: &CacheKey, now: Instant) -> Lookup {
        match self.entries.get(key) {
            Some(entry) if now < entry.expires => Lookup::Hit(Arc::clone(&entry.identity)),
            Some(_) => Lookup::Expired,
            None => Lookup::Miss,
        }
    }

    #[cfg(test)]
    pub(super) fn get(&mut self, key: &CacheKey, now: Instant) -> Option<Arc<WorkloadIdentity>> {
        match self.peek(key, now) {
            Lookup::Hit(identity) => Some(identity),
            Lookup::Expired => {
                self.remove(key);
                None
            }
            Lookup::Miss => None,
        }
    }

    pub(super) fn remove(&mut self, key: &CacheKey) {
        if let Some(old) = self.entries.remove(key) {
            self.expiry.remove(&(old.expires, *key));
        }
    }

    pub(super) fn remove_if_expired(&mut self, key: &CacheKey, now: Instant) {
        if self
            .entries
            .get(key)
            .is_some_and(|entry| now >= entry.expires)
        {
            self.remove(key);
        }
    }

    pub(super) fn insert(
        &mut self,
        key: CacheKey,
        identity: Arc<WorkloadIdentity>,
        expires: Instant,
        now: Instant,
        capacity: usize,
    ) {
        // Bound stored identity bytes too, even with a nonstandard API peer.
        let identity_bytes = identity.namespace.len()
            + identity.service_account.len()
            + identity.pod_name.len()
            + identity.pod_uid.len()
            + identity.workspace_id.as_deref().map_or(0, str::len);
        if expires <= now || identity_bytes > 1_536 {
            return;
        }
        self.remove(&key);
        while let Some(&(deadline, oldest)) = self.expiry.first() {
            if deadline > now && self.entries.len() < capacity {
                break;
            }
            self.remove(&oldest);
        }
        self.entries.insert(key, Positive { identity, expires });
        self.expiry.insert((expires, key));
    }
}

pub(super) struct CachedBearer {
    pub value: Arc<Zeroizing<String>>,
    pub expires: Instant,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn identity() -> Arc<WorkloadIdentity> {
        Arc::new(WorkloadIdentity {
            namespace: "ns".into(),
            service_account: "sa".into(),
            pod_name: "pod".into(),
            pod_uid: "uid".into(),
            workspace_id: None,
            binding_generation: 0,
        })
    }

    #[test]
    fn positive_cache_expires_without_sliding_and_stays_bounded() {
        let now = Instant::now();
        let deadline = now + Duration::from_secs(5);
        let mut cache = PositiveCache::default();
        cache.insert([1; 32], identity(), deadline, now, 2);
        assert!(
            cache
                .get(&[1; 32], deadline - Duration::from_nanos(1))
                .is_some()
        );
        assert!(cache.get(&[1; 32], deadline).is_none());
        assert!(cache.expiry.is_empty());
        for n in 0..16 {
            cache.insert([n; 32], identity(), deadline, now, 2);
            assert_eq!(cache.entries.len(), cache.expiry.len());
            assert!(cache.entries.len() <= 2);
        }
        cache.remove(&[15; 32]);
        assert!(cache.get(&[15; 32], now).is_none());
        assert!(cache.get(&[1; 32], now).is_none());
    }

    #[test]
    fn key_binds_token_audience_allowed_account_and_pod_but_not_process_epoch() {
        let allowed = AllowedServiceAccount {
            namespace: "ns".into(),
            service_account: "sa".into(),
        };
        let claimed = InstanceIdentity {
            namespace: "ns".into(),
            service_account: "sa".into(),
            pod_name: "pod".into(),
            pod_uid: "uid".into(),
            process_epoch: "process".into(),
        };
        let key = cache_key("opaque-token", &allowed, 1, Some(&claimed));
        assert_ne!(key, cache_key("other-token", &allowed, 1, Some(&claimed)));
        assert_ne!(key, cache_key("opaque-token", &allowed, 2, Some(&claimed)));
        assert_ne!(
            key,
            cache_key(
                "opaque-token",
                &AllowedServiceAccount {
                    service_account: "other".into(),
                    ..allowed.clone()
                },
                1,
                Some(&claimed)
            )
        );
        let mut replacement = claimed.clone();
        replacement.pod_uid = "new-uid".into();
        assert_ne!(
            key,
            cache_key("opaque-token", &allowed, 1, Some(&replacement))
        );
        replacement = claimed.clone();
        replacement.process_epoch = "new-process".into();
        assert_eq!(
            key,
            cache_key("opaque-token", &allowed, 1, Some(&replacement))
        );
        assert!(cache_key("opaque-token", &allowed, 1, None).is_none());
    }

    #[test]
    fn configuration_bounds_review_freshness_and_memory() {
        KubeReviewCacheConfig::default().validate().unwrap();
        KubeReviewCacheConfig::disabled().validate().unwrap();
        for value in [
            KubeReviewCacheConfig {
                positive_ttl_ms: 60_001,
                ..Default::default()
            },
            KubeReviewCacheConfig {
                capacity: 0,
                ..Default::default()
            },
            KubeReviewCacheConfig {
                capacity: 65_537,
                ..Default::default()
            },
            KubeReviewCacheConfig {
                bearer_refresh_ms: 60_001,
                ..Default::default()
            },
        ] {
            assert!(value.validate().is_err());
        }
    }
}
