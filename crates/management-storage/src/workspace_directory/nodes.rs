use super::*;
use crate::node_identity::valid_node_id;
use std::collections::BTreeMap;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NodeAccess {
    pub workspace_id: String,
    pub generation: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegisteredNode {
    pub node_id: String,
    pub grant_id: String,
    pub created_at_ms: u64,
    pub revoked: bool,
}

// Finish a denied registration before releasing the connection to the pool.
// Relying on Drop can leave grant locks pending when the caller parks its runtime.
async fn deny_enrollment(
    tx: deadpool_postgres::Transaction<'_>,
) -> Result<Option<NodeAccess>, PgError> {
    tx.rollback().await.map_err(PgError::database)?;
    Ok(None)
}

impl PgPool {
    /// Consume one grant seat for a new key. Repeating the same enrollment is idempotent.
    pub async fn enroll_node(
        &self,
        token_hash: &[u8],
        key_hash: &[u8],
        node_id: &str,
        expected_workspace: Option<&str>,
    ) -> Result<Option<NodeAccess>, PgError> {
        if token_hash.len() != 32 || key_hash.len() != 32 || !valid_node_id(node_id) {
            return Ok(None);
        }
        let schema = &self.config.schema;
        let mut client = self.get().await?;
        let tx = client.transaction().await.map_err(PgError::database)?;
        // All mutations take the workspace lock before a grant or node lock, so
        // archive cannot commit while an enrollment is being admitted.
        let Some(workspace) = tx.query_opt(
            &format!("SELECT w.workspace_id FROM \"{schema}\".enterprise_workspaces w JOIN \"{schema}\".enterprise_node_join_grants g USING(workspace_id) WHERE g.token_hash=$1 AND w.status='active' FOR SHARE OF w"),
            &[&token_hash],
        ).await.map_err(PgError::database)? else { return deny_enrollment(tx).await };
        let workspace_id: String = workspace.try_get(0).map_err(|_| PgError::Schema)?;
        if expected_workspace.is_some_and(|expected| expected != workspace_id) {
            return deny_enrollment(tx).await;
        }
        let Some(grant) = tx.query_opt(
            &format!("SELECT grant_id, max_nodes, used_nodes, expires_at_ms, revoked FROM \"{schema}\".enterprise_node_join_grants WHERE token_hash=$1 AND workspace_id=$2 FOR UPDATE"),
            &[&token_hash, &workspace_id],
        ).await.map_err(PgError::database)? else { return deny_enrollment(tx).await };
        let grant_id: String = grant.try_get(0).map_err(|_| PgError::Schema)?;
        let max_nodes: i32 = grant.try_get(1).map_err(|_| PgError::Schema)?;
        let used_nodes: i32 = grant.try_get(2).map_err(|_| PgError::Schema)?;
        let expires_at_ms: i64 = grant.try_get(3).map_err(|_| PgError::Schema)?;
        let revoked: bool = grant.try_get(4).map_err(|_| PgError::Schema)?;
        tx.query_one(
            "SELECT pg_advisory_xact_lock(hashtextextended($1,0))",
            &[&format!("hiroute-node:{schema}:{node_id}")],
        )
        .await
        .map_err(PgError::database)?;
        let now: i64 = tx
            .query_one(
                "SELECT floor(extract(epoch FROM clock_timestamp())*1000)::bigint",
                &[],
            )
            .await
            .map_err(PgError::database)?
            .try_get(0)
            .map_err(|_| PgError::Schema)?;
        if revoked || expires_at_ms <= now {
            return deny_enrollment(tx).await;
        }
        if let Some(node) = tx.query_opt(
            &format!("SELECT workspace_id,grant_id,key_hash,generation,revoked FROM \"{schema}\".enterprise_gateway_nodes WHERE node_id=$1"),
            &[&node_id],
        ).await.map_err(PgError::database)? {
            let existing_workspace: String = node.try_get(0).map_err(|_| PgError::Schema)?;
            let existing_grant: String = node.try_get(1).map_err(|_| PgError::Schema)?;
            let existing_key: Vec<u8> = node.try_get(2).map_err(|_| PgError::Schema)?;
            let generation: i64 = node.try_get(3).map_err(|_| PgError::Schema)?;
            let revoked: bool = node.try_get(4).map_err(|_| PgError::Schema)?;
            if revoked || existing_workspace != workspace_id || existing_grant != grant_id || existing_key != key_hash { return deny_enrollment(tx).await }
            tx.commit().await.map_err(PgError::database)?;
            return Ok(Some(NodeAccess { workspace_id, generation: u64::try_from(generation).map_err(|_| PgError::Schema)? }));
        }
        if used_nodes >= max_nodes {
            return deny_enrollment(tx).await;
        }
        let inserted = tx.execute(
            &format!("INSERT INTO \"{schema}\".enterprise_gateway_nodes(node_id,workspace_id,grant_id,key_hash,created_at_ms) VALUES($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING"),
            &[&node_id,&workspace_id,&grant_id,&key_hash,&now],
        ).await.map_err(PgError::database)?;
        if inserted != 1 {
            return deny_enrollment(tx).await;
        }
        tx.execute(&format!("UPDATE \"{schema}\".enterprise_node_join_grants SET used_nodes=used_nodes+1 WHERE grant_id=$1"), &[&grant_id]).await.map_err(PgError::database)?;
        tx.commit().await.map_err(PgError::database)?;
        Ok(Some(NodeAccess {
            workspace_id,
            generation: 1,
        }))
    }

    /// Recheck current persisted authority on every RPC. Grant expiry only gates enrollment.
    pub async fn authorize_node(
        &self,
        node_id: &str,
        key_hash: &[u8],
    ) -> Result<Option<NodeAccess>, PgError> {
        if key_hash.len() != 32 || !valid_node_id(node_id) {
            return Ok(None);
        }
        let schema = &self.config.schema;
        let client = self.get_fast().await?;
        let Some(row) = client.query_opt(
            &format!("SELECT n.workspace_id,n.generation FROM \"{schema}\".enterprise_gateway_nodes n JOIN \"{schema}\".enterprise_workspaces w USING(workspace_id) WHERE n.node_id=$1 AND n.key_hash=$2 AND NOT n.revoked AND w.status='active'"),
            &[&node_id,&key_hash],
        ).await.map_err(PgError::database)? else { return Ok(None) };
        let generation: i64 = row.try_get(1).map_err(|_| PgError::Schema)?;
        Ok(Some(NodeAccess {
            workspace_id: row.try_get(0).map_err(|_| PgError::Schema)?,
            generation: u64::try_from(generation).map_err(|_| PgError::Schema)?,
        }))
    }
}

impl PgWorkspaceDirectory {
    pub fn revoke_node(&self, workspace: &WorkspaceId, node_id: &str) -> PortResult<()> {
        if !valid_node_id(node_id) {
            return Err(invalid("workspace_directory.node.identifier"));
        }
        let schema = self.repository.schema().to_owned();
        let ws = workspace.to_string();
        let id = node_id.to_owned();
        self.repository.run(move |pool| async move {
            let mut client = pool.get().await.map_err(|_| unavailable("workspace_directory.pg.acquire"))?;
            let tx = client.transaction().await.map_err(db_error)?;
            tx.query_opt(&format!("SELECT 1 FROM \"{schema}\".enterprise_workspaces WHERE workspace_id=$1 FOR SHARE"), &[&ws]).await.map_err(db_error)?.ok_or_else(|| not_found("workspace_directory.missing"))?;
            let updated = tx.execute(&format!("UPDATE \"{schema}\".enterprise_gateway_nodes SET revoked=true WHERE workspace_id=$1 AND node_id=$2"), &[&ws,&id]).await.map_err(db_error)?;
            if updated != 1 { return Err(not_found("workspace_directory.node.missing")) }
            tx.commit().await.map_err(db_error)
        })
    }

    pub(super) fn list_nodes(&self) -> PortResult<BTreeMap<String, Vec<RegisteredNode>>> {
        let schema = self.repository.schema().to_owned();
        self.repository.run(move |pool| async move {
            let client = pool.get().await.map_err(|_| unavailable("workspace_directory.pg.acquire"))?;
            let rows = client.query(&format!("SELECT workspace_id,node_id,grant_id,created_at_ms,revoked FROM \"{schema}\".enterprise_gateway_nodes ORDER BY workspace_id,created_at_ms,node_id"), &[]).await.map_err(db_error)?;
            let mut result: BTreeMap<String, Vec<RegisteredNode>> = BTreeMap::new();
            for row in rows {
                result.entry(row.try_get(0).map_err(db_error)?).or_default().push(RegisteredNode {node_id:row.try_get(1).map_err(db_error)?,grant_id:row.try_get(2).map_err(db_error)?,created_at_ms:to_u64(row.try_get(3).map_err(db_error)?)?,revoked:row.try_get(4).map_err(db_error)?});
            }
            Ok(result)
        })
    }
}
