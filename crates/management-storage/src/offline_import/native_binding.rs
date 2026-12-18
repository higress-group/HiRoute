//! Explicit trusted target policy, admitted by the existing production Native
//! source binding transaction. No receipt or operator Boolean grants execution.
use super::*;
use hiroute_domain::{
    CanonicalDigest, NativeNetworkPolicyV1, NativeSourceNetworkRecordV1, WorkspaceId,
};
use serde::Deserialize;

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeImportBinding {
    pub workspace: WorkspaceId,
    pub expected_source_digest: CanonicalDigest,
    pub route: NativeSourceNetworkRecordV1,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeImportBindings {
    pub schema: String,
    pub source_id: String,
    pub routes: Vec<NativeImportBinding>,
}
impl OfflineImportTarget {
    /// Input comes from an explicit private operator file; PG migration identity
    /// and the physical T16 lock are required. Inherit has no portable target
    /// environment proof and is rejected. CPA/native file bindings are separate.
    pub fn bind_native_routes(
        &self,
        source: &OfflineImportSource,
        bindings: &NativeImportBindings,
    ) -> Result<(), ImportError> {
        self.begin(source.manifest())?;
        let m = source.manifest();
        if bindings.schema != "hiroute.offline-native-bindings/v1"
            || bindings.source_id != m.source_id
            || bindings.routes.is_empty()
            || bindings.routes.len() > 4096
            || self.status()?.ok_or(ImportError::Identity)?.state != "mapped"
        {
            return Err(ImportError::Identity);
        }
        let mut seen = std::collections::BTreeSet::new();
        let mut db = self.runtime.block_on(self.pool.get())?;
        let tx = self.runtime.block_on(db.transaction())?;
        self.runtime
            .block_on(tx.batch_execute("SET LOCAL synchronous_commit=on"))?;
        let s = self.quoted_schema();
        for binding in &bindings.routes {
            if matches!(&binding.route.policy, NativeNetworkPolicyV1::Inherit)
                || binding.route.network_revision != 1
                || !seen.insert((binding.workspace.clone(), binding.route.source_id.clone()))
            {
                return Err(ImportError::Mapping);
            }
            let row=self.runtime.block_on(tx.query_one(&format!("SELECT source_digest,source_json FROM {s}.compute_sources WHERE workspace_id=$1 AND source_id=$2"),&[&binding.workspace.as_str(),&binding.route.source_id]))?;
            let typed: hiroute_domain::ComputeSourceV1 =
                serde_json::from_str(&row.get::<_, String>(1)).map_err(|_| ImportError::Mapping)?;
            if row.get::<_, String>(0) != binding.expected_source_digest.as_str()
                || CanonicalDigest::of(&typed).map_err(|_| ImportError::Mapping)?
                    != binding.expected_source_digest
            {
                return Err(ImportError::Reconciliation);
            }
            self.runtime
                .block_on(crate::snapshot::put_native_route_in(
                    &tx,
                    &self.schema,
                    binding.workspace.as_str(),
                    &self.key,
                    &binding.route,
                    None,
                ))
                .map_err(|_| ImportError::Mapping)?;
            // Read through the production row/digest contract before the source
            // identity's binding receipt can be committed.
            let digest = CanonicalDigest::of(&binding.route).map_err(|_| ImportError::Mapping)?;
            let epoch = self.epoch(&tx, binding.workspace.as_str())?;
            self.runtime.block_on(tx.execute(&format!("INSERT INTO {s}.offline_import_native_binding(source_id,workspace_id,control_epoch,source_key,source_digest,route_digest) VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT(source_id,workspace_id,source_key) DO NOTHING"),&[&m.source_id,&binding.workspace.as_str(),&epoch,&binding.route.source_id,&binding.expected_source_digest.as_str(),&digest.as_str()]))?;
            self.verify_native_binding(
                &tx,
                m,
                binding.workspace.as_str(),
                &binding.route.source_id,
            )?;
        }
        self.runtime.block_on(tx.commit())?;
        Ok(())
    }
    pub(super) fn verify_native_binding(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
        workspace: &str,
        source: &str,
    ) -> Result<(), ImportError> {
        let s = self.quoted_schema();
        let epoch = self.epoch(tx, workspace)?;
        let row=self.runtime.block_on(tx.query_one(&format!("SELECT b.control_epoch,b.source_digest,b.route_digest,c.source_digest,n.record_json,n.record_digest FROM {s}.offline_import_native_binding b JOIN {s}.compute_sources c ON c.workspace_id=b.workspace_id AND c.source_id=b.source_key JOIN {s}.gateway_native_routes n ON n.workspace_id=c.workspace_id AND n.source_id=c.source_id AND n.lineage_digest=c.source_json::jsonb->>'identity_digest' AND n.network_revision=1 WHERE b.source_id=$1 AND b.workspace_id=$2 AND b.source_key=$3"),&[&m.source_id,&workspace,&source]))?;
        let route: NativeSourceNetworkRecordV1 = serde_json::from_str(&row.get::<_, String>(4))
            .map_err(|_| ImportError::Reconciliation)?;
        route.validate().map_err(|_| ImportError::Reconciliation)?;
        let digest = CanonicalDigest::of(&route).map_err(|_| ImportError::Reconciliation)?;
        if row.get::<_, String>(0) != epoch
            || row.get::<_, String>(1) != row.get::<_, String>(3)
            || row.get::<_, String>(2) != digest.as_str()
            || row.get::<_, String>(5) != digest.as_str()
            || route.source_id != source
            || matches!(route.policy, NativeNetworkPolicyV1::Inherit)
        {
            return Err(ImportError::Reconciliation);
        }
        Ok(())
    }
    pub(super) fn native_bindings_verified(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
    ) -> Result<(), ImportError> {
        let rows=self.runtime.block_on(tx.query(&format!("SELECT workspace_id,source_key FROM {}.offline_import_native_binding WHERE source_id=$1 ORDER BY workspace_id,source_key",self.quoted_schema()),&[&m.source_id]))?;
        for row in rows {
            self.verify_native_binding(tx, m, row.get::<_, &str>(0), row.get::<_, &str>(1))?;
        }
        Ok(())
    }
}
