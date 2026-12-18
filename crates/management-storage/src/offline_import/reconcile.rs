//! Cutover is a business reconciliation, separate from successful staging.
use super::rows::{integer, text};
use super::*;
use hiroute_domain::{PlanHeadV1, PlanVersionV1};
use sha2::{Digest, Sha256};

#[derive(Debug, Serialize)]
pub struct Reconciliation {
    pub source_id: String,
    pub ready: bool,
    pub blockers: Vec<String>,
}
impl OfflineImportTarget {
    /// Returns precise retained-state blockers. No caller-supplied success flags
    /// or external-binding claims can substitute for a production-owned mapping.
    pub fn reconcile(
        &self,
        source: &OfflineImportSource,
        enable: bool,
    ) -> Result<Reconciliation, ImportError> {
        self.begin(source.manifest())?;
        let m = source.manifest();
        let s = self.quoted_schema();
        let mut db = self.runtime.block_on(self.pool.get())?;
        let tx = self.runtime.block_on(db.transaction())?;
        self.runtime
            .block_on(tx.batch_execute("SET LOCAL synchronous_commit=on"))?;
        let mut blockers = Vec::new();
        if self.status()?.ok_or(ImportError::Identity)?.state == "staging" {
            return Err(ImportError::Reconciliation);
        }
        // Authenticate every retained row, even those not used by a live projection.
        for db in &m.databases {
            for table in &db.tables {
                let unit = table_unit(db.role, &table.name);
                for ordinal in 0..table.row_count {
                    drop(self.read_item(
                        &tx,
                        &m.source_id,
                        &unit,
                        i64::try_from(ordinal).map_err(|_| ImportError::Reconciliation)?,
                    )?);
                }
            }
        }
        for asset in m.observation_assets.iter().chain(&m.control_assets.assets) {
            if asset.availability == AssetAvailability::Present {
                drop(self.asset_bytes(&tx, m, &asset.relative_path)?);
            }
        }
        let content_done=self.runtime.block_on(tx.query_opt(&format!("SELECT 1 FROM {s}.offline_import_mapping WHERE source_id=$1 AND unit='projection:content'"),&[&m.source_id]))?.is_some();
        if !content_done {
            blockers.push("content_projection_incomplete".into());
        }
        let mappings=self.runtime.block_on(tx.query(&format!("SELECT target_table,mapped_count,projection_columns,projection_digest FROM {s}.offline_import_mapping WHERE source_id=$1 AND projection_digest IS NOT NULL"),&[&m.source_id]))?;
        for row in mappings {
            let table: String = row.get(0);
            let columns: Vec<String> = serde_json::from_str(&row.get::<_, String>(2))
                .map_err(|_| ImportError::Reconciliation)?;
            let refs = columns.iter().map(String::as_str).collect::<Vec<_>>();
            if self.projection_digest(&tx, &table, &refs)? != row.get::<_, String>(3) {
                return Err(ImportError::Reconciliation);
            }
            // Identifiers stored here were produced by the fixed mapping, but
            // still quote defensively before interpolating a durable field.
            let table = format!("\"{}\"", table.replace('"', "\"\""));
            let actual: i64 = self
                .runtime
                .block_on(tx.query_one(&format!("SELECT count(*) FROM {s}.{table}"), &[]))?
                .get(0);
            if actual != row.get::<_, i64>(1) {
                return Err(ImportError::Reconciliation);
            }
        }
        self.runtime
            .block_on(crate::repository::validate_imported_operations(
                &tx,
                &self.schema,
            ))?;
        self.reconcile_policies(&tx, m)?;
        self.reconcile_publications(&tx, m)?;
        self.reconcile_credentials(&tx, source)?;
        self.reconcile_agent_grants(&tx, source)?;
        self.reconcile_deletions(&tx, m)?;
        self.reconcile_managed_text(&tx, m)?;
        if !self.reconcile_pending_valuations(&tx, m)? {
            blockers.push("pending_valuation_projection_incomplete".into());
        }
        self.native_bindings_verified(&tx, m)?;
        if !self.reconcile_legacy_rollups(&tx, m)? {
            blockers.push("legacy_rollup_mapping_incomplete".into());
        }
        // These source owners have no safe automatic equivalent in the existing
        // PG deployment. Their authentic archive is necessary but insufficient
        // for serving; never discard their obligations to get a green gate.
        if self.pending_operations_unresolved(&tx, m)? {
            blockers.push("pending_operation_recovery".into());
        }
        if self.unpublished_grants_unresolved(&tx, source)? {
            blockers.push("unpublished_grant_recovery".into());
        }
        if !m.evidence.external_credential_refs.is_empty() {
            blockers.push("external_credential_resolution".into());
        }
        if m.control_assets.native_rebind_required {
            blockers.push("native_target_rebinding".into());
        }
        let delete_jobs = m
            .databases
            .iter()
            .find(|db| db.role == DatabaseRole::Observation)
            .and_then(|db| {
                db.tables
                    .iter()
                    .find(|t| t.name == "observation_delete_jobs_v2")
            })
            .is_some_and(|t| t.row_count > 0);
        if delete_jobs {
            let scopes: i64 = self
                .runtime
                .block_on(tx.query_one(
                    &format!("SELECT count(*) FROM {s}.gateway_sync_workspaces"),
                    &[],
                ))?
                .get(0);
            if scopes != 1 {
                blockers.push("legacy_delete_receipt_scope_ambiguous".into());
            }
        }
        let unbound_native:bool=self.runtime.block_on(tx.query_one(&format!("SELECT EXISTS(SELECT 1 FROM {s}.compute_sources c WHERE c.source_json::jsonb->>'origin'='native_api' AND NOT EXISTS(SELECT 1 FROM {s}.compute_management_sources s WHERE s.workspace_id=c.workspace_id AND s.source_id=c.source_id) AND NOT EXISTS(SELECT 1 FROM {s}.gateway_native_routes n WHERE n.workspace_id=c.workspace_id AND n.source_id=c.source_id AND n.lineage_digest=c.source_json::jsonb->>'identity_digest'))"),&[]))?.get(0);
        if unbound_native {
            blockers.push("typed_native_route_rebinding".into());
        }
        for asset in m.observation_assets.iter().chain(&m.control_assets.assets) {
            if asset.availability == AssetAvailability::PendingWrite
                && !self.managed_pending_asset_retained(&tx, m, &asset.relative_path)?
            {
                blockers.push("pending_asset_recovery".into());
                break;
            }
        }
        if !self.budget_openings_verified(&tx, m)? {
            blockers.push("execution_budget_opening_not_provisioned".into());
        }
        self.reconcile_capacity_pending(&tx, m)?;
        // PG object GC is separate from the original native-root obligation.
        // Exact ACK identifies a job, but only the Local native-root consumer
        // currently proves ownership/ended uses/coverage and Removed. Enterprise
        // retention has no equivalent Runtime authority; missing roots are not
        // proof of NoNative and cannot authorize clearing this flag.
        let native_cleanup:bool=self.runtime.block_on(tx.query_one("SELECT EXISTS(SELECT 1 FROM observation_managed_text_delete_job WHERE native_gc_pending)",&[]))?.get(0);
        if native_cleanup {
            blockers.push("managed_text_native_cleanup_pending".into());
        }
        // A pending native/delegation task must never become an executable
        // target task solely because its source rows were staged.
        // Worker task/run records belong to Runtime, not Control. Enterprise
        // currently has no authorized task-history reader; terminal records
        // cannot be declared served merely because their archive was copied.
        for (role, name, blocker) in [
            (
                DatabaseRole::Runtime,
                "delegation_tasks",
                "unmapped_runtime:delegation_tasks",
            ),
            (
                DatabaseRole::Runtime,
                "delegation_runs",
                "unmapped_runtime:delegation_runs",
            ),
            (
                DatabaseRole::Control,
                "agent_locator_pending",
                "unmapped_control:agent_locator_pending",
            ),
        ] {
            if m.databases
                .iter()
                .find(|db| db.role == role)
                .and_then(|db| db.tables.iter().find(|t| t.name == name))
                .is_some_and(|t| t.row_count > 0)
            {
                blockers.push(blocker.into());
            }
        }
        if self.status()?.ok_or(ImportError::Identity)?.state != "mapped"
            && self.status()?.ok_or(ImportError::Identity)?.state != "ready"
        {
            blockers.push("production_mapping_incomplete".into());
        }
        let ready = blockers.is_empty();
        if enable && ready {
            self.runtime.block_on(tx.execute(&format!("UPDATE {s}.gateway_control_epochs SET recovery_ready=true WHERE (workspace_id,control_epoch) IN (SELECT workspace_id,control_epoch FROM {s}.gateway_sync_workspaces)"),&[]))?;
            self.runtime.block_on(tx.execute(&format!("UPDATE {s}.offline_import_job SET state='ready' WHERE singleton AND state='mapped'"),&[]))?;
        }
        self.runtime.block_on(tx.commit())?;
        Ok(Reconciliation {
            source_id: m.source_id.clone(),
            ready,
            blockers,
        })
    }
    fn reconcile_policies(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
    ) -> Result<(), ImportError> {
        let s = self.quoted_schema();
        let versions=self.runtime.block_on(tx.query(&format!("SELECT version_json FROM {s}.plan_versions ORDER BY workspace_id,plan_id,content_revision"),&[]))?;
        let mut hash = Sha256::new();
        hash.update(b"hiroute.offline-policy-identities/v1\0");
        for row in &versions {
            let version: PlanVersionV1 = serde_json::from_str(&row.get::<_, String>(0))
                .map_err(|_| ImportError::Reconciliation)?;
            version
                .validate()
                .map_err(|_| ImportError::Reconciliation)?;
            hash.update(
                CanonicalDigest::of(&version.reference)
                    .map_err(|_| ImportError::Reconciliation)?
                    .as_str()
                    .as_bytes(),
            );
        }
        let heads = self
            .runtime
            .block_on(tx.query(
                &format!("SELECT head_json FROM {s}.plan_heads ORDER BY workspace_id,plan_id"),
                &[],
            ))?
            .iter()
            .map(|row| {
                serde_json::from_str::<PlanHeadV1>(&row.get::<_, String>(0))
                    .map_err(|_| ImportError::Reconciliation)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let digest = CanonicalDigest::of(&(
            "hiroute.offline-policy-summary/v1",
            format!("sha256:{:x}", hash.finalize()),
            versions.len() as u64,
            &heads,
        ))
        .map_err(|_| ImportError::Reconciliation)?;
        if digest.as_str() != m.evidence.policy_summary_digest {
            return Err(ImportError::Reconciliation);
        }
        Ok(())
    }
    fn reconcile_publications(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
    ) -> Result<(), ImportError> {
        let s = self.quoted_schema();
        self.table(tx,m,DatabaseRole::Control,"gateway_publications",|row|{
            let workspace=text(&row,"workspace_id")?;let revision=integer(&row,"publication_revision")?;
            let stored=self.runtime.block_on(tx.query_one(&format!("SELECT digest,publication_bytes FROM {s}.gateway_publications WHERE workspace_id=$1 AND publication_revision=$2::text::numeric"),&[&workspace,&revision.to_string()]))?;
            let digest=hiroute_domain::CanonicalDigest::parse(stored.get::<_,String>(0)).map_err(|_|ImportError::Reconciliation)?;
            let bytes:Vec<u8>=stored.get(1);
            hiroute_domain::PublicationRecordV1::decode_verified(&hiroute_domain::WorkspaceId::parse(workspace).map_err(|_|ImportError::Reconciliation)?,hiroute_domain::GatewayPublicationRevision::new(u64::try_from(revision).map_err(|_|ImportError::Reconciliation)?).map_err(|_|ImportError::Reconciliation)?,&digest,&bytes).map_err(|_|ImportError::Reconciliation)?;
            if digest.as_str()!=text(&row,"digest")?||format!("\\x{}",bytes.iter().map(|b|format!("{b:02x}")).collect::<String>())!=text(&row,"publication_bytes")? {return Err(ImportError::Reconciliation)}
            Ok(())
        })?;
        for head in &m.evidence.publication_heads {
            let row=self.runtime.block_on(tx.query_one(&format!("SELECT active_revision::text,lkg_revision::text FROM {s}.publication_heads WHERE workspace_id=$1"),&[&head.workspace_id]))?;
            if row.get::<_, Option<String>>(0) != head.active_revision.map(|v| v.to_string())
                || row.get::<_, Option<String>>(1) != head.lkg_revision.map(|v| v.to_string())
            {
                return Err(ImportError::Reconciliation);
            }
        }
        Ok(())
    }
    pub(super) fn reconcile_credentials(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        source: &OfflineImportSource,
    ) -> Result<(), ImportError> {
        let mut failure = None;
        let mut expected = 0_i64;
        source.visit_live_credentials(|r,secret|{
            let result=(||{
                for workspace in self.provider_workspaces(tx,source,r)? {
                let row=self.runtime.block_on(tx.query_one(&format!("SELECT reference_json,fingerprint,nonce,ciphertext FROM {}.gateway_protected_materials WHERE workspace_id=$1 AND kind='provider' AND material_id=$2 AND generation=$3::text::numeric AND NOT revoked",self.quoted_schema()),&[&workspace,&r.credential_id(),&r.generation().to_string()]))?;
                let reference:String=row.get(0);let fingerprint:String=row.get(1);
                if reference!=canonical_json(r)? {return Err(ImportError::Reconciliation)}
                let aad=serde_json::to_vec(&("hiroute.management-protected-material/v1",&workspace,r.credential_id(),r.generation(),"provider",&reference,&fingerprint,Option::<u64>::None)).map_err(|_|ImportError::Protection)?;
                let stored=self.key.open(&aad,&row.get::<_,Vec<u8>>(2),&row.get::<_,Vec<u8>>(3)).map_err(|_|ImportError::Protection)?;
                if stored.expose()!=secret.expose()||self.key.fingerprint(&stored).map_err(|_|ImportError::Protection)?.as_str()!=fingerprint{return Err(ImportError::Reconciliation)}
                self.reconcile_credential_binding(tx,source,&workspace,r,&self.key.fingerprint(&stored).map_err(|_|ImportError::Protection)?)?;
                expected=expected.checked_add(1).ok_or(ImportError::Reconciliation)?;
                }
                Ok(())
            })();
            result.map_err(|e|{failure=Some(e);LocalStorageError::InvalidData})
        }).map_err(|_|failure.unwrap_or(ImportError::Source))?;
        let row = self.runtime.block_on(tx.query_one(&format!("SELECT (SELECT count(*) FROM {s}.gateway_protected_materials WHERE kind='provider'),(SELECT count(*) FROM {s}.offline_import_credential_binding)",s=self.quoted_schema()),&[]))?;
        if row.get::<_, i64>(0) != expected || row.get::<_, i64>(1) != expected {
            return Err(ImportError::Reconciliation);
        }
        Ok(())
    }
    fn reconcile_deletions(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
    ) -> Result<(), ImportError> {
        self.table(tx,m,DatabaseRole::Observation,"observation_tombstones",|row|{
            let workspace=text(&row,"workspace_id")?;let epoch=self.epoch(tx,workspace)?;
            let present:bool=self.runtime.block_on(tx.query_one("SELECT EXISTS(SELECT 1 FROM observation_query_session_tombstone WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3 AND deleted_at_ms>=$4)",&[&workspace,&epoch,&text(&row,"session_id")?,&integer(&row,"deleted_at_ms")?]))?.get(0);
            if !present{return Err(ImportError::Reconciliation)}Ok(())
        })?;
        Ok(())
    }
}
