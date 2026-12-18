//! Explicit stopped-local-to-isolated-PG import. Never called by ordinary startup.
//! Source bytes remain untouched; staging is encrypted with the deployment key.

mod archive;
mod verification;
pub use verification::ObservationVerifier;
mod budget;
mod budget_owner;
mod budget_state;
mod capacity_pending;
mod content;
mod grant_recovery;
pub use grant_recovery::{GrantRecoveryPending, GrantRecoveryReport, PreparedImportedGrant};
mod credential_binding;
mod legacy_rollup;
mod managed_progress;
mod managed_text;
mod mapping;
mod native_binding;
pub use native_binding::{NativeImportBinding, NativeImportBindings};
mod control_recovery;
mod materials;
mod observation;
mod observation_state;
mod pending_valuation;
mod provider_workspaces;
mod reconcile;
mod recovery;
mod rows;
#[cfg(test)]
mod tests;
mod valuation;
pub use reconcile::Reconciliation;

use crate::{PgConfig, PgError, PgPool, snapshot::SnapshotProtectionKey};
use hiroute_domain::CanonicalDigest;
use hiroute_local_storage::{
    LocalStorageError,
    offline_import::{
        AssetAvailability, DatabaseRole, ImportManifest, OfflineImportSource, TableManifest,
    },
};
use serde::Serialize;
use std::{
    io::{self, Write},
    path::Path,
};
use tokio::runtime::Runtime;
use zeroize::Zeroizing;

#[derive(Clone, Copy, Debug, thiserror::Error, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportError {
    #[error("source admission or integrity failed")]
    Source,
    #[error("target PostgreSQL operation failed")]
    Database,
    #[error("target import identity or protection key differs")]
    Identity,
    #[error("target is not empty or an import is already active")]
    TargetOccupied,
    #[error("target protected material failed authentication")]
    Protection,
    #[error("target data mapping is unsupported or incomplete")]
    Mapping,
    #[error("target reconciliation failed; cutover is blocked")]
    Reconciliation,
    #[error("offline import runtime unavailable")]
    Runtime,
}
impl From<PgError> for ImportError {
    fn from(_: PgError) -> Self {
        Self::Database
    }
}
impl From<tokio_postgres::Error> for ImportError {
    fn from(_: tokio_postgres::Error) -> Self {
        Self::Database
    }
}
impl From<LocalStorageError> for ImportError {
    fn from(_: LocalStorageError) -> Self {
        Self::Source
    }
}

#[derive(Debug, Serialize)]
pub struct ImportStatus {
    pub source_id: String,
    pub cutoff_ms: i64,
    pub state: String,
    pub completed_units: i64,
    pub mapped_units: i64,
}

/// Blocking operator surface. Do not run on a Tokio executor thread. Each source
/// table/file and its completed checkpoint commit together with synchronous_commit.
/// The dedicated session lock excludes concurrent importers across processes.
pub struct OfflineImportTarget {
    runtime: Runtime,
    pool: PgPool,
    lock: crate::PgSession,
    key: SnapshotProtectionKey,
    schema: String,
}
impl OfflineImportTarget {
    /// The PG configuration must use the offline migration/owner identity. The
    /// database must already have current product schemas and no serving writer.
    pub fn open(mut config: PgConfig, key: SnapshotProtectionKey) -> Result<Self, ImportError> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| ImportError::Runtime)?;
        config.validate()?;
        config.pool_max_size = config.pool_max_size.max(2);
        let schema = config.schema.clone();
        let pool = runtime.block_on(PgPool::open(config))?;
        let lock = runtime.block_on(pool.get())?;
        let migrating: bool = runtime
            .block_on(lock.query_one(
                "SELECT pg_try_advisory_lock($1)",
                &[&crate::migration::MIGRATION_LOCK],
            ))?
            .get(0);
        if !migrating {
            return Err(ImportError::TargetOccupied);
        }
        let admitted: bool = runtime
            .block_on(lock.query_one(
                "SELECT pg_try_advisory_lock(hashtextextended($1,0))",
                &[&format!("hiroute.offline-import:{schema}")],
            ))?
            .get(0);
        if !admitted {
            return Err(ImportError::TargetOccupied);
        }
        runtime.block_on(lock.batch_execute(
            &include_str!("schema.sql").replace("{schema}", &format!("\"{schema}\"")),
        ))?;
        // Bootstrap's runtime default privileges must not expose recovery
        // archives or permit the serving role to manufacture a ready checkpoint.
        for table in [
            "offline_import_job",
            "offline_import_unit",
            "offline_import_item",
            "offline_import_mapping",
            "offline_import_budget_opening",
            "offline_import_grant_recovery",
            "offline_import_budget_receipt",
            "offline_import_native_binding",
            "offline_import_terminal_recovery",
            "offline_import_control_recovery",
            "offline_import_credential_binding",
            "offline_import_fact_stream",
            "observation_query_valuation_work",
        ] {
            let grantees=runtime.block_on(lock.query("SELECT DISTINCT acl.grantee,CASE WHEN acl.grantee=0 THEN 'PUBLIC' ELSE pg_get_userbyid(acl.grantee) END FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace CROSS JOIN LATERAL aclexplode(coalesce(c.relacl,acldefault('r',c.relowner))) acl WHERE n.nspname=$1 AND c.relname=$2 AND acl.grantee<>c.relowner",&[&schema,&table]))?;
            for row in grantees {
                let oid: u32 = row.get(0);
                let name: String = row.get(1);
                let role = if oid == 0 {
                    "PUBLIC".into()
                } else {
                    format!("\"{}\"", name.replace('"', "\"\""))
                };
                runtime.block_on(
                    lock.batch_execute(&format!("REVOKE ALL ON \"{schema}\".{table} FROM {role}")),
                )?;
                if matches!(
                    table,
                    "offline_import_job" | "offline_import_credential_binding"
                ) {
                    runtime.block_on(lock.batch_execute(&format!(
                        "GRANT SELECT ON \"{schema}\".{table} TO {role}"
                    )))?;
                }
            }
        }
        Ok(Self {
            runtime,
            pool,
            lock,
            key,
            schema,
        })
    }

    pub fn status(&self) -> Result<Option<ImportStatus>, ImportError> {
        let sql = format!(
            "SELECT source_id,cutoff_ms,state,(SELECT count(*) FROM {s}.offline_import_unit),(SELECT count(*) FROM {s}.offline_import_mapping) FROM {s}.offline_import_job WHERE singleton",
            s = self.quoted_schema()
        );
        Ok(self
            .runtime
            .block_on(self.lock.query_opt(&sql, &[]))?
            .map(|r| ImportStatus {
                source_id: r.get(0),
                cutoff_ms: r.get(1),
                state: r.get(2),
                completed_units: r.get(3),
                mapped_units: r.get(4),
            }))
    }

    /// Resume uses the cutoff and identity retained in PG, never a fresh cutoff.
    pub fn resume_source(
        &self,
        root: &Path,
        scratch: &Path,
    ) -> Result<OfflineImportSource, ImportError> {
        let job = self.status()?.ok_or(ImportError::Identity)?;
        Ok(OfflineImportSource::resume(
            root,
            scratch,
            job.cutoff_ms,
            &job.source_id,
            &ObservationVerifier,
        )?)
    }

    pub fn stage(&self, source: &OfflineImportSource) -> Result<ImportStatus, ImportError> {
        self.begin(source.manifest())?;
        for db in &source.manifest().databases {
            for table in &db.tables {
                self.stage_table(source, db.role, table)?;
            }
        }
        for asset in source
            .manifest()
            .observation_assets
            .iter()
            .chain(&source.manifest().control_assets.assets)
        {
            let unit = format!("asset:{}", asset.relative_path);
            if asset.availability != AssetAvailability::Present {
                self.stage_bytes(
                    source.manifest(),
                    &unit,
                    &serde_json::to_vec(asset).map_err(|_| ImportError::Source)?,
                )?;
                continue;
            }
            let mut db = self.runtime.block_on(self.pool.get())?;
            let tx = self.runtime.block_on(db.transaction())?;
            self.runtime
                .block_on(tx.batch_execute("SET LOCAL synchronous_commit=on"))?;
            let mut ordinal = 0_i64;
            let mut failure = None;
            {
                let mut sink = ChunkWriter(|bytes: &[u8]| {
                    match self.put(&tx, &source.manifest().source_id, &unit, ordinal, bytes) {
                        Ok(()) => {
                            ordinal += 1;
                            Ok(())
                        }
                        Err(error) => {
                            failure = Some(error);
                            Err(io::Error::other("target write failed"))
                        }
                    }
                });
                let result = source.read_asset(&asset.relative_path, &mut sink);
                if let Some(error) = failure {
                    return Err(error);
                }
                result?;
            }
            self.finish_unit(
                &tx,
                &source.manifest().source_id,
                &unit,
                ordinal,
                asset.sha256.as_deref().ok_or(ImportError::Source)?,
            )?;
            self.runtime.block_on(tx.commit())?;
        }
        let mut credential_count = 0_u64;
        let mut error = None;
        source
            .visit_live_credentials(|reference, secret| {
                let unit = format!(
                    "credential:{}",
                    CanonicalDigest::of(reference)
                        .map_err(|_| LocalStorageError::InvalidData)?
                        .as_str()
                );
                let bytes = Zeroizing::new(
                    serde_json::to_vec(&(reference, secret.expose()))
                        .map_err(|_| LocalStorageError::InvalidData)?,
                );
                match self.stage_bytes(source.manifest(), &unit, &bytes) {
                    Ok(()) => {
                        credential_count += 1;
                        Ok(())
                    }
                    Err(e) => {
                        error = Some(e);
                        Err(LocalStorageError::InvalidData)
                    }
                }
            })
            .map_err(|_| error.unwrap_or(ImportError::Source))?;
        if credential_count != source.manifest().secrets.live_entries {
            return Err(ImportError::Reconciliation);
        }
        let mut error = None;
        source
            .visit_active_grants(|reference, material| {
                let unit = format!(
                    "grant:{}",
                    CanonicalDigest::of(reference)
                        .map_err(|_| LocalStorageError::InvalidData)?
                        .as_str()
                );
                let bytes = Zeroizing::new(
                    serde_json::to_vec(&(reference, material.expose()))
                        .map_err(|_| LocalStorageError::InvalidData)?,
                );
                self.stage_bytes(source.manifest(), &unit, &bytes)
                    .map_err(|e| {
                        error = Some(e);
                        LocalStorageError::InvalidData
                    })
            })
            .map_err(|_| error.unwrap_or(ImportError::Source))?;
        self.runtime.block_on(self.lock.execute(&format!("UPDATE {}.offline_import_job SET state='staged' WHERE singleton AND state='staging'",self.quoted_schema()),&[]))?;
        self.status()?.ok_or(ImportError::Identity)
    }

    fn begin(&self, manifest: &ImportManifest) -> Result<(), ImportError> {
        if manifest.format != "hiroute.offline-import-source/v1" {
            return Err(ImportError::Identity);
        }
        let json = serde_json::to_string(manifest).map_err(|_| ImportError::Source)?;
        if let Some(job) = self.status()? {
            if job.state == "ready" {
                return Err(ImportError::TargetOccupied);
            }
            let row=self.runtime.block_on(self.lock.query_one(&format!("SELECT manifest_json,protection_key_id FROM {}.offline_import_job WHERE singleton",self.quoted_schema()),&[]))?;
            if job.source_id != manifest.source_id
                || job.cutoff_ms != manifest.cutoff_ms
                || row.get::<_, String>(0) != json
                || row.get::<_, String>(1) != self.key.identity().as_str()
            {
                return Err(ImportError::Identity);
            }
            return Ok(());
        }
        // Refuse mixing a capture with existing product data, across all public
        // control and observation scopes. Empty schema marker rows are allowed.
        let s = self.quoted_schema();
        let tables=self.runtime.block_on(self.lock.query("SELECT c.relname FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname=$1 AND c.relkind IN ('r','p') ORDER BY c.relname",&[&self.schema]))?;
        for table in tables {
            let name: String = table.get(0);
            if name == "observation_managed_text_progress_clock" {
                let pristine:bool=self.runtime.block_on(self.lock.query_one(&format!("SELECT count(*)=1 AND bool_and(singleton AND next_order_seq=0) FROM {s}.observation_managed_text_progress_clock"),&[]))?.get(0);
                if !pristine {
                    return Err(ImportError::TargetOccupied);
                }
                continue;
            }
            if matches!(
                name.as_str(),
                "management_bootstrap"
                    | "control_repository_meta"
                    | "gateway_sync_meta"
                    | "observation_query_version"
                    | "observation_tier2_version"
            ) {
                continue;
            }
            let table = format!("\"{}\"", name.replace('"', "\"\""));
            let occupied: bool = self
                .runtime
                .block_on(
                    self.lock
                        .query_one(&format!("SELECT EXISTS(SELECT 1 FROM {s}.{table})"), &[]),
                )?
                .get(0);
            if occupied {
                return Err(ImportError::TargetOccupied);
            }
        }
        self.runtime.block_on(self.lock.execute(&format!("INSERT INTO {s}.offline_import_job(source_id,cutoff_ms,manifest_json,protection_key_id,state) VALUES($1,$2,$3,$4,'staging')"),&[&manifest.source_id,&manifest.cutoff_ms,&json,&self.key.identity().as_str()]))?;
        Ok(())
    }

    fn stage_table(
        &self,
        source: &OfflineImportSource,
        role: DatabaseRole,
        table: &TableManifest,
    ) -> Result<(), ImportError> {
        let unit = table_unit(role, &table.name);
        let mut db = self.runtime.block_on(self.pool.get())?;
        let tx = self.runtime.block_on(db.transaction())?;
        self.runtime
            .block_on(tx.batch_execute("SET LOCAL synchronous_commit=on"))?;
        let mut target_error = None;
        source
            .read_table(role, &table.name, |columns, ordinal, values| {
                if columns != table.columns {
                    return Err(LocalStorageError::InvalidData);
                }
                let bytes = Zeroizing::new(
                    serde_json::to_vec(values).map_err(|_| LocalStorageError::InvalidData)?,
                );
                let ordinal = i64::try_from(ordinal).map_err(|_| LocalStorageError::InvalidData)?;
                self.put(&tx, &source.manifest().source_id, &unit, ordinal, &bytes)
                    .map_err(|e| {
                        target_error = Some(e);
                        LocalStorageError::InvalidData
                    })
            })
            .map_err(|_| target_error.unwrap_or(ImportError::Source))?;
        self.finish_unit(
            &tx,
            &source.manifest().source_id,
            &unit,
            i64::try_from(table.row_count).map_err(|_| ImportError::Source)?,
            &table.digest,
        )?;
        self.runtime.block_on(tx.commit())?;
        Ok(())
    }

    fn stage_bytes(
        &self,
        manifest: &ImportManifest,
        unit: &str,
        bytes: &[u8],
    ) -> Result<(), ImportError> {
        let mut db = self.runtime.block_on(self.pool.get())?;
        let tx = self.runtime.block_on(db.transaction())?;
        self.runtime
            .block_on(tx.batch_execute("SET LOCAL synchronous_commit=on"))?;
        self.put(&tx, &manifest.source_id, unit, 0, bytes)?;
        self.finish_unit(
            &tx,
            &manifest.source_id,
            unit,
            1,
            CanonicalDigest::of_bytes(bytes).as_str(),
        )?;
        self.runtime.block_on(tx.commit())?;
        Ok(())
    }

    fn put(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        source: &str,
        unit: &str,
        ordinal: i64,
        bytes: &[u8],
    ) -> Result<(), ImportError> {
        let s = self.quoted_schema();
        let digest = CanonicalDigest::of_bytes(bytes).to_string();
        let aad = serde_json::to_vec(&(
            "hiroute.offline-import-item/v1",
            source,
            unit,
            ordinal,
            &digest,
        ))
        .map_err(|_| ImportError::Protection)?;
        if let Some(row)=self.runtime.block_on(tx.query_opt(&format!("SELECT digest,nonce,ciphertext FROM {s}.offline_import_item WHERE source_id=$1 AND unit=$2 AND ordinal=$3"),&[&source,&unit,&ordinal]))? {
            if row.get::<_,String>(0)!=digest {return Err(ImportError::Identity)}
            let clear=self.key.open(&aad,&row.get::<_,Vec<u8>>(1),&row.get::<_,Vec<u8>>(2)).map_err(|_|ImportError::Protection)?;
            if clear.expose()!=bytes {return Err(ImportError::Identity)}
            return Ok(())
        }
        let (nonce, ciphertext) = self
            .key
            .seal(&aad, bytes)
            .map_err(|_| ImportError::Protection)?;
        self.runtime.block_on(tx.execute(&format!("INSERT INTO {s}.offline_import_item(source_id,unit,ordinal,digest,nonce,ciphertext) VALUES($1,$2,$3,$4,$5,$6)"),&[&source,&unit,&ordinal,&digest,&nonce,&ciphertext]))?;
        Ok(())
    }

    fn finish_unit(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        source: &str,
        unit: &str,
        count: i64,
        digest: &str,
    ) -> Result<(), ImportError> {
        let s = self.quoted_schema();
        let row=self.runtime.block_on(tx.query_one(&format!("SELECT count(*),min(ordinal),max(ordinal) FROM {s}.offline_import_item WHERE source_id=$1 AND unit=$2"),&[&source,&unit]))?;
        if row.get::<_, i64>(0) != count
            || (count > 0
                && (row.get::<_, Option<i64>>(1) != Some(0)
                    || row.get::<_, Option<i64>>(2) != Some(count - 1)))
        {
            return Err(ImportError::Reconciliation);
        }
        self.runtime.block_on(tx.execute(&format!("INSERT INTO {s}.offline_import_unit(source_id,unit,item_count,digest) VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING"),&[&source,&unit,&count,&digest]))?;
        let row=self.runtime.block_on(tx.query_one(&format!("SELECT item_count,digest FROM {s}.offline_import_unit WHERE source_id=$1 AND unit=$2"),&[&source,&unit]))?;
        if row.get::<_, i64>(0) != count || row.get::<_, String>(1) != digest {
            return Err(ImportError::Identity);
        }
        Ok(())
    }
    fn quoted_schema(&self) -> String {
        format!("\"{}\"", self.schema)
    }
}
impl Drop for OfflineImportTarget {
    fn drop(&mut self) {
        let _ = self.runtime.block_on(self.lock.query_one(
            "SELECT pg_advisory_unlock($1)",
            &[&crate::migration::MIGRATION_LOCK],
        ));
        let _ = self.runtime.block_on(self.lock.query_one(
            "SELECT pg_advisory_unlock(hashtextextended($1,0))",
            &[&format!("hiroute.offline-import:{}", self.schema)],
        ));
    }
}
struct ChunkWriter<F>(F);
impl<F: FnMut(&[u8]) -> io::Result<()>> Write for ChunkWriter<F> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        (self.0)(bytes)?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
fn table_unit(role: DatabaseRole, name: &str) -> String {
    let role = match role {
        DatabaseRole::Control => "control",
        DatabaseRole::Runtime => "runtime",
        DatabaseRole::Secrets => "secrets",
        DatabaseRole::Observation => "observation",
    };
    format!("table:{role}:{name}")
}

fn canonical_json(value: &impl serde::Serialize) -> Result<String, ImportError> {
    serde_json::to_value(value)
        .map(hiroute_domain::canonicalize_json)
        .map(|value| value.to_string())
        .map_err(|_| ImportError::Mapping)
}
