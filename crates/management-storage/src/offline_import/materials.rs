//! Rewrap live material into the production PG protection format. Historical
//! encrypted effects remain in the authenticated source archive for recovery.
use super::*;
use hiroute_domain::{AgentAccessGrantRefV1, CredentialRefV1};

impl OfflineImportTarget {
    pub(super) fn map_materials(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        source: &OfflineImportSource,
    ) -> Result<(), ImportError> {
        let m = source.manifest();
        let s = self.quoted_schema();
        let workspaces = self.runtime.block_on(tx.query(
            &format!("SELECT workspace_id FROM {s}.workspace_revision_heads ORDER BY workspace_id"),
            &[],
        ))?;
        for row in workspaces {
            let workspace: String = row.get(0);
            // A new control epoch isolates imported local history from Gateway WAL.
            let epoch = CanonicalDigest::of(&("offline-import-epoch/v1", &m.source_id, &workspace))
                .map_err(|_| ImportError::Mapping)?
                .to_string();
            self.runtime.block_on(tx.execute(&format!("INSERT INTO {s}.gateway_control_epochs(workspace_id,control_epoch,recovery_ready) VALUES($1,$2,false)"),&[&workspace,&epoch]))?;
            self.runtime.block_on(tx.execute(&format!("INSERT INTO {s}.gateway_sync_workspaces(workspace_id,control_epoch,protection_key_id) VALUES($1,$2,$3)"),&[&workspace,&epoch,&self.key.identity().as_str()]))?;
            let mut hmac = Zeroizing::new([0_u8; 32]);
            getrandom::fill(hmac.as_mut()).map_err(|_| ImportError::Protection)?;
            let reference = canonical_json(&("workspace-hmac", 1_u64))?;
            self.production_material(
                tx,
                &workspace,
                "workspace-hmac",
                1,
                "hmac",
                &reference,
                CanonicalDigest::of_bytes(hmac.as_ref()).as_str(),
                None,
                hmac.as_ref(),
            )?;
        }
        let mut failure = None;
        source
            .visit_live_credentials(|reference, secret| {
                self.copy_credential(tx, source, reference, secret.expose())
                    .map_err(|e| {
                        failure = Some(e);
                        LocalStorageError::InvalidData
                    })
            })
            .map_err(|_| failure.unwrap_or(ImportError::Source))?;
        let mut failure = None;
        source
            .visit_active_grants(|reference, material| {
                self.copy_grant(tx, reference, material.expose())
                    .map_err(|e| {
                        failure = Some(e);
                        LocalStorageError::InvalidData
                    })
            })
            .map_err(|_| failure.unwrap_or(ImportError::Source))?;
        Ok(())
    }
    fn copy_credential(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        source: &OfflineImportSource,
        r: &CredentialRefV1,
        bytes: &[u8],
    ) -> Result<(), ImportError> {
        let secret = hiroute_domain::ProtectedSecret::new(bytes.to_vec())
            .map_err(|_| ImportError::Protection)?;
        let fingerprint = self
            .key
            .fingerprint(&secret)
            .map_err(|_| ImportError::Protection)?;
        let reference = canonical_json(r)?;
        for workspace in self.provider_workspaces(tx, source, r)? {
            self.production_material(
                tx,
                &workspace,
                r.credential_id(),
                r.generation(),
                "provider",
                &reference,
                fingerprint.as_str(),
                None,
                bytes,
            )?;
            self.bind_credential_fingerprint(tx, source, &workspace, r, &fingerprint)?;
        }
        Ok(())
    }
    fn copy_grant(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        r: &AgentAccessGrantRefV1,
        bytes: &[u8],
    ) -> Result<(), ImportError> {
        let workspace = r.owner_scope();
        let id = r.grant_id();
        let generation = r.generation();
        let reference = canonical_json(r)?;
        // Grant rows are preserved as grant authority, never provider credentials.
        self.production_material(
            tx,
            workspace,
            id,
            generation,
            "agent-grant",
            &reference,
            CanonicalDigest::of_bytes(bytes).as_str(),
            None,
            bytes,
        )
    }
    #[allow(clippy::too_many_arguments)]
    fn production_material(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        workspace: &str,
        id: &str,
        generation: u64,
        kind: &str,
        reference: &str,
        fingerprint: &str,
        expiry: Option<u64>,
        bytes: &[u8],
    ) -> Result<(), ImportError> {
        let aad = serde_json::to_vec(&(
            "hiroute.management-protected-material/v1",
            workspace,
            id,
            generation,
            kind,
            reference,
            fingerprint,
            expiry,
        ))
        .map_err(|_| ImportError::Protection)?;
        let (nonce, ciphertext) = self
            .key
            .seal(&aad, bytes)
            .map_err(|_| ImportError::Protection)?;
        self.runtime.block_on(tx.execute(&format!("INSERT INTO {}.gateway_protected_materials(workspace_id,material_id,generation,kind,reference_json,fingerprint,nonce,ciphertext,valid_until_ms) VALUES($1,$2,$3::text::numeric,$4,$5,$6,$7,$8,$9)",self.quoted_schema()),&[&workspace,&id,&generation.to_string(),&kind,&reference,&fingerprint,&nonce,&ciphertext,&expiry.map(i64::try_from).transpose().map_err(|_|ImportError::Mapping)?]))?;
        Ok(())
    }
}

impl OfflineImportTarget {
    pub(super) fn reconcile_agent_grants(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        source: &OfflineImportSource,
    ) -> Result<(), ImportError> {
        let mut failure = None;
        let mut count = 0_i64;
        source
            .visit_active_grants(|reference, expected| {
                let result = self
                    .runtime
                    .block_on(crate::snapshot::read_agent_grant_in(
                        tx,
                        &self.schema,
                        reference.owner_scope(),
                        &self.key,
                        reference,
                    ))
                    .map_err(|_| ImportError::Protection);
                match result {
                    Ok(actual) if actual.expose() == expected.expose() => {
                        count += 1;
                        Ok(())
                    }
                    Ok(_) => {
                        failure = Some(ImportError::Reconciliation);
                        Err(LocalStorageError::InvalidData)
                    }
                    Err(error) => {
                        failure = Some(error);
                        Err(LocalStorageError::InvalidData)
                    }
                }
            })
            .map_err(|_| failure.unwrap_or(ImportError::Source))?;
        let actual:i64=self.runtime.block_on(tx.query_one(&format!("SELECT count(*) FROM {}.gateway_protected_materials WHERE kind='agent-grant' AND NOT revoked",self.quoted_schema()),&[]))?.get(0);
        if actual != count {
            return Err(ImportError::Reconciliation);
        }
        Ok(())
    }
}
