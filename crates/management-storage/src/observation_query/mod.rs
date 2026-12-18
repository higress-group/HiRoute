//! Management queries read committed PostgreSQL projections, never a local
//! observation database or filesystem body cache. Tier 2 receivers populate the
//! typed content boundary independently of the ordinary Tier 1 stream.
pub(crate) mod analysis;
mod api_equivalent;
mod bridge;
pub(crate) mod capacity_import;
pub mod capture_storage;
mod catalog;
mod content;
mod content_state;
mod delivery;
mod distributed_deletion;
pub(crate) mod fence;
#[cfg(feature = "offline-import")]
pub(crate) mod import_history;
pub(crate) mod ingest;
mod input_anchor;
mod legacy;
pub(crate) mod legacy_rollup;
mod loss;
pub(crate) mod managed_text;
mod native_turns;
mod quality;
mod queries;
mod recovery;
pub use crate::recovery_qualification::{
    RecoveryOwnerReceipt as RecoveryReadReceipt, RecoveryQualification as RecoveryReadQualification,
};
pub(crate) use recovery::qualification::qualify as qualify_recovery_binding;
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
pub(crate) mod valuation_pending;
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
    historical_capture_scan: Arc<std::sync::atomic::AtomicUsize>,
    historical_receipt_scan: Arc<std::sync::atomic::AtomicUsize>,
    epoch: String,
    authority: Arc<hiroute_observation::DigestAuthority>,
    deletion_workspace: Option<hiroute_domain::WorkspaceId>,
    read_workspace: Option<hiroute_domain::WorkspaceId>,
}
impl PgObservationStore {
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
            tx.batch_execute("SET LOCAL synchronous_commit=on").await.map_err(storage)?;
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
            historical_capture_scan: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            historical_receipt_scan: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            authority,
            deletion_workspace: None,
            read_workspace: None,
        }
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
        tx.batch_execute("SET LOCAL synchronous_commit=on")
            .await
            .map_err(PgError::database)?;
        tx.batch_execute(&format!(
            "SET LOCAL search_path=\"{}\",pg_catalog",
            self.config.schema
        ))
        .await
        .map_err(PgError::database)?;
        tx.batch_execute(include_str!("schema.sql"))
            .await
            .map_err(PgError::database)?;
        tx.batch_execute(include_str!("capacity_import-schema.sql"))
            .await
            .map_err(PgError::database)?;
        capacity_import::protect_jobs(&tx, &self.config.schema).await?;
        tx.batch_execute(include_str!("analysis/schema.sql"))
            .await
            .map_err(PgError::database)?;
        tx.batch_execute(include_str!("analysis/recovery/schema.sql"))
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
        let gateway: bool = tx
            .query_one(
                "SELECT to_regclass($1) IS NOT NULL",
                &[&format!("{}.gateway_deletion_barriers", self.config.schema)],
            )
            .await
            .map_err(PgError::database)?
            .try_get(0)
            .map_err(|_| PgError::Schema)?;
        if gateway {
            tx.batch_execute("CREATE INDEX IF NOT EXISTS gateway_deletion_session_generation ON gateway_deletion_barriers(workspace_id,control_epoch,session_id,session_generation DESC)").await.map_err(PgError::database)?;
        }

        tx.batch_execute(include_str!("managed_text/schema.sql"))
            .await
            .map_err(PgError::database)?;
        tier2::install(&tx).await?;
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

/// Historical local binary objects are admitted by the explicit source importer,
/// not by a Gateway bundle. Recheck both their transport hash and original HMAC.
#[allow(clippy::too_many_arguments)]
async fn imported_binary(
    tx: &tokio_postgres::Transaction<'_>,
    workspace: &hiroute_domain::WorkspaceId,
    epoch: &str,
    request: &str,
    id: &str,
    budget: usize,
    authority: &hiroute_observation::DigestAuthority,
    media: &str,
) -> Result<Option<Vec<u8>>, Error> {
    let installed: bool = tx
        .query_one(
            "SELECT to_regclass('offline_import_binary') IS NOT NULL",
            &[],
        )
        .await
        .map_err(storage)?
        .get(0);
    if !installed {
        return Ok(None);
    }
    let budget = i64::try_from(budget).map_err(storage)?;
    let row=tx.query_opt("SELECT digest,sha256,CASE WHEN octet_length(body)<=$5 THEN body END FROM offline_import_binary WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND content_id=$4",&[&workspace.as_str(),&epoch,&request,&id,&budget]).await.map_err(storage)?;
    let Some(row) = row else { return Ok(None) };
    let body: Vec<u8> = row
        .get::<_, Option<Vec<u8>>>(2)
        .ok_or(Error::InvalidQuery)?;
    if hiroute_domain::CanonicalDigest::of_bytes(&body).as_str() != row.get::<_, String>(1)
        || authority.content_blob_digest(media, &body).as_str() != row.get::<_, String>(0)
    {
        return Err(Error::Corrupt);
    }
    Ok(Some(body))
}
