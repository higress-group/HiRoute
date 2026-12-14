//! Version-bound enterprise Gateway material, owned only by management PostgreSQL.
mod bundle;
mod context;
mod deletion;
mod epoch;
mod inputs;
mod key;
mod material;
mod rotation;
mod schema;
mod state;
mod sync;
mod tier2;

pub use bundle::FrozenGatewayBundle;
pub use context::{SnapshotReadContext, SnapshotStamp};
pub use epoch::GatewayEpochStatus;
#[cfg(feature = "offline-import")]
pub(crate) use inputs::put_native_route_in;
pub use key::SnapshotProtectionKey;
pub use material::ProtectedCredentialMaterial;
#[cfg(feature = "offline-import")]
pub(crate) use material::read_agent_grant_in;
pub(crate) use state::material_aad;
pub use tier2::Tier2ContentAuthority;

use super::{PgControlRepository, sql::*};
use hiroute_domain::PortResult;

#[derive(Clone)]
pub struct PgGatewaySnapshots {
    pub(super) repository: PgControlRepository,
    pub(super) protection: SnapshotProtectionKey,
}

impl PgGatewaySnapshots {
    pub fn open(
        repository: PgControlRepository,
        protection: SnapshotProtectionKey,
    ) -> PortResult<Self> {
        let schema = repository.schema().to_owned();
        repository.run(move |pool| async move {
            let client = pool
                .get()
                .await
                .map_err(|_| unavailable("snapshot.pg.acquire"))?;
            schema::require(&client, &schema)
                .await
                .map_err(|_| unavailable("snapshot.pg.schema"))
        })?;
        Ok(Self {
            repository,
            protection,
        })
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
