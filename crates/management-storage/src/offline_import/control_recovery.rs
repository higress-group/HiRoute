//! Recover a source control activation whose business effect already committed.
//! Source write ownership, exact staged input and current target effects remain
//! mandatory. This does not accept a new command or an operator success flag.
use super::rows::{integer, text};
use super::*;
impl OfflineImportTarget {
    pub fn resume_original_control(
        &self,
        source: &OfflineImportSource,
        operation_ids: &[String],
    ) -> Result<(), ImportError> {
        self.resume_control_operations(source, operation_ids, false)
    }
    fn resume_control_operations(
        &self,
        source: &OfflineImportSource,
        operation_ids: &[String],
        committed_only: bool,
    ) -> Result<(), ImportError> {
        self.begin(source.manifest())?;
        let m = source.manifest();
        if self.status()?.ok_or(ImportError::Identity)?.state != "mapped"
            || operation_ids.is_empty()
            || operation_ids.len() > 200
        {
            return Err(ImportError::Mapping);
        }
        let mut db = self.runtime.block_on(self.pool.get())?;
        let tx = self.runtime.block_on(db.transaction())?;
        self.runtime
            .block_on(tx.batch_execute("SET LOCAL synchronous_commit=on"))?;
        // Current control projections must still be precisely those admitted by
        // map or an earlier authorized recovery. Do not reseal arbitrary edits.
        let s = self.quoted_schema();
        let seals=self.runtime.block_on(tx.query(&format!("SELECT target_table,projection_columns,projection_digest FROM {s}.offline_import_mapping WHERE source_id=$1 AND unit LIKE 'table:control:%'"),&[&m.source_id]))?;
        let mut operation_columns = None;
        for row in seals {
            let table: String = row.get(0);
            let columns: Vec<String> = serde_json::from_str(&row.get::<_, String>(1))
                .map_err(|_| ImportError::Reconciliation)?;
            let refs = columns.iter().map(String::as_str).collect::<Vec<_>>();
            if self.projection_digest(&tx, &table, &refs)? != row.get::<_, String>(2) {
                return Err(ImportError::Reconciliation);
            }
            if table == "operations" {
                operation_columns = Some(columns)
            }
        }
        let operation_columns = operation_columns.ok_or(ImportError::Reconciliation)?;
        let mut seen = std::collections::BTreeSet::new();
        for id in operation_ids {
            if !seen.insert(id) || !m.evidence.pending_operation_ids.contains(id) {
                return Err(ImportError::Identity);
            }
            let existing=self.runtime.block_on(tx.query_opt(&format!("SELECT 1 FROM {s}.offline_import_control_recovery WHERE source_id=$1 AND operation_id=$2"),&[&m.source_id,&id]))?;
            if existing.is_some() {
                self.verify_control_recovery(&tx, m, id)?;
                continue;
            }
            let mut original = None;
            self.table(&tx, m, DatabaseRole::Control, "operations", |row| {
                if text(&row, "operation_id")? == id {
                    if (committed_only && text(&row, "state")? != "activating")
                        || original.is_some()
                    {
                        return Err(ImportError::Mapping);
                    }
                    original = Some((
                        text(&row, "workspace_id")?.to_owned(),
                        integer(&row, "generation")?,
                    ));
                }
                Ok(())
            })?;
            let (workspace, generation) = original.ok_or(ImportError::Identity)?;
            let mut writer = false;
            self.table(&tx, m, DatabaseRole::Control, "writer_claim", |row| {
                if text(&row, "operation_id")? == id {
                    writer = true
                }
                Ok(())
            })?;
            if !writer {
                return Err(ImportError::Mapping);
            }
            let original = self.original_operation(&tx, m, id)?;
            let rollback = matches!(
                original.state,
                hiroute_domain::OperationState::RollingBack
                    | hiroute_domain::OperationState::NeedsAttention
            );
            let mut effect_revision = None;
            self.table(&tx, m, DatabaseRole::Control, "control_effects", |row| {
                if text(&row, "operation_id")? == id {
                    if text(&row, "workspace_id")? != workspace
                        || (committed_only && integer(&row, "activated")? != 1)
                        || integer(&row, "compensated")? != i64::from(rollback)
                    {
                        return Err(ImportError::Mapping);
                    }
                    let before = integer(&row, "before_revision")?;
                    let after = integer(&row, "after_revision")?;
                    if u64::try_from(before).ok() != Some(original.expected_revisions.target)
                        || before.checked_add(1) != Some(after)
                    {
                        return Err(ImportError::Reconciliation);
                    }
                    effect_revision = Some(if rollback {
                        if integer(&row, "activated")? == 1 {
                            after.checked_add(1).ok_or(ImportError::Reconciliation)?
                        } else {
                            before
                        }
                    } else {
                        after
                    });
                }
                Ok(())
            })?;
            if (committed_only || rollback) && effect_revision.is_none() {
                return Err(ImportError::Mapping);
            }
            let effect_revision = effect_revision.unwrap_or(
                original
                    .expected_revisions
                    .target
                    .checked_add(1)
                    .and_then(|value| i64::try_from(value).ok())
                    .ok_or(ImportError::Reconciliation)?,
            );
            let original_digest =
                CanonicalDigest::of(&original).map_err(|_| ImportError::Reconciliation)?;
            let recovered = if committed_only {
                self.runtime.block_on(
                    crate::repository::import_recovery::resume_committed_activation(
                        &tx,
                        &self.schema,
                        id,
                    ),
                )
            } else {
                self.runtime
                    .block_on(crate::repository::import_recovery::resume_original_control(
                        &tx,
                        &self.schema,
                        id,
                    ))
            }
            .map_err(|_| ImportError::Mapping)?;
            if recovered.before_digest != original_digest
                || recovered.workspace != workspace
                || i64::try_from(recovered.before_generation)
                    .map_err(|_| ImportError::Reconciliation)?
                    != generation
                || i64::try_from(recovered.control_revision)
                    .map_err(|_| ImportError::Reconciliation)?
                    != effect_revision
            {
                return Err(ImportError::Reconciliation);
            }
            let epoch = self.epoch(&tx, &workspace)?;
            self.runtime.block_on(tx.execute(&format!("INSERT INTO {s}.offline_import_control_recovery(source_id,operation_id,workspace_id,control_epoch,source_generation,target_generation,before_digest,after_digest,control_revision) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9)"),&[&m.source_id,&id,&workspace,&epoch,&generation,&i64::try_from(recovered.after_generation).map_err(|_|ImportError::Reconciliation)?,&recovered.before_digest.as_str(),&recovered.after_digest.as_str(),&effect_revision]))?;
            self.verify_control_recovery(&tx, m, id)?;
        }
        let _ = operation_columns;
        let seals=self.runtime.block_on(tx.query(&format!("SELECT unit,target_table,projection_columns FROM {s}.offline_import_mapping WHERE source_id=$1 AND unit LIKE 'table:control:%'"),&[&m.source_id]))?;
        for row in seals {
            let unit: String = row.get(0);
            let table: String = row.get(1);
            let columns: Vec<String> = serde_json::from_str(&row.get::<_, String>(2))
                .map_err(|_| ImportError::Reconciliation)?;
            let refs = columns.iter().map(String::as_str).collect::<Vec<_>>();
            let digest = self.projection_digest(&tx, &table, &refs)?;
            let quoted = table.replace('"', "\"\"");
            let count: i64 = self
                .runtime
                .block_on(tx.query_one(&format!("SELECT count(*) FROM {s}.\"{quoted}\""), &[]))?
                .get(0);
            self.runtime.block_on(tx.execute(&format!("UPDATE {s}.offline_import_mapping SET projection_digest=$3,mapped_count=$4 WHERE source_id=$1 AND unit=$2"),&[&m.source_id,&unit,&digest,&count]))?;
        }
        self.runtime.block_on(tx.commit())?;
        Ok(())
    }
    fn verify_control_recovery(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
        id: &str,
    ) -> Result<(), ImportError> {
        let row=self.runtime.block_on(tx.query_one(&format!("SELECT workspace_id,control_epoch,source_generation,target_generation,before_digest,after_digest,control_revision FROM {}.offline_import_control_recovery WHERE source_id=$1 AND operation_id=$2",self.quoted_schema()),&[&m.source_id,&id]))?;
        let (workspace, generation, digest, revision) = self
            .runtime
            .block_on(
                crate::repository::import_recovery::verified_completed_activation(
                    tx,
                    &self.schema,
                    id,
                ),
            )
            .map_err(|_| ImportError::Reconciliation)?;
        let source_generation: i64 = row.get(2);
        let target_generation: i64 = row.get(3);
        if row.get::<_, String>(0) != workspace
            || row.get::<_, String>(1) != self.epoch(tx, &workspace)?
            || i64::try_from(generation).map_err(|_| ImportError::Reconciliation)?
                != target_generation
            || source_generation.checked_add(1) != Some(target_generation)
            || row.get::<_, String>(5) != digest.as_str()
            || i64::try_from(revision).map_err(|_| ImportError::Reconciliation)?
                != row.get::<_, i64>(6)
        {
            return Err(ImportError::Reconciliation);
        }
        let original = self.original_operation(tx, m, id)?;
        if CanonicalDigest::of(&original)
            .map_err(|_| ImportError::Reconciliation)?
            .as_str()
            != row.get::<_, String>(4)
        {
            return Err(ImportError::Reconciliation);
        }
        let mut found = false;
        self.table(tx, m, DatabaseRole::Control, "operations", |original| {
            if text(&original, "operation_id")? == id {
                found = !matches!(text(&original, "state")?, "succeeded" | "rolled_back")
                    && integer(&original, "generation")? == source_generation
                    && text(&original, "workspace_id")? == workspace;
            }
            Ok(())
        })?;
        if !found {
            return Err(ImportError::Reconciliation);
        }
        Ok(())
    }
    pub(super) fn control_recovery_resolved(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
        id: &str,
    ) -> Result<bool, ImportError> {
        let exists=self.runtime.block_on(tx.query_opt(&format!("SELECT 1 FROM {}.offline_import_control_recovery WHERE source_id=$1 AND operation_id=$2",self.quoted_schema()),&[&m.source_id,&id]))?.is_some();
        if exists {
            self.verify_control_recovery(tx, m, id)?;
        }
        Ok(exists)
    }
}
