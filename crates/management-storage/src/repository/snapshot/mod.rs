//! Version-bound enterprise Gateway material, owned only by management PostgreSQL.
mod bundle;
mod context;
mod deletion;
mod epoch;
mod inputs;
mod key;
mod material;
mod schema;
mod state;
mod stored;
mod sync;
mod tier2;

pub use bundle::FrozenGatewayBundle;
pub use context::{SnapshotReadContext, SnapshotStamp};
pub use epoch::GatewayEpochStatus;
pub use key::SnapshotProtectionKey;
pub use material::ProtectedCredentialMaterial;
pub(crate) use state::material_aad;
pub use sync::BundleRefreshPolicy;
pub use tier2::Tier2ContentAuthority;

use super::{PgControlRepository, sql::*};
use hiroute_domain::PortResult;
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub struct PgGatewaySnapshots {
    pub(super) repository: PgControlRepository,
    pub(super) protection: SnapshotProtectionKey,
    verified_active_meta: Arc<Mutex<sync::VerifiedActiveMetaCache>>,
    tier2_authorities: Arc<Mutex<tier2::AuthorityCache>>,
}

impl PgGatewaySnapshots {
    pub fn open(
        repository: PgControlRepository,
        protection: SnapshotProtectionKey,
    ) -> PortResult<Self> {
        let schema = repository.schema().to_owned();
        repository.run(move |pool| async move {
            let client = pool.get().await.map_err(acquire_error)?;
            schema::require(&client, &schema)
                .await
                .map_err(|_| unavailable("snapshot.pg.schema"))
        })?;
        Ok(Self {
            repository,
            protection,
            verified_active_meta: Arc::default(),
            tier2_authorities: Arc::default(),
        })
    }

    /// Rebind this snapshot handle to another workspace while sharing the underlying
    /// PG pool, protection key, and workspace-keyed bounded caches.
    pub fn for_workspace(&self, workspace: hiroute_domain::WorkspaceId) -> Self {
        Self {
            repository: self.repository.for_workspace(workspace),
            protection: self.protection.clone(),
            verified_active_meta: Arc::clone(&self.verified_active_meta),
            tier2_authorities: Arc::clone(&self.tier2_authorities),
        }
    }

    pub fn workspace(&self) -> &hiroute_domain::WorkspaceId {
        self.repository.workspace()
    }

    pub fn control_repository(&self) -> &PgControlRepository {
        &self.repository
    }
}

pub(super) fn number(value: String) -> PortResult<u64> {
    value.parse().map_err(|_| corrupt("snapshot.pg.number"))
}
pub(super) fn aad(value: &impl serde::Serialize) -> PortResult<Vec<u8>> {
    encode(value).map(String::into_bytes)
}

// Static labels for Management logs. Preserve Unavailable on the wire.
fn acquire_error(error: crate::PgError) -> hiroute_domain::PortError {
    use crate::PgError;
    unavailable(match error {
        PgError::AcquireTimeout => "snapshot.pg.acquire.timeout",
        PgError::QueryTimeout => "snapshot.pg.acquire.query_timeout",
        PgError::Connection => "snapshot.pg.acquire.connection",
        PgError::Authentication => "snapshot.pg.acquire.authentication",
        PgError::Permission => "snapshot.pg.acquire.permission",
        PgError::Database => "snapshot.pg.acquire.database",
        PgError::Schema => "snapshot.pg.acquire.schema",
        PgError::UnsupportedServer => "snapshot.pg.acquire.unsupported_server",
        PgError::Tls => "snapshot.pg.acquire.tls",
        PgError::Secret => "snapshot.pg.acquire.secret",
        PgError::Configuration => "snapshot.pg.acquire.configuration",
    })
}

#[cfg(test)]
mod checkout_tests {
    use super::acquire_error;
    use crate::PgError;
    use hiroute_domain::PortErrorCode;

    #[test]
    fn checkout_causes_keep_distinct_static_labels_and_one_rpc_class() {
        for (error, label) in [
            (PgError::Connection, "snapshot.pg.acquire.connection"),
            (PgError::AcquireTimeout, "snapshot.pg.acquire.timeout"),
            (PgError::QueryTimeout, "snapshot.pg.acquire.query_timeout"),
            (PgError::Permission, "snapshot.pg.acquire.permission"),
            (
                PgError::Authentication,
                "snapshot.pg.acquire.authentication",
            ),
            (PgError::Database, "snapshot.pg.acquire.database"),
        ] {
            let mapped = acquire_error(error);
            assert_eq!(mapped.context, label);
            assert_eq!(mapped.code, PortErrorCode::Unavailable);
        }
    }
}
