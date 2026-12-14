//! Preserve the source configuration's keyed fingerprint without retaining its
//! signing key. The migration owner witnesses both authenticated source material
//! and independent destination protection in the same import transaction.
use super::rows::{integer, text};
use super::*;
use hiroute_domain::CredentialRefV1;

impl OfflineImportTarget {
    pub(super) fn source_credential_fingerprint(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
        reference: &CredentialRefV1,
    ) -> Result<String, ImportError> {
        let mut found = None;
        self.table(tx, m, DatabaseRole::Secrets, "secret_entries", |row| {
            if text(&row, "credential_id")? == reference.credential_id() {
                if found.is_some()
                    || integer(&row, "generation")?
                        != i64::try_from(reference.generation())
                            .map_err(|_| ImportError::Mapping)?
                    || text(&row, "owner_scope")? != reference.owner_scope()
                    || text(&row, "subject")? != reference.subject()
                    || text(&row, "purpose")? != reference.purpose()
                {
                    return Err(ImportError::Reconciliation);
                }
                let destinations: std::collections::BTreeSet<String> =
                    serde_json::from_str(text(&row, "allowed_destinations_json")?)
                        .map_err(|_| ImportError::Mapping)?;
                if &destinations != reference.allowed_destinations() {
                    return Err(ImportError::Reconciliation);
                }
                let fingerprint = CanonicalDigest::parse(text(&row, "fingerprint")?)
                    .map_err(|_| ImportError::Mapping)?;
                found = Some(fingerprint.to_string());
            }
            Ok(())
        })?;
        found.ok_or(ImportError::Reconciliation)
    }
    pub(super) fn bind_credential_fingerprint(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        source: &OfflineImportSource,
        workspace: &str,
        reference: &CredentialRefV1,
        target_fingerprint: &CanonicalDigest,
    ) -> Result<(), ImportError> {
        let m = source.manifest();
        let original = self.source_credential_fingerprint(tx, m, reference)?;
        let epoch = self.epoch(tx, workspace)?;
        let reference_json = canonical_json(reference)?;
        self.runtime.block_on(tx.execute(&format!("INSERT INTO {}.offline_import_credential_binding(source_id,workspace_id,control_epoch,credential_id,generation,reference_json,source_fingerprint,target_fingerprint) VALUES($1,$2,$3,$4,$5::text::numeric,$6,$7,$8)",self.quoted_schema()),&[&m.source_id,&workspace,&epoch,&reference.credential_id(),&reference.generation().to_string(),&reference_json,&original,&target_fingerprint.as_str()]))?;
        Ok(())
    }
    pub(super) fn reconcile_credential_binding(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        source: &OfflineImportSource,
        workspace: &str,
        reference: &CredentialRefV1,
        target_fingerprint: &CanonicalDigest,
    ) -> Result<(), ImportError> {
        let original = self.source_credential_fingerprint(tx, source.manifest(), reference)?;
        let epoch = self.epoch(tx, workspace)?;
        let row=self.runtime.block_on(tx.query_one(&format!("SELECT source_id,control_epoch,reference_json,source_fingerprint,target_fingerprint FROM {}.offline_import_credential_binding WHERE workspace_id=$1 AND credential_id=$2 AND generation=$3::text::numeric",self.quoted_schema()),&[&workspace,&reference.credential_id(),&reference.generation().to_string()]))?;
        if row.get::<_, String>(0) != source.manifest().source_id
            || row.get::<_, String>(1) != epoch
            || row.get::<_, String>(2) != canonical_json(reference)?
            || row.get::<_, String>(3) != original
            || row.get::<_, String>(4) != target_fingerprint.as_str()
        {
            return Err(ImportError::Reconciliation);
        }
        Ok(())
    }
}
