//! A deliberately narrow original-journal recovery lane. Complex source-key,
//! native, grant and publication effects require their actual production owner.
use super::rows::{integer, text};
use super::*;

impl OfflineImportTarget {
    pub fn recover_terminal_tails(
        &self,
        source: &OfflineImportSource,
        operation_ids: &[String],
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
        let s = self.quoted_schema();
        let checkpoint=self.runtime.block_on(tx.query_one(&format!("SELECT projection_columns,projection_digest,mapped_count FROM {s}.offline_import_mapping WHERE source_id=$1 AND unit='table:control:operations'"),&[&m.source_id]))?;
        let columns: Vec<String> = serde_json::from_str(&checkpoint.get::<_, String>(0))
            .map_err(|_| ImportError::Reconciliation)?;
        let refs = columns.iter().map(String::as_str).collect::<Vec<_>>();
        if self.projection_digest(&tx, "operations", &refs)? != checkpoint.get::<_, String>(1) {
            return Err(ImportError::Reconciliation);
        }
        let mut seen = std::collections::BTreeSet::new();
        for id in operation_ids {
            if !seen.insert(id) || !m.evidence.pending_operation_ids.contains(id) {
                return Err(ImportError::Identity);
            }
            let mut source_generation = None;
            self.table(&tx, m, DatabaseRole::Control, "operations", |row| {
                if text(&row, "operation_id")? == id {
                    if integer(&row, "finalization_pending")? != 1
                        || !matches!(text(&row, "state")?, "succeeded" | "rolled_back")
                    {
                        return Err(ImportError::Mapping);
                    }
                    source_generation = Some(integer(&row, "generation")?);
                }
                Ok(())
            })?;
            let source_generation = source_generation.ok_or(ImportError::Identity)?;
            let mut writer = false;
            self.table(&tx, m, DatabaseRole::Control, "writer_claim", |row| {
                if text(&row, "operation_id")? == id {
                    writer = true
                }
                Ok(())
            })?;
            if writer {
                return Err(ImportError::Mapping);
            }
            let (workspace, digest, generation) = self
                .runtime
                .block_on(crate::repository::recover_imported_terminal_tail(
                    &tx,
                    &self.schema,
                    id,
                ))
                .map_err(|_| ImportError::Mapping)?;
            if i64::try_from(generation).map_err(|_| ImportError::Mapping)? != source_generation {
                return Err(ImportError::Reconciliation);
            }
            let epoch = self.epoch(&tx, &workspace)?;
            self.runtime.block_on(tx.execute(&format!("INSERT INTO {s}.offline_import_terminal_recovery(source_id,operation_id,workspace_id,control_epoch,generation,journal_digest) VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT(source_id,operation_id) DO NOTHING"),&[&m.source_id,&id,&workspace,&epoch,&source_generation,&digest]))?;
            self.verify_terminal_tail(&tx, m, id)?;
        }
        let digest = self.projection_digest(&tx, "operations", &refs)?;
        self.runtime.block_on(tx.execute(&format!("UPDATE {s}.offline_import_mapping SET projection_digest=$2 WHERE source_id=$1 AND unit='table:control:operations'"),&[&m.source_id,&digest]))?;
        self.runtime.block_on(tx.commit())?;
        Ok(())
    }
    fn verify_terminal_tail(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
        id: &str,
    ) -> Result<(), ImportError> {
        let row=self.runtime.block_on(tx.query_one(&format!("SELECT workspace_id,control_epoch,generation,journal_digest FROM {}.offline_import_terminal_recovery WHERE source_id=$1 AND operation_id=$2",self.quoted_schema()),&[&m.source_id,&id]))?;
        let (workspace, digest, generation) = self
            .runtime
            .block_on(crate::repository::imported_terminal_tail_identity(
                tx,
                &self.schema,
                id,
            ))
            .map_err(|_| ImportError::Reconciliation)?;
        let finalized: bool = self
            .runtime
            .block_on(tx.query_one(
                &format!(
                    "SELECT NOT finalization_pending FROM {}.operations WHERE operation_id=$1",
                    self.quoted_schema()
                ),
                &[&id],
            ))?
            .get(0);
        if !finalized
            || row.get::<_, String>(0) != workspace
            || row.get::<_, String>(1) != self.epoch(tx, &workspace)?
            || row.get::<_, i64>(2)
                != i64::try_from(generation).map_err(|_| ImportError::Reconciliation)?
            || row.get::<_, String>(3) != digest
        {
            return Err(ImportError::Reconciliation);
        }
        Ok(())
    }
    pub(super) fn pending_operations_unresolved(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
    ) -> Result<bool, ImportError> {
        let mut unresolved = false;
        for id in &m.evidence.pending_operation_ids {
            let receipt=self.runtime.block_on(tx.query_opt(&format!("SELECT 1 FROM {}.offline_import_terminal_recovery WHERE source_id=$1 AND operation_id=$2",self.quoted_schema()),&[&m.source_id,&id]))?;
            if receipt.is_some() {
                self.verify_terminal_tail(tx, m, id)?;
            } else if !self.control_recovery_resolved(tx, m, id)? {
                unresolved = true;
            }
        }
        Ok(unresolved)
    }
}
