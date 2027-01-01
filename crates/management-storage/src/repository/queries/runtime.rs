//! Workspace-scoped inputs for the existing management compiler.
use super::*;
use std::collections::BTreeMap;

impl PgControlRepository {
    pub fn desired_state(&self, workspace: &WorkspaceId) -> PortResult<Option<serde_json::Value>> {
        self.check_workspace(workspace)?;
        let schema = self.schema().to_owned();
        let workspace = workspace.clone();
        self.run(move |pool| async move {
            let client = pool.get().await.map_err(|_| unavailable("control.pg.acquire"))?;
            let query = format!("SELECT desired_json, desired_digest FROM \"{schema}\".workspace_state WHERE workspace_id = $1");
            client.query_opt(&query, &[&workspace.as_str()]).await.map_err(database)?
                .map(|row| checked(&row, 0)).transpose()
        })
    }

    pub fn compute_projection_rows(
        &self,
    ) -> PortResult<Vec<(ComputeSourceV1, SourceBindingV1, ComputeInventorySnapshotV1)>> {
        let schema = self.schema().to_owned();
        let workspace = self.workspace().clone();
        self.run(move |pool| async move {
            let client = pool
                .get()
                .await
                .map_err(|_| unavailable("compute.pg.acquire"))?;
            let query = format!(
                r#"
                SELECT s.source_json, s.source_digest, b.binding_json, b.binding_digest,
                       i.inventory_json, i.inventory_digest, s.source_id, b.binding_id
                  FROM "{schema}".compute_sources s
                  JOIN "{schema}".source_bindings b USING (workspace_id, source_id)
                  JOIN "{schema}".source_inventory_snapshots i USING (workspace_id, source_id)
                 WHERE s.workspace_id = $1 ORDER BY b.binding_id"#
            );
            let rows = client
                .query(&query, &[&workspace.as_str()])
                .await
                .map_err(database)?;
            rows.iter().map(projection_row).collect()
        })
    }

    pub fn credential_pool(&self, id: &str) -> PortResult<Option<CredentialPoolV1>> {
        self.credential_pools(&[id.to_owned()])?
            .remove(id)
            .transpose()
    }

    /// Read only the referenced pools, preserving the repository's workspace boundary.
    /// Record errors stay with their pool so callers that skip stale projections
    /// retain the same validation behavior as individual pool reads.
    pub fn credential_pools(
        &self,
        ids: &[String],
    ) -> PortResult<BTreeMap<String, PortResult<CredentialPoolV1>>> {
        if ids.is_empty() {
            return Ok(BTreeMap::new());
        }
        let schema = self.schema().to_owned();
        let workspace = self.workspace().clone();
        let ids = ids.to_vec();
        self.run(move |pool| async move {
            let client = pool.get().await.map_err(|_| unavailable("compute.pg.acquire"))?;
            let query = format!("SELECT pool_json, pool_digest, source_id, pool_id FROM \"{schema}\".credential_pools WHERE workspace_id = $1 AND pool_id = ANY($2::text[]) ORDER BY pool_id");
            let rows = client.query(&query, &[&workspace.as_str(), &ids]).await.map_err(database)?;
            rows.iter().map(|row| {
                Ok((field(row, 3)?, credential_pool_row(row)))
            }).collect()
        })
    }
}

fn credential_pool_row(row: &tokio_postgres::Row) -> PortResult<CredentialPoolV1> {
    let value: CredentialPoolV1 = checked(row, 0)?;
    value.validate().map_err(|_| corrupt("compute.pg.pool"))?;
    if value.pool_id != field::<String>(row, 3)? || value.source_id != field::<String>(row, 2)? {
        return Err(corrupt("compute.pg.pool_identity"));
    }
    Ok(value)
}

fn projection_row(
    row: &tokio_postgres::Row,
) -> PortResult<(ComputeSourceV1, SourceBindingV1, ComputeInventorySnapshotV1)> {
    let source: ComputeSourceV1 = checked(row, 0)?;
    let binding: SourceBindingV1 = checked(row, 2)?;
    let inventory: ComputeInventorySnapshotV1 = checked(row, 4)?;
    source
        .validate_shape()
        .map_err(|_| corrupt("compute.pg.source"))?;
    binding
        .validate_shape()
        .map_err(|_| corrupt("compute.pg.binding"))?;
    inventory
        .validate()
        .map_err(|_| corrupt("compute.pg.inventory"))?;
    if source.source_id != field::<String>(row, 6)?
        || binding.binding_id != field::<String>(row, 7)?
        || binding.source_id != source.source_id
        || binding.source_revision != source.revision
        || binding.source_identity_digest != source.identity_digest
        || inventory.source_id != source.source_id
        || inventory.endpoint_profile_id != source.identity.endpoint_profile_id
    {
        return Err(corrupt("compute.pg.projection_identity"));
    }
    Ok((source, binding, inventory))
}

fn checked<T: serde::de::DeserializeOwned + serde::Serialize>(
    row: &tokio_postgres::Row,
    index: usize,
) -> PortResult<T> {
    let value: T = decode(&field::<String>(row, index)?)?;
    let digest = CanonicalDigest::of(&value).map_err(|_| corrupt("control.pg.record_digest"))?;
    if digest.as_str() != field::<String>(row, index + 1)? {
        return Err(corrupt("control.pg.record_digest"));
    }
    Ok(value)
}
