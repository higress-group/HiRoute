//! Per-workspace Tier 2 store resolution after node authentication.
use hiroute_domain::WorkspaceId;
use hiroute_management_rpc::tier2::Tier2StoreResolver;
use hiroute_management_storage::{
    PgPool, observation_query::tier2::PgTier2Store, snapshot::PgGatewaySnapshots,
    workspace_directory::WorkspaceStatus,
};
use std::{
    collections::HashMap,
    sync::{Arc, RwLock},
};
use tonic::Status;
const MAX_TIER2_STORES: usize = 256;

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
