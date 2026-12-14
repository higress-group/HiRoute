//! Read-only authentication of an explicitly stopped import source's private database copy.
use super::*;
use serde::Serialize;

/// Counts authenticated without publishing key bytes, ciphertext or plaintext in the manifest.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct SecretIntegrity {
    pub live_entries: u64,
    pub recovery_only_entries: u64,
    pub effect_records: u64,
    pub absence_markers: u64,
    pub grant_versions: u64,
}

pub(crate) struct OfflineSecretSource {
    store: LocalSecretStore,
}

impl OfflineSecretSource {
    pub(crate) fn observe_pending_grant(
        &self,
        operation: &OperationId,
        mutation: &hiroute_domain::AgentAccessGrantMutationV1,
    ) -> Result<hiroute_domain::EffectReconciliation, LocalStorageError> {
        hiroute_domain::SecretStorePort::observe_agent_access_grant(
            &self.store,
            operation,
            mutation,
        )
        .map_err(|_| LocalStorageError::InvalidData)
    }
    pub(crate) fn verify_pending_grants(
        &self,
        operations: &[String],
    ) -> Result<(), LocalStorageError> {
        validate_current_grants(&self.store, operations)
    }

    /// `database` must be the importer's private copy, including its matching WAL.
    /// Opening SQLite here can create SHM beside that copy. The original source stays unopened.
    /// An empty source still requires its exact original key and bound store metadata.
    pub(crate) fn open(database: &Path, master_key: &Path) -> Result<Self, LocalStorageError> {
        let keys = load_key_material(master_key)?.ok_or(LocalStorageError::Locked)?;
        let connection = Connection::open_with_flags(
            database,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        connection.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; BEGIN;")?;
        let binding = connection.query_row(
            "SELECT store_uuid,key_id,key_verifier FROM secret_store_meta WHERE singleton=1",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )?;
        if binding.0 != keys.store_uuid
            || binding.1 != keys.key_id.as_str()
            || binding.2 != keys.verifier.as_str()
        {
            return Err(LocalStorageError::Locked);
        }
        Ok(Self {
            store: LocalSecretStore {
                connection: RefCell::new(connection),
                physical_binding: crate::physical_read_stamp::DatabaseBinding::new(database)?,
                startup_lock: None,
                keys,
                #[cfg(test)]
                database_path: database.to_owned(),
                #[cfg(test)]
                master_key_path: master_key.to_owned(),
            },
        })
    }

    pub(crate) fn verify(&self) -> Result<SecretIntegrity, LocalStorageError> {
        let connection = self.store.connection.borrow();
        let invalid: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM secret_entries e
                LEFT JOIN secret_generation_heads h USING(credential_id)
                WHERE h.generation IS NULL OR h.generation!=e.generation)
             OR EXISTS(SELECT 1 FROM secret_absence_markers a
                LEFT JOIN secret_generation_heads h USING(credential_id)
                WHERE h.generation IS NULL OR h.generation!=a.generation)
             OR EXISTS(SELECT 1 FROM secret_entries e
                JOIN secret_absence_markers a USING(credential_id))",
            [],
            |row| row.get(0),
        )?;
        if invalid {
            return Err(LocalStorageError::InvalidData);
        }
        let recovery_only_entries = self.walk_credentials(|_, _| Ok(()))?;
        let mut statement = connection.prepare(
            "SELECT operation_id,credential_id FROM secret_effects ORDER BY operation_id,credential_id",
        )?;
        for row in statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })? {
            let (operation, credential) = row?;
            let mut effect = read_effect(&connection, &operation, &credential)
                .map_err(|_| LocalStorageError::InvalidData)?
                .ok_or(LocalStorageError::InvalidData)?;
            // The existing migration retains old recovery snapshots whose V1 AAD
            // predates these fields. Its placeholders are only authentication input.
            if effect.before_aad_schema.as_deref() == Some(LEGACY_AAD_SCHEMA) {
                effect
                    .before_subject
                    .get_or_insert_with(|| "legacy-locked".to_owned());
                effect
                    .before_purpose
                    .get_or_insert_with(|| "legacy-locked".to_owned());
                effect
                    .before_allowed_destinations_json
                    .get_or_insert_with(|| "[]".to_owned());
            }
            self.store
                .authenticate_before(&effect)
                .map_err(|_| LocalStorageError::Locked)?;
            // Activated legacy effects can legitimately have no staged image.
            // An unfinished effect still needs that image to resume safely.
            let staged_present = effect.staged_ciphertext.is_some()
                || effect.staged_nonce.is_some()
                || effect.staged_aad_schema.is_some()
                || effect.staged_key_version.is_some();
            if staged_present || !effect.activated || !effect.after_exists {
                self.store
                    .authenticate_staged(&effect)
                    .map_err(|_| LocalStorageError::Locked)?;
            }
        }
        validate_stable_grants(&self.store)?;
        Ok(SecretIntegrity {
            live_entries: count(&connection, "secret_entries")? - recovery_only_entries,
            recovery_only_entries,
            effect_records: count(&connection, "secret_effects")?,
            absence_markers: count(&connection, "secret_absence_markers")?,
            grant_versions: count(&connection, "agent_access_grant_versions")?,
        })
    }

    /// Material is borrowed for one authenticated callback and zeroized when that call returns.
    /// The target owner must re-encrypt under its own authority before committing imported rows.
    pub(crate) fn visit_live_credentials(
        &self,
        visit: impl FnMut(&CredentialRefV1, &ProtectedSecret) -> Result<(), LocalStorageError>,
    ) -> Result<(), LocalStorageError> {
        self.walk_credentials(visit).map(|_| ())
    }

    fn walk_credentials(
        &self,
        mut visit: impl FnMut(&CredentialRefV1, &ProtectedSecret) -> Result<(), LocalStorageError>,
    ) -> Result<u64, LocalStorageError> {
        let mut recovery_only = 0;
        let connection = self.store.connection.borrow();
        let mut statement = connection
            .prepare("SELECT credential_id FROM secret_entries ORDER BY credential_id")?;
        for credential in statement.query_map([], |row| row.get::<_, String>(0))? {
            let credential = credential?;
            let row = read_entry(&connection, &credential)
                .map_err(|_| LocalStorageError::InvalidData)?
                .ok_or(LocalStorageError::InvalidData)?;
            if read_head(&connection, &credential).map_err(|_| LocalStorageError::InvalidData)?
                != row.generation
            {
                return Err(LocalStorageError::InvalidData);
            }
            // Stable storage can retain a pre-v3 recovery image with no
            // authority to grant leases. Authenticate it without releasing it.
            if row.is_recovery_only() {
                authenticate_secret_row(&self.store.keys, &row, true)
                    .map_err(|_| LocalStorageError::Locked)?;
                recovery_only += 1;
                continue;
            }
            let reference = CredentialRefV1::new(
                row.credential_id.clone(),
                row.owner_scope.clone(),
                row.subject.clone(),
                row.purpose.clone(),
                parse_destinations(&row.allowed_destinations_json)
                    .map_err(|_| LocalStorageError::InvalidData)?,
                row.generation,
            )
            .map_err(|_| LocalStorageError::InvalidData)?;
            let secret = self
                .store
                .authenticate_row(&row)
                .map_err(|_| LocalStorageError::Locked)?;
            visit(&reference, &secret)?;
        }
        Ok(recovery_only)
    }

    /// Only active heads produce usable material. Revoked heads remain in the SQL inventory.
    pub(crate) fn visit_active_grants(
        &self,
        mut visit: impl FnMut(
            &AgentAccessGrantRefV1,
            &AgentAccessGrantMaterial,
        ) -> Result<(), LocalStorageError>,
    ) -> Result<(), LocalStorageError> {
        let connection = self.store.connection.borrow();
        let mut statement = connection.prepare(
            "SELECT owner_scope,connection_id FROM agent_access_grant_heads WHERE active_version_generation IS NOT NULL ORDER BY connection_id",
        )?;
        for row in statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })? {
            let (owner, id) = row?;
            let reference = grant::inspect(&self.store, &owner, &id)
                .map_err(|_| LocalStorageError::InvalidData)?
                .ok_or(LocalStorageError::InvalidData)?;
            let material =
                grant::resolve(&self.store, &reference).map_err(|_| LocalStorageError::Locked)?;
            visit(&reference, &material)?;
        }
        Ok(())
    }
}

fn count(connection: &Connection, table: &str) -> Result<u64, LocalStorageError> {
    Ok(
        connection.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })?,
    )
}

#[cfg(test)]
mod tests;
