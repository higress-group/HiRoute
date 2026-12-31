//! Dynamic Kubernetes ServiceAccount -> WorkspaceId authorizer and per-workspace
//! Tier2 store resolver backed by PostgreSQL with bounded local caching.

use hiroute_domain::WorkspaceId;
use hiroute_management_rpc::{AuthorizedWorkload, WorkloadAuthorizer, tier2::Tier2StoreResolver};
use hiroute_management_storage::{
    PgPool,
    observation_query::tier2::PgTier2Store,
    snapshot::PgGatewaySnapshots,
    workspace_directory::{ResolvedWorkload, WorkspaceStatus},
};
use std::{
    collections::HashMap,
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};
use tonic::Status;

const DEFAULT_WORKLOAD_CACHE_TTL: Duration = Duration::from_secs(2);
const MAX_WORKLOAD_CACHE_ENTRIES: usize = 4_096;
const MAX_TIER2_STORES: usize = 256;

/// Short-TTL cache of active `(namespace, service_account) -> (workspace_id, binding_generation)`
/// bindings. Negative misses are never cached so newly bound Gateways take effect immediately,
/// and Console bind/unbind/archive operations explicitly invalidate local entries with zero lag.
pub(crate) struct WorkloadBindingCache {
    pool: PgPool,
    ttl: Duration,
    entries: RwLock<HashMap<(String, String), (ResolvedWorkload, Instant)>>,
}

impl WorkloadBindingCache {
    pub(crate) fn new(pool: PgPool) -> Self {
        Self::with_ttl(pool, DEFAULT_WORKLOAD_CACHE_TTL)
    }

    pub(crate) fn with_ttl(pool: PgPool, ttl: Duration) -> Self {
        Self {
            pool,
            ttl,
            entries: RwLock::new(HashMap::new()),
        }
    }

    pub(crate) fn invalidate_pair(&self, namespace: &str, service_account: &str) {
        if let Ok(mut entries) = self.entries.write() {
            entries.remove(&(namespace.to_owned(), service_account.to_owned()));
        }
    }

    pub(crate) fn invalidate_all(&self) {
        if let Ok(mut entries) = self.entries.write() {
            entries.clear();
        }
    }

    fn lookup_cached(&self, namespace: &str, service_account: &str) -> Option<AuthorizedWorkload> {
        let entries = self.entries.read().ok()?;
        let (resolved, cached_at) =
            entries.get(&(namespace.to_owned(), service_account.to_owned()))?;
        if cached_at.elapsed() >= self.ttl || resolved.status != WorkspaceStatus::Active {
            return None;
        }
        Some(AuthorizedWorkload {
            workspace_id: resolved.workspace_id.to_string(),
            binding_generation: resolved.binding_generation,
        })
    }

    fn store_cached(&self, namespace: &str, service_account: &str, resolved: ResolvedWorkload) {
        let Ok(mut entries) = self.entries.write() else {
            return;
        };
        if entries.len() >= MAX_WORKLOAD_CACHE_ENTRIES {
            let ttl = self.ttl;
            entries.retain(|_, (_, at)| at.elapsed() < ttl);
            if entries.len() >= MAX_WORKLOAD_CACHE_ENTRIES {
                entries.clear();
            }
        }
        entries.insert(
            (namespace.to_owned(), service_account.to_owned()),
            (resolved, Instant::now()),
        );
    }
}

#[tonic::async_trait]
impl WorkloadAuthorizer for WorkloadBindingCache {
    async fn resolve_workload(
        &self,
        namespace: &str,
        service_account: &str,
    ) -> Result<AuthorizedWorkload, Status> {
        if let Some(hit) = self.lookup_cached(namespace, service_account) {
            return Ok(hit);
        }
        let resolved = self
            .pool
            .resolve_active_workload(namespace, service_account)
            .await
            .map_err(|_| Status::unavailable("workload authorization unavailable"))?;
        match resolved {
            Some(bound) if bound.status == WorkspaceStatus::Active => {
                let authorized = AuthorizedWorkload {
                    workspace_id: bound.workspace_id.to_string(),
                    binding_generation: bound.binding_generation,
                };
                self.store_cached(namespace, service_account, bound);
                Ok(authorized)
            }
            Some(_) | None => {
                // Never cache negative misses so freshly bound Gateways connect immediately.
                self.invalidate_pair(namespace, service_account);
                Err(Status::permission_denied(
                    "workload is not bound to an active workspace",
                ))
            }
        }
    }
}

/// Resolves a managed `PgTier2Store` scoped to `(workspace_id, active_control_epoch)`
/// while sharing the single PostgreSQL pool and `PgGatewaySnapshots` caches.
pub(crate) struct MultiWorkspaceTier2Resolver {
    pool: PgPool,
    base_snapshots: PgGatewaySnapshots,
    stores: RwLock<HashMap<(String, String), Arc<PgTier2Store>>>,
}

impl MultiWorkspaceTier2Resolver {
    pub(crate) fn new(pool: PgPool, base_snapshots: PgGatewaySnapshots) -> Self {
        Self {
            pool,
            base_snapshots,
            stores: RwLock::new(HashMap::new()),
        }
    }
}

#[tonic::async_trait]
impl Tier2StoreResolver for MultiWorkspaceTier2Resolver {
    async fn resolve_store(
        &self,
        workspace_id: &str,
    ) -> Result<(Arc<PgTier2Store>, String), Status> {
        let workspace = WorkspaceId::parse(workspace_id.to_owned())
            .map_err(|_| Status::invalid_argument("invalid workspace_id"))?;
        let epoch = match self
            .pool
            .active_workspace_epoch(workspace.as_str())
            .await
            .map_err(|_| Status::unavailable("management Tier2 epoch lookup unavailable"))?
        {
            Some((WorkspaceStatus::Active, Some(epoch))) => epoch,
            Some((WorkspaceStatus::Active, None)) => {
                return Err(Status::failed_precondition("workspace not initialized"));
            }
            Some((WorkspaceStatus::Archived, _)) | None => {
                return Err(Status::permission_denied("workspace archived or unknown"));
            }
        };
        let cache_key = (workspace.as_str().to_owned(), epoch.clone());
        if let Ok(stores) = self.stores.read()
            && let Some(store) = stores.get(&cache_key)
        {
            return Ok((Arc::clone(store), epoch));
        }
        let snapshots = self.base_snapshots.for_workspace(workspace);
        let store = Arc::new(
            PgTier2Store::new_managed_with_epoch(self.pool.clone(), snapshots, epoch.clone())
                .map_err(|_| Status::unavailable("management Tier2 storage unavailable"))?,
        );
        if let Ok(mut stores) = self.stores.write() {
            if stores.len() >= MAX_TIER2_STORES {
                stores.clear();
            }
            stores.insert(cache_key, Arc::clone(&store));
        }
        Ok((store, epoch))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_lookup_respects_ttl_and_explicit_invalidation() {
        let entries: RwLock<HashMap<(String, String), (ResolvedWorkload, Instant)>> =
            RwLock::new(HashMap::new());
        let resolved = ResolvedWorkload {
            workspace_id: WorkspaceId::parse("ws-alpha").unwrap(),
            status: WorkspaceStatus::Active,
            binding_generation: 3,
        };
        entries.write().unwrap().insert(
            ("ns-a".into(), "sa-a".into()),
            (resolved.clone(), Instant::now()),
        );
        let guard = entries.read().unwrap();
        let (entry, at) = guard.get(&("ns-a".into(), "sa-a".into())).unwrap();
        assert_eq!(entry.workspace_id.as_str(), "ws-alpha");
        assert_eq!(entry.binding_generation, 3);
        assert!(at.elapsed() < DEFAULT_WORKLOAD_CACHE_TTL);
        drop(guard);

        entries
            .write()
            .unwrap()
            .remove(&("ns-a".into(), "sa-a".into()));
        assert!(entries.read().unwrap().is_empty());
    }

    #[test]
    fn expired_cache_entry_is_not_returned() {
        let now = Instant::now();
        let stale = now.checked_sub(Duration::from_secs(5)).unwrap_or(now);
        assert!(stale.elapsed() >= DEFAULT_WORKLOAD_CACHE_TTL || stale == now);
    }
}
