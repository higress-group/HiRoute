//! Management queries read committed PostgreSQL projections, never a local
//! observation database or filesystem body cache. Tier 2 receivers populate the
//! typed content boundary independently of the ordinary Tier 1 stream.
pub(crate) mod analysis;
mod api_equivalent;
mod bridge;
pub mod capture_storage;
mod catalog;
mod content;
mod content_state;
mod delivery;
mod distributed_deletion;
pub(crate) mod fence;
pub(crate) mod ingest;
mod input_anchor;
mod legacy;
mod native_turns;
mod quality;
mod queries;
mod retention;
mod schema;
mod search;
mod sessions;
mod status;
pub mod tier2;
pub(crate) mod tier2_write;
mod timeline;
mod trust;
mod turns;
pub mod upstream_wire;
mod value;
mod witness;
use crate::{PgConfig, PgError, PgPool};
/// Error returned by this public PostgreSQL observation-query boundary.
pub use hiroute_domain::ObservationQueryError as Error;
use std::sync::Arc;
#[derive(Clone)]
pub struct PgObservationStore {
    bridge: Arc<bridge::Bridge>,
    maintenance_running: Arc<std::sync::atomic::AtomicBool>,
    maintenance_errors: Arc<std::sync::atomic::AtomicU64>,
    epoch: String,
    authority: Arc<hiroute_observation::DigestAuthority>,
    deletion_workspace: Option<hiroute_domain::WorkspaceId>,
}
impl PgObservationStore {
    fn check_workspace(&self, workspace: &hiroute_domain::WorkspaceId) -> Result<(), Error> {
        if self
            .deletion_workspace
            .as_ref()
            .is_some_and(|bound| bound != workspace)
        {
            return Err(Error::Unauthorized);
        }
        Ok(())
    }

    /// A workspace/epoch uses one deployment cursor identity across replicas and
    /// reopen. Persist only its domain-separated proof, never the signing key.
    pub fn bind_authority(&self, workspace: &hiroute_domain::WorkspaceId) -> Result<(), Error> {
        let workspace = workspace.to_string();
        let epoch = self.epoch.clone();
        let fingerprint = self.authority.worker_cursor_signature(
            "postgres-observation-authority/v1",
            encode(&(&workspace, &epoch))?.as_bytes(),
        );
        self.bridge.run(None, move |pool| async move {
            let mut db = pool.get().await.map_err(storage)?;
            let tx = db.transaction().await.map_err(storage)?;
            ingest::lock(&tx, &workspace, &epoch).await.map_err(storage)?;
            tx.execute("INSERT INTO observation_query_authority(workspace,control_epoch,fingerprint) VALUES($1,$2,$3) ON CONFLICT DO NOTHING", &[&workspace,&epoch,&fingerprint]).await.map_err(storage)?;
            let stored: String = tx.query_one("SELECT fingerprint FROM observation_query_authority WHERE workspace=$1 AND control_epoch=$2", &[&workspace,&epoch]).await.map_err(storage)?.get(0);
            if stored != fingerprint { return Err(Error::Unauthorized); }
            tx.commit().await.map_err(storage)
        })
    }
    /// Share the admitted management identity and pool; its runtime owner must
    /// outlive this adapter, as it does for the durable usage receiver.
    pub fn from_pool(
        pool: PgPool,
        control_epoch: String,
        authority: Arc<hiroute_observation::DigestAuthority>,
    ) -> Result<Self, Error> {
        if control_epoch.is_empty() || control_epoch.len() > 256 {
            return Err(Error::InvalidQuery);
        }
        Ok(Self::with_bridge(
            bridge::Bridge::from_pool(pool)?,
            control_epoch,
            authority,
        ))
    }
    pub fn open(
        config: PgConfig,
        control_epoch: String,
        authority: Arc<hiroute_observation::DigestAuthority>,
    ) -> Result<Self, Error> {
        if control_epoch.is_empty() || control_epoch.len() > 256 {
            return Err(Error::InvalidQuery);
        }
        Ok(Self::with_bridge(
            bridge::Bridge::open(config)?,
            control_epoch,
            authority,
        ))
    }
    fn with_bridge(
        bridge: bridge::Bridge,
        control_epoch: String,
        authority: Arc<hiroute_observation::DigestAuthority>,
    ) -> Self {
        Self {
            bridge: Arc::new(bridge),
            epoch: control_epoch,
            maintenance_running: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            maintenance_errors: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            authority,
            deletion_workspace: None,
        }
    }

    /// Rebind this observation store to another workspace and control epoch while
    /// sharing the same PG pool bridge and cursor signing authority.
    pub fn for_workspace(
        &self,
        workspace: hiroute_domain::WorkspaceId,
        control_epoch: String,
        distributed_deletions: bool,
    ) -> Result<Self, Error> {
        if control_epoch.is_empty() || control_epoch.len() > 256 {
            return Err(Error::InvalidQuery);
        }
        Ok(Self {
            bridge: Arc::clone(&self.bridge),
            maintenance_running: Arc::clone(&self.maintenance_running),
            maintenance_errors: Arc::clone(&self.maintenance_errors),
            epoch: control_epoch,
            authority: Arc::clone(&self.authority),
            deletion_workspace: distributed_deletions.then_some(workspace),
        })
    }

    pub fn control_epoch(&self) -> &str {
        &self.epoch
    }

    pub fn distributed_deletions_enabled(&self) -> bool {
        self.deletion_workspace.is_some()
    }
}
impl PgPool {
    /// Migration-role entry. Existing original Tier 1 records are preserved.
    /// Rebuild request projections from committed contiguous prefixes afterwards.
    pub async fn install_observation_query_schema(&self) -> Result<(), PgError> {
        let mut session = self.migration_session().await?;
        let tx = session.begin(&self.config.schema).await?;
        self.check_migration_prerequisites(&tx).await?;
        let exists:bool=tx.query_one("SELECT EXISTS(SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname=$1 AND (c.relname LIKE 'observation_query_%' OR c.relname LIKE 'observation_tier2_%'))",&[&self.config.schema]).await.map_err(PgError::database)?.try_get(0).map_err(|_|PgError::Schema)?;
        if exists {
            schema::before_install(&tx, &self.config.schema).await?;
        }
        tx.batch_execute(&format!(
            "SET LOCAL search_path=\"{}\",pg_catalog",
            self.config.schema
        ))
        .await
        .map_err(PgError::database)?;
        tx.batch_execute(include_str!("schema.sql"))
            .await
            .map_err(PgError::database)?;
        tx.batch_execute(include_str!("analysis/schema.sql"))
            .await
            .map_err(PgError::database)?;
        tx.batch_execute(include_str!("analysis/native/schema.sql"))
            .await
            .map_err(PgError::database)?;
        tx.batch_execute(include_str!("analysis/numeric/schema.sql"))
            .await
            .map_err(PgError::database)?;
        tx.batch_execute(include_str!("analysis/reasons-schema.sql"))
            .await
            .map_err(PgError::database)?;
        crate::compensation::production::installed(&tx, &self.config.schema)
            .await
            .map_err(|_| PgError::Schema)?;
        tx.batch_execute(crate::compensation::SCHEMA)
            .await
            .map_err(PgError::database)?;

        tier2::install(&tx, &self.config.schema).await?;
        tx.batch_execute(include_str!("upstream_wire/schema.sql"))
            .await
            .map_err(PgError::database)?;
        capture_storage::install(&tx).await?;
        let row = tx
            .query_one(
                "SELECT version FROM observation_query_version WHERE singleton=true",
                &[],
            )
            .await
            .map_err(PgError::database)?;
        if row.try_get::<_, i32>(0).map_err(|_| PgError::Schema)? != 1 {
            return Err(PgError::Schema);
        }
        schema::validate(&tx, &self.config.schema).await?;
        tx.commit().await.map_err(PgError::database)
    }
}
fn storage(_: impl std::fmt::Debug) -> Error {
    Error::Unavailable
}
fn decode<T: serde::de::DeserializeOwned>(s: &str) -> Result<T, Error> {
    serde_json::from_str(s).map_err(|_| Error::Corrupt)
}
fn encode<T: serde::Serialize>(value: &T) -> Result<String, Error> {
    serde_json::to_string(value).map_err(|_| Error::Corrupt)
}

fn read_deadline(reader: &hiroute_domain::ObservationReaderContext) -> Option<std::time::Instant> {
    Some(
        reader
            .query_deadline()
            .unwrap_or_else(|| std::time::Instant::now() + reader.query_budget()),
    )
}
fn encode_cursor<T: serde::Serialize>(
    authority: &hiroute_observation::DigestAuthority,
    value: &T,
) -> Result<String, Error> {
    let body = encode(value)?;
    let signature =
        authority.worker_cursor_signature("postgres-observation-query/v1", body.as_bytes());
    encode(&(body, signature))
}
fn decode_cursor<T: serde::de::DeserializeOwned>(
    authority: &hiroute_observation::DigestAuthority,
    value: &str,
) -> Result<T, Error> {
    if value.len() > 16384 {
        return Err(Error::InvalidQuery);
    }
    let (body, signature): (String, String) = decode(value).map_err(|_| Error::StalePreview)?;
    if !authority.verify_worker_cursor_signature(
        "postgres-observation-query/v1",
        body.as_bytes(),
        &signature,
    ) {
        return Err(Error::StalePreview);
    }
    decode(&body)
}

async fn request_watermark(
    tx: &tokio_postgres::Transaction<'_>,
    workspace: &str,
    epoch: &str,
) -> Result<i64, Error> {
    tx.query_one(
        "SELECT COALESCE(MAX(id),0) FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2",
        &[&workspace, &epoch],
    )
    .await
    .map_err(storage)?
    .try_get(0)
    .map_err(storage)
}

async fn visibility(
    tx: &tokio_postgres::Transaction<'_>,
    workspace: &str,
    epoch: &str,
) -> Result<i64, Error> {
    Ok(tx
        .query_opt(
            "SELECT visibility FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2",
            &[&workspace, &epoch],
        )
        .await
        .map_err(storage)?
        .map_or(0, |r| r.get(0)))
}
async fn check_visibility(
    db: &tokio_postgres::Client,
    workspace: &str,
    epoch: &str,
    expected: i64,
) -> Result<(), Error> {
    let current = db
        .query_opt(
            "SELECT visibility FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2",
            &[&workspace, &epoch],
        )
        .await
        .map_err(storage)?
        .map_or(0, |r| r.get::<_, i64>(0));
    if current != expected {
        return Err(Error::StalePreview);
    }
    Ok(())
}
