use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JoinGrant {
    pub grant_id: String,
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
    pub max_nodes: u32,
    pub used_nodes: u32,
    pub revoked: bool,
}

fn grant_row(row: &Row) -> PortResult<JoinGrant> {
    Ok(JoinGrant {
        grant_id: row.try_get(0).map_err(db_error)?,
        created_at_ms: to_u64(row.try_get(1).map_err(db_error)?)?,
        expires_at_ms: to_u64(row.try_get(2).map_err(db_error)?)?,
        max_nodes: u32::try_from(row.try_get::<_, i32>(3).map_err(db_error)?)
            .map_err(|_| corrupt("workspace_directory.grant.capacity"))?,
        used_nodes: u32::try_from(row.try_get::<_, i32>(4).map_err(db_error)?)
            .map_err(|_| corrupt("workspace_directory.grant.used"))?,
        revoked: row.try_get(5).map_err(db_error)?,
    })
}

impl PgWorkspaceDirectory {
    /// Return the join secret once. Only its SHA-256 digest is persisted.
    pub fn create_join_token(
        &self,
        workspace: &WorkspaceId,
        ttl_seconds: u32,
        max_nodes: u32,
    ) -> PortResult<(JoinGrant, String)> {
        if !(60..=86400).contains(&ttl_seconds) || !(1..=1000).contains(&max_nodes) {
            return Err(invalid("workspace_directory.grant.limits"));
        }
        let mut entropy = zeroize::Zeroizing::new([0; 48]);
        getrandom::fill(entropy.as_mut())
            .map_err(|_| unavailable("workspace_directory.grant.entropy"))?;
        let token = zeroize::Zeroizing::new(URL_SAFE_NO_PAD.encode(&entropy[..32]));
        let grant_id = URL_SAFE_NO_PAD.encode(&entropy[32..]);
        let token_hash = Sha256::digest(token.as_bytes()).to_vec();
        let schema = self.repository.schema().to_owned();
        let ws = workspace.to_string();
        let ttl_ms = i64::from(ttl_seconds) * 1000;
        let capacity =
            i32::try_from(max_nodes).map_err(|_| invalid("workspace_directory.grant.limits"))?;
        let grant = self.repository.run(move |pool| async move {
            let mut client = pool.get().await.map_err(|_| unavailable("workspace_directory.pg.acquire"))?;
            let tx = client.transaction().await.map_err(db_error)?;
            let workspace = tx.query_opt(&format!("SELECT status FROM \"{schema}\".enterprise_workspaces WHERE workspace_id=$1 FOR SHARE"), &[&ws]).await.map_err(db_error)?.ok_or_else(|| not_found("workspace_directory.missing"))?;
            if workspace.try_get::<_, String>(0).map_err(db_error)? != "active" {
                return Err(conflict("workspace_directory.archived"));
            }
            let row = tx.query_one(
                &format!("INSERT INTO \"{schema}\".enterprise_node_join_grants(grant_id,workspace_id,token_hash,created_at_ms,expires_at_ms,max_nodes) SELECT $1,$2,$3,now_ms,now_ms+$4,$5 FROM (SELECT floor(extract(epoch FROM clock_timestamp())*1000)::bigint AS now_ms) t RETURNING grant_id,created_at_ms,expires_at_ms,max_nodes,used_nodes,revoked"),
                &[&grant_id,&ws,&token_hash,&ttl_ms,&capacity],
            ).await.map_err(db_error)?;
            let grant = grant_row(&row)?;
            tx.commit().await.map_err(db_error)?;
            Ok(grant)
        })?;
        Ok((grant, token.to_string()))
    }

    /// Revocation prevents new enrollment. Registered nodes have their own revocation.
    pub fn revoke_join_token(&self, workspace: &WorkspaceId, grant_id: &str) -> PortResult<()> {
        if grant_id.is_empty() || grant_id.len() > 128 {
            return Err(invalid("workspace_directory.grant.identifier"));
        }
        let schema = self.repository.schema().to_owned();
        let ws = workspace.to_string();
        let id = grant_id.to_owned();
        self.repository.run(move |pool| async move {
            let mut client = pool.get().await.map_err(|_| unavailable("workspace_directory.pg.acquire"))?;
            let tx = client.transaction().await.map_err(db_error)?;
            tx.query_opt(&format!("SELECT 1 FROM \"{schema}\".enterprise_workspaces WHERE workspace_id=$1 FOR SHARE"), &[&ws]).await.map_err(db_error)?.ok_or_else(|| not_found("workspace_directory.missing"))?;
            let updated = tx.execute(&format!("UPDATE \"{schema}\".enterprise_node_join_grants SET revoked=true WHERE workspace_id=$1 AND grant_id=$2"), &[&ws,&id]).await.map_err(db_error)?;
            if updated != 1 { return Err(not_found("workspace_directory.grant.missing")) }
            tx.commit().await.map_err(db_error)
        })
    }

    pub(super) fn list_grants(&self) -> PortResult<BTreeMap<String, Vec<JoinGrant>>> {
        let schema = self.repository.schema().to_owned();
        self.repository.run(move |pool| async move {
            let client = pool.get().await.map_err(|_| unavailable("workspace_directory.pg.acquire"))?;
            let rows = client.query(&format!("SELECT grant_id,created_at_ms,expires_at_ms,max_nodes,used_nodes,revoked,workspace_id FROM \"{schema}\".enterprise_node_join_grants ORDER BY workspace_id,created_at_ms,grant_id"), &[]).await.map_err(db_error)?;
            let mut result: BTreeMap<String, Vec<JoinGrant>> = BTreeMap::new();
            for row in rows { result.entry(row.try_get(6).map_err(db_error)?).or_default().push(grant_row(&row)?); }
            Ok(result)
        })
    }
}
