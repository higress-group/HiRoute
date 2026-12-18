//! Explicit offline source for a separate management database. Keep this handle alive
//! until the destination has checked its staged contents against the manifest.
mod assets;
mod evidence;
mod snapshot;
mod sqlite;
#[cfg(test)]
mod tests;

use crate::LocalStorageError;
use crate::secrets::offline_import::OfflineSecretSource;
use hiroute_domain::{
    AgentAccessGrantMaterial, AgentAccessGrantRefV1, CanonicalDigest, CredentialRefV1,
    ProtectedSecret,
};
use rusqlite::Connection;
use serde::Serialize;
use snapshot::{Scratch, StoppedRoot};
use sqlite::SqliteSource;
use std::{
    collections::BTreeMap,
    io::Write,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

pub use crate::secrets::offline_import::SecretIntegrity;
pub use rusqlite::Connection as ObservationImportConnection;

/// Observation owns its schema and keyed content format. The import composition
/// supplies that authority while this reader owns stopped-source file access.
pub trait ObservationImportVerifier {
    fn validate_snapshot(
        &self,
        connection: &ObservationImportConnection,
    ) -> Result<(), LocalStorageError>;
    fn content_accumulator(
        &self,
        key: [u8; 32],
        media_type: &str,
    ) -> Box<dyn ObservationImportDigest>;
    fn chunk_bytes(&self) -> usize;
}

/// Streaming digest state supplied by the observation format owner.
pub trait ObservationImportDigest {
    fn update(&mut self, bytes: &[u8]);
    fn finish(self: Box<Self>) -> (String, u64);
}

#[cfg(test)]
#[path = "../../../management-storage/src/offline_import/verification.rs"]
mod verification;

pub use assets::{AssetAvailability, AssetKind, AssetManifest, ControlAssetInventory};
pub use evidence::{
    BudgetBalanceEvidence, ExternalCredentialReference, PublicationHeadEvidence, SourceEvidence,
    TableEvidence,
};
pub use sqlite::{EXCLUDED_DERIVED_TABLES, SqliteValue, TableManifest};

const FORMAT: &str = "hiroute.offline-import-source/v1";

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DatabaseRole {
    Control,
    Runtime,
    Secrets,
    Observation,
}

impl DatabaseRole {
    const ALL: [Self; 4] = [
        Self::Control,
        Self::Runtime,
        Self::Secrets,
        Self::Observation,
    ];

    fn relative_path(self) -> &'static str {
        match self {
            Self::Control => "live/control.db",
            Self::Runtime => "live/runtime.db",
            Self::Secrets => "live/secrets.db",
            Self::Observation => "observation/activity.db",
        }
    }

    fn identity(
        self,
        db: &Connection,
        verifier: &dyn ObservationImportVerifier,
    ) -> Result<(u32, String), LocalStorageError> {
        if self == Self::Observation {
            verifier.validate_snapshot(db)?;
            return Ok(db.query_row(
                "SELECT CAST(v.value AS INTEGER),g.value FROM observation_meta v,observation_meta g
                 WHERE v.key='schema_version' AND g.key='format_generation'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?);
        }
        let version: u32 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version != crate::migrations::LATEST_SCHEMA_VERSION {
            return Err(LocalStorageError::UpgradeSourceUnsupported);
        }
        let marker: (u32, u32) = db.query_row(
            "SELECT format_version,converted FROM stable_storage_format WHERE singleton=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if marker != (1, 1) {
            return Err(LocalStorageError::UpgradeSourceUnsupported);
        }
        let identity_sql = if self == Self::Secrets {
            "SELECT store_uuid FROM secret_store_meta WHERE singleton=1"
        } else {
            "SELECT store_uuid FROM storage_meta WHERE singleton=1"
        };
        let identity: String = db.query_row(identity_sql, [], |r| r.get(0))?;
        if identity.is_empty() {
            return Err(LocalStorageError::InvalidData);
        }
        Ok((version, identity))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct DatabaseManifest {
    pub role: DatabaseRole,
    pub store_id: String,
    pub schema_version: u32,
    pub schema_digest: String,
    pub tables: Vec<TableManifest>,
}

/// Content identity covers the format, retained cutoff, logical schema and rows,
/// business witnesses, authority binding and file inventory. It omits absolute
/// capture paths, wall clock of the attempt and scratch filenames.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ImportManifest {
    pub format: &'static str,
    pub source_id: String,
    pub cutoff_ms: i64,
    pub databases: Vec<DatabaseManifest>,
    pub observation_assets: Vec<AssetManifest>,
    pub control_assets: ControlAssetInventory,
    pub observation_key_fingerprint: String,
    pub secrets: SecretIntegrity,
    pub evidence: SourceEvidence,
}

pub struct OfflineImportSource {
    manifest: ImportManifest,
    databases: BTreeMap<DatabaseRole, SqliteSource>,
    credentials: OfflineSecretSource,
    // Drop every SQLite connection before cleanup (including on Windows).
    _scratch: Scratch,
    root: StoppedRoot,
}

impl OfflineImportSource {
    /// Call only after stopping all source writers and automatic restarts.
    /// Scratch must already exist outside storage. Persist the first cutoff and
    /// source_id with the destination import attempt and use both when resuming.
    pub fn open(
        storage_root: &Path,
        scratch_parent: &Path,
        cutoff_ms: i64,
        verifier: &dyn ObservationImportVerifier,
    ) -> Result<Self, LocalStorageError> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| LocalStorageError::InvalidData)?;
        if cutoff_ms < 0 || cutoff_ms as u128 > now.as_millis() {
            return Err(LocalStorageError::InvalidData);
        }
        let root = StoppedRoot::acquire(storage_root)?;
        let scratch = Scratch::copy_from(&root, scratch_parent)?;
        let mut databases = BTreeMap::new();
        let mut stores = Vec::new();
        for role in DatabaseRole::ALL {
            let db = SqliteSource::open(&scratch.path().join(role.relative_path()))?;
            let (schema_version, store_id) = role.identity(db.connection(), verifier)?;
            let tables = db
                .table_names()?
                .iter()
                .map(|name| db.stream_table(name, |_, _, _| Ok(())))
                .collect::<Result<Vec<_>, _>>()?;
            stores.push(DatabaseManifest {
                role,
                store_id,
                schema_version,
                schema_digest: db.schema_digest()?,
                tables,
            });
            databases.insert(role, db);
        }
        let connection = |role| databases[&role].connection();
        let secrets_db = connection(DatabaseRole::Secrets);
        let key_id: String = secrets_db.query_row(
            "SELECT key_id FROM secret_store_meta WHERE singleton=1",
            [],
            |r| r.get(0),
        )?;
        snapshot::check_backup_group(&root.path, &stores, &key_id)?;
        let credentials = OfflineSecretSource::open(
            &scratch.path().join(DatabaseRole::Secrets.relative_path()),
            &root.path.join("master-key"),
        )?;
        let secrets = credentials.verify()?;
        let observation = connection(DatabaseRole::Observation);
        let evidence = evidence::summarize(
            connection(DatabaseRole::Control),
            connection(DatabaseRole::Runtime),
            secrets_db,
            observation,
        )?;
        credentials.verify_pending_grants(&evidence.pending_operation_ids)?;
        let key = snapshot::observation_key(&root.path)?;
        let observation_key_fingerprint = CanonicalDigest::of_bytes(&key[..]).as_str().to_owned();
        let observation_assets =
            assets::collect_observation_assets(&root.path, observation, verifier, *key, cutoff_ms)?;
        let control_assets = assets::collect_control_assets(
            &root.path,
            &scratch.path().join(DatabaseRole::Control.relative_path()),
        )?;
        let source_id = CanonicalDigest::of(&(
            FORMAT,
            cutoff_ms,
            &stores,
            &observation_assets,
            &control_assets,
            &observation_key_fingerprint,
            &secrets,
            &evidence,
        ))
        .map_err(|_| LocalStorageError::InvalidData)?
        .as_str()
        .to_owned();
        root.recheck()?;
        Ok(Self {
            manifest: ImportManifest {
                format: FORMAT,
                source_id,
                cutoff_ms,
                databases: stores,
                observation_assets,
                control_assets,
                observation_key_fingerprint,
                secrets,
                evidence,
            },
            databases,
            credentials,
            _scratch: scratch,
            root,
        })
    }

    pub fn manifest(&self) -> &ImportManifest {
        &self.manifest
    }

    /// Reopen only the exact generation recorded with an interrupted staging job.
    /// A mismatch returns before the caller can receive any rows or files.
    pub fn resume(
        storage_root: &Path,
        scratch_parent: &Path,
        cutoff_ms: i64,
        expected_source_id: &str,
        verifier: &dyn ObservationImportVerifier,
    ) -> Result<Self, LocalStorageError> {
        let source = Self::open(storage_root, scratch_parent, cutoff_ms, verifier)?;
        if source.manifest.source_id != expected_source_id {
            return Err(LocalStorageError::InvalidData);
        }
        Ok(source)
    }

    /// Stage rows by (source_id, role, table, ordinal). A returned error must
    /// abort that unit. Only the complete stream proves its count and digest.
    pub fn read_table(
        &self,
        role: DatabaseRole,
        table: &str,
        visitor: impl FnMut(&[String], u64, &[SqliteValue]) -> Result<(), LocalStorageError>,
    ) -> Result<(), LocalStorageError> {
        let expected = self
            .manifest
            .databases
            .iter()
            .find(|db| db.role == role)
            .and_then(|db| db.tables.iter().find(|entry| entry.name == table))
            .ok_or(LocalStorageError::InvalidData)?;
        let read = self.databases[&role].stream_table(table, visitor)?;
        if &read != expected {
            return Err(LocalStorageError::InvalidData);
        }
        Ok(())
    }

    /// Use the returned manifest's portable locator. Bytes remain provisional
    /// until the stream finishes and verifies the complete digest.
    pub fn read_asset(
        &self,
        relative_path: &str,
        destination: &mut impl Write,
    ) -> Result<(), LocalStorageError> {
        let entries = if relative_path.starts_with("observation/") {
            &self.manifest.observation_assets
        } else {
            &self.manifest.control_assets.assets
        };
        let index = entries
            .binary_search_by(|entry| entry.relative_path.as_str().cmp(relative_path))
            .map_err(|_| LocalStorageError::InvalidData)?;
        self.root.recheck()?;
        assets::stream_asset(&self.root.path, &entries[index], destination)
    }

    /// Rewrap admitted live materials under the separate destination authority.
    pub fn visit_live_credentials(
        &self,
        visit: impl FnMut(&CredentialRefV1, &ProtectedSecret) -> Result<(), LocalStorageError>,
    ) -> Result<(), LocalStorageError> {
        self.credentials.visit_live_credentials(visit)
    }

    pub fn visit_active_grants(
        &self,
        visit: impl FnMut(
            &AgentAccessGrantRefV1,
            &AgentAccessGrantMaterial,
        ) -> Result<(), LocalStorageError>,
    ) -> Result<(), LocalStorageError> {
        self.credentials.visit_active_grants(visit)
    }

    /// Frozen pending journal only; not a newly authorized Operation or grant.
    pub fn pending_operation(
        &self,
        id: &hiroute_domain::OperationId,
    ) -> Result<hiroute_domain::OperationV1, LocalStorageError> {
        if !self
            .manifest
            .evidence
            .pending_operation_ids
            .iter()
            .any(|pending| pending == id.as_str())
        {
            return Err(LocalStorageError::InvalidData);
        }
        crate::control::offline_import::operation(
            self.databases[&DatabaseRole::Control].connection(),
            id,
        )
    }

    pub fn observe_pending_grant(
        &self,
        operation: &hiroute_domain::OperationId,
        mutation: &hiroute_domain::AgentAccessGrantMutationV1,
    ) -> Result<hiroute_domain::EffectReconciliation, LocalStorageError> {
        let source = self.pending_operation(operation)?;
        if !source.plan.agent_access_grants().contains(mutation) {
            return Err(LocalStorageError::InvalidData);
        }
        self.credentials.observe_pending_grant(operation, mutation)
    }
}
