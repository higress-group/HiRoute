//! Enterprise workspace directory and registered Gateway node access.
mod grants;
mod nodes;
use crate::{PgError, PgPool, repository::PgControlRepository};
use deadpool_postgres::{GenericClient, Transaction};
pub use grants::JoinGrant;
use hiroute_domain::{PortError, PortErrorCode, PortResult, WorkspaceId};
pub use nodes::{NodeAccess, RegisteredNode};
use serde::{Deserialize, Serialize};
use tokio_postgres::Row;

const TABLES: [&str; 3] = [
    "enterprise_workspaces",
    "enterprise_node_join_grants",
    "enterprise_gateway_nodes",
];
const MAX_DISPLAY_NAME_CHARS: usize = 128;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceStatus {
    Active,
    Archived,
}

impl WorkspaceStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Archived => "archived",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "active" => Some(Self::Active),
            "archived" => Some(Self::Archived),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceRecord {
    pub workspace_id: String,
    pub display_name: String,
    pub status: WorkspaceStatus,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceTargetSummary {
    pub control_epoch: String,
    pub revision: String,
    pub digest: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClusterWorkspaceEntry {
    pub workspace_id: String,
    pub display_name: String,
    pub status: WorkspaceStatus,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub nodes: Vec<RegisteredNode>,
    pub grants: Vec<JoinGrant>,
    pub target: Option<WorkspaceTargetSummary>,
    pub instances: crate::repository::GatewayInstances,
}

pub fn normalize_display_name(value: &str) -> PortResult<String> {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > MAX_DISPLAY_NAME_CHARS
        || trimmed.chars().any(char::is_control)
    {
        return Err(invalid("workspace_directory.display_name"));
    }
    Ok(trimmed.to_owned())
}

fn error(code: PortErrorCode, context: &'static str) -> PortError {
    PortError::new(code, context)
}
fn invalid(context: &'static str) -> PortError {
    error(PortErrorCode::InvalidData, context)
}
fn conflict(context: &'static str) -> PortError {
    error(PortErrorCode::Conflict, context)
}
fn not_found(context: &'static str) -> PortError {
    error(PortErrorCode::NotFound, context)
}
fn unavailable(context: &'static str) -> PortError {
    error(PortErrorCode::Unavailable, context)
}
fn corrupt(context: &'static str) -> PortError {
    error(PortErrorCode::Corrupt, context)
}
fn db_error(err: tokio_postgres::Error) -> PortError {
    match err.code().map(tokio_postgres::error::SqlState::code) {
        Some("23505") => conflict("workspace_directory.pg.unique"),
        Some("23503") => conflict("workspace_directory.pg.foreign_key"),
        Some("57014") => unavailable("workspace_directory.pg.timeout"),
        _ => unavailable("workspace_directory.pg.database"),
    }
}
fn to_i64(value: u64) -> PortResult<i64> {
    i64::try_from(value).map_err(|_| invalid("workspace_directory.timestamp"))
}
fn to_u64(value: i64) -> PortResult<u64> {
    u64::try_from(value).map_err(|_| corrupt("workspace_directory.unsigned"))
}

fn workspace_row(row: &Row) -> PortResult<WorkspaceRecord> {
    let workspace_id: String = row.try_get(0).map_err(db_error)?;
    let display_name: String = row.try_get(1).map_err(db_error)?;
    let status_raw: String = row.try_get(2).map_err(db_error)?;
    let status =
        WorkspaceStatus::parse(&status_raw).ok_or_else(|| corrupt("workspace_directory.status"))?;
    let created_at_ms = to_u64(row.try_get(3).map_err(db_error)?)?;
    let updated_at_ms = to_u64(row.try_get(4).map_err(db_error)?)?;
    Ok(WorkspaceRecord {
        workspace_id,
        display_name,
        status,
        created_at_ms,
        updated_at_ms,
    })
}

pub(crate) async fn require<C: GenericClient + Sync>(db: &C, schema: &str) -> Result<(), PgError> {
    let names = TABLES.map(|table| format!("{schema}.{table}")).to_vec();
    let count: i64 = db
        .query_one(
            "SELECT count(*)::bigint FROM unnest($1::text[]) AS t(name) \
             JOIN pg_class c ON c.oid=to_regclass(t.name) WHERE c.relkind='r'",
            &[&names],
        )
        .await
        .map_err(PgError::database)?
        .try_get(0)
        .map_err(|_| PgError::Schema)?;
    if count != TABLES.len() as i64 || has_legacy_grant_limits(db, schema).await? {
        return Err(PgError::Schema);
    }
    Ok(())
}

// Only the complete layout shipped in 228c54025 is eligible for conversion.
// Reject partially removed or nullable limits instead of granting access by accident.
async fn has_legacy_grant_limits<C: GenericClient + Sync>(
    db: &C,
    schema: &str,
) -> Result<bool, PgError> {
    let columns = db
        .query_one(
            "SELECT count(*), count(*) FILTER (WHERE attnotnull AND
          ((attname='expires_at_ms' AND atttypid='bigint'::regtype) OR
           (attname IN ('max_nodes','used_nodes') AND atttypid='integer'::regtype)))
         FROM pg_attribute WHERE attrelid=to_regclass($1) AND NOT attisdropped
         AND attname IN ('expires_at_ms','max_nodes','used_nodes')",
            &[&format!("{schema}.enterprise_node_join_grants")],
        )
        .await
        .map_err(PgError::database)?;
    match (columns.get::<_, i64>(0), columns.get::<_, i64>(1)) {
        (0, 0) => Ok(false),
        (3, 3) => Ok(true),
        _ => Err(PgError::Schema),
    }
}

pub(crate) async fn install_in(
    tx: &Transaction<'_>,
    schema: &str,
    runtime_role: &str,
) -> Result<(), PgError> {
    let quoted = format!("\"{schema}\"");
    tx.batch_execute(&include_str!("schema.sql").replace("{schema}", &quoted))
        .await
        .map_err(PgError::database)?;
    if has_legacy_grant_limits(tx, schema).await? {
        // The migration transaction owns the table before sampling a single cutoff.
        // Preserve the original token hashes, IDs and all registered node identities.
        tx.batch_execute(&format!(
            "LOCK TABLE {quoted}.enterprise_node_join_grants IN ACCESS EXCLUSIVE MODE;
             WITH cutoff AS MATERIALIZED (SELECT floor(extract(epoch FROM clock_timestamp())*1000)::bigint AS ms)
             UPDATE {quoted}.enterprise_node_join_grants g SET revoked=true FROM cutoff
             WHERE NOT g.revoked AND (g.expires_at_ms <= cutoff.ms OR g.used_nodes >= g.max_nodes);
             ALTER TABLE {quoted}.enterprise_node_join_grants
                 DROP COLUMN expires_at_ms, DROP COLUMN used_nodes, DROP COLUMN max_nodes;"
        )).await.map_err(PgError::database)?;
    }
    // Preserve historical SA rows while retiring their runtime authority.
    if tx
        .query_one(
            "SELECT to_regclass($1) IS NOT NULL",
            &[&format!("{schema}.enterprise_workspace_workloads")],
        )
        .await
        .map_err(PgError::database)?
        .get::<_, bool>(0)
    {
        tx.batch_execute(&format!(
            "REVOKE ALL ON {quoted}.enterprise_workspace_workloads FROM \"{runtime_role}\";"
        ))
        .await
        .map_err(PgError::database)?;
    }
    require(tx, schema).await?;
    tx.batch_execute(&format!(
        "REVOKE DELETE ON {quoted}.enterprise_workspaces, {quoted}.enterprise_node_join_grants, {quoted}.enterprise_gateway_nodes FROM \"{runtime_role}\";"
    ))
    .await
    .map_err(PgError::database)?;
    Ok(())
}

impl PgPool {
    /// Resolve a workspace's status and current active control epoch for RPC authorization.
    pub async fn active_workspace_epoch(
        &self,
        workspace: &str,
    ) -> Result<Option<(WorkspaceStatus, Option<String>)>, PgError> {
        let schema = &self.config.schema;
        let client = self.get_fast().await?;
        let stmt = client
            .prepare_cached(&format!(
                "SELECT w.status, s.control_epoch \
                 FROM \"{schema}\".enterprise_workspaces w \
                 LEFT JOIN \"{schema}\".gateway_sync_workspaces s ON s.workspace_id = w.workspace_id \
                 WHERE w.workspace_id = $1"
            ))
            .await
            .map_err(PgError::database)?;
        let Some(row) = client
            .query_opt(&stmt, &[&workspace])
            .await
            .map_err(PgError::database)?
        else {
            return Ok(None);
        };
        let status_raw: String = row.try_get(0).map_err(|_| PgError::Schema)?;
        let status = WorkspaceStatus::parse(&status_raw).ok_or(PgError::Schema)?;
        let epoch: Option<String> = row.try_get(1).map_err(|_| PgError::Schema)?;
        Ok(Some((status, epoch)))
    }

    /// List all active workspace IDs in deterministic order (used by background maintenance loops).
    pub async fn list_active_workspace_ids(&self) -> Result<Vec<WorkspaceId>, PgError> {
        let schema = &self.config.schema;
        let client = self.get().await?;
        let rows = client
            .query(
                &format!(
                    "SELECT workspace_id FROM \"{schema}\".enterprise_workspaces \
                     WHERE status = 'active' ORDER BY created_at_ms ASC, workspace_id ASC"
                ),
                &[],
            )
            .await
            .map_err(PgError::database)?;
        rows.iter()
            .map(|row| {
                let id: String = row.try_get(0).map_err(|_| PgError::Schema)?;
                WorkspaceId::parse(id).map_err(|_| PgError::Schema)
            })
            .collect()
    }
}

/// Workspace directory repository bound to the shared management PostgreSQL pool.
#[derive(Clone)]
pub struct PgWorkspaceDirectory {
    repository: PgControlRepository,
}

impl PgWorkspaceDirectory {
    pub fn new(repository: PgControlRepository) -> Self {
        Self { repository }
    }

    pub fn require_schema(&self) -> PortResult<()> {
        let schema = self.repository.schema().to_owned();
        self.repository.run(move |pool| async move {
            let client = pool
                .get()
                .await
                .map_err(|_| unavailable("workspace_directory.pg.acquire"))?;
            require(&client, &schema)
                .await
                .map_err(|_| unavailable("workspace_directory.pg.schema"))
        })
    }

    /// Idempotently register the startup default workspace without reviving an archive.
    pub fn ensure_default_workspace(
        &self,
        workspace_id: &WorkspaceId,
        display_name: &str,
        now_ms: u64,
    ) -> PortResult<WorkspaceRecord> {
        let display_name = normalize_display_name(display_name)?;
        let schema = self.repository.schema().to_owned();
        let ws = workspace_id.to_string();
        let now = to_i64(now_ms)?;
        self.repository.run(move |pool| async move {
            let mut client = pool
                .get()
                .await
                .map_err(|_| unavailable("workspace_directory.pg.acquire"))?;
            let tx = client
                .build_transaction()
                .isolation_level(tokio_postgres::IsolationLevel::ReadCommitted)
                .start()
                .await
                .map_err(db_error)?;
            tx.execute(
                &format!(
                    "INSERT INTO \"{schema}\".enterprise_workspaces \
                     (workspace_id, display_name, status, created_at_ms, updated_at_ms) \
                     VALUES ($1, $2, 'active', $3, $3) ON CONFLICT (workspace_id) DO NOTHING"
                ),
                &[&ws, &display_name, &now],
            )
            .await
            .map_err(db_error)?;
            let row = tx
                .query_one(
                    &format!(
                        "SELECT workspace_id, display_name, status, created_at_ms, updated_at_ms \
                         FROM \"{schema}\".enterprise_workspaces WHERE workspace_id = $1"
                    ),
                    &[&ws],
                )
                .await
                .map_err(db_error)?;
            let record = workspace_row(&row)?;
            tx.commit().await.map_err(db_error)?;
            Ok(record)
        })
    }

    pub fn list_workspaces(&self) -> PortResult<Vec<WorkspaceRecord>> {
        let schema = self.repository.schema().to_owned();
        self.repository.run(move |pool| async move {
            let client = pool
                .get()
                .await
                .map_err(|_| unavailable("workspace_directory.pg.acquire"))?;
            let rows = client
                .query(
                    &format!(
                        "SELECT workspace_id, display_name, status, created_at_ms, updated_at_ms \
                         FROM \"{schema}\".enterprise_workspaces \
                         ORDER BY (CASE WHEN status = 'active' THEN 0 ELSE 1 END), created_at_ms ASC, workspace_id ASC"
                    ),
                    &[],
                )
                .await
                .map_err(db_error)?;
            rows.iter().map(workspace_row).collect()
        })
    }

    pub fn list_active_workspace_ids(&self) -> PortResult<Vec<WorkspaceId>> {
        self.repository.run(move |pool| async move {
            pool.list_active_workspace_ids()
                .await
                .map_err(|_| unavailable("workspace_directory.pg.list_active"))
        })
    }

    pub fn get_workspace(&self, workspace_id: &WorkspaceId) -> PortResult<Option<WorkspaceRecord>> {
        let schema = self.repository.schema().to_owned();
        let ws = workspace_id.to_string();
        self.repository.run(move |pool| async move {
            let client = pool
                .get()
                .await
                .map_err(|_| unavailable("workspace_directory.pg.acquire"))?;
            let row = client
                .query_opt(
                    &format!(
                        "SELECT workspace_id, display_name, status, created_at_ms, updated_at_ms \
                         FROM \"{schema}\".enterprise_workspaces WHERE workspace_id = $1"
                    ),
                    &[&ws],
                )
                .await
                .map_err(db_error)?;
            row.as_ref().map(workspace_row).transpose()
        })
    }

    /// Create an active workspace without enrolling any Gateway nodes.
    pub fn create_workspace(
        &self,
        workspace_id: &WorkspaceId,
        display_name: &str,
        now_ms: u64,
    ) -> PortResult<WorkspaceRecord> {
        let display_name = normalize_display_name(display_name)?;
        let schema = self.repository.schema().to_owned();
        let ws = workspace_id.to_string();
        let now = to_i64(now_ms)?;
        self.repository.run(move |pool| async move {
            let mut client = pool
                .get()
                .await
                .map_err(|_| unavailable("workspace_directory.pg.acquire"))?;
            let tx = client
                .build_transaction()
                .isolation_level(tokio_postgres::IsolationLevel::ReadCommitted)
                .start()
                .await
                .map_err(db_error)?;
            let inserted = tx
                .query_opt(
                    &format!(
                        "INSERT INTO \"{schema}\".enterprise_workspaces \
                         (workspace_id, display_name, status, created_at_ms, updated_at_ms) \
                         VALUES ($1, $2, 'active', $3, $3) \
                         ON CONFLICT (workspace_id) DO NOTHING \
                         RETURNING workspace_id, display_name, status, created_at_ms, updated_at_ms"
                    ),
                    &[&ws, &display_name, &now],
                )
                .await
                .map_err(db_error)?;
            let row = inserted.ok_or_else(|| conflict("workspace_directory.exists"))?;
            let record = workspace_row(&row)?;
            tx.commit().await.map_err(db_error)?;
            Ok(record)
        })
    }

    pub fn update_workspace(
        &self,
        workspace_id: &WorkspaceId,
        display_name: &str,
        now_ms: u64,
    ) -> PortResult<WorkspaceRecord> {
        let display_name = normalize_display_name(display_name)?;
        let schema = self.repository.schema().to_owned();
        let ws = workspace_id.to_string();
        let now = to_i64(now_ms)?;
        self.repository.run(move |pool| async move {
            let mut client = pool
                .get()
                .await
                .map_err(|_| unavailable("workspace_directory.pg.acquire"))?;
            let tx = client
                .build_transaction()
                .isolation_level(tokio_postgres::IsolationLevel::ReadCommitted)
                .start()
                .await
                .map_err(db_error)?;
            let existing = tx
                .query_opt(
                    &format!(
                        "SELECT status FROM \"{schema}\".enterprise_workspaces \
                         WHERE workspace_id = $1 FOR UPDATE"
                    ),
                    &[&ws],
                )
                .await
                .map_err(db_error)?
                .ok_or_else(|| not_found("workspace_directory.missing"))?;
            let status: String = existing.try_get(0).map_err(db_error)?;
            if status != WorkspaceStatus::Active.as_str() {
                return Err(conflict("workspace_directory.archived"));
            }
            let row = tx
                .query_one(
                    &format!(
                        "UPDATE \"{schema}\".enterprise_workspaces \
                         SET display_name = $2, updated_at_ms = $3 \
                         WHERE workspace_id = $1 \
                         RETURNING workspace_id, display_name, status, created_at_ms, updated_at_ms"
                    ),
                    &[&ws, &display_name, &now],
                )
                .await
                .map_err(db_error)?;
            let record = workspace_row(&row)?;
            tx.commit().await.map_err(db_error)?;
            Ok(record)
        })
    }

    /// Archive a workspace and atomically revoke its join grants and registered nodes.
    pub fn archive_workspace(
        &self,
        workspace_id: &WorkspaceId,
        now_ms: u64,
    ) -> PortResult<WorkspaceRecord> {
        let schema = self.repository.schema().to_owned();
        let ws = workspace_id.to_string();
        let now = to_i64(now_ms)?;
        self.repository.run(move |pool| async move {
            let mut client = pool
                .get()
                .await
                .map_err(|_| unavailable("workspace_directory.pg.acquire"))?;
            let tx = client
                .build_transaction()
                .isolation_level(tokio_postgres::IsolationLevel::ReadCommitted)
                .start()
                .await
                .map_err(db_error)?;
            let existing = tx
                .query_opt(
                    &format!(
                        "SELECT status FROM \"{schema}\".enterprise_workspaces \
                         WHERE workspace_id = $1 FOR UPDATE"
                    ),
                    &[&ws],
                )
                .await
                .map_err(db_error)?
                .ok_or_else(|| not_found("workspace_directory.missing"))?;
            let status: String = existing.try_get(0).map_err(db_error)?;
            if status == WorkspaceStatus::Archived.as_str() {
                return Err(conflict("workspace_directory.already_archived"));
            }
            for table in ["enterprise_node_join_grants", "enterprise_gateway_nodes"] {
                tx.execute(
                    &format!("UPDATE \"{schema}\".{table} SET revoked=true WHERE workspace_id=$1"),
                    &[&ws],
                )
                .await
                .map_err(db_error)?;
            }
            let row = tx
                .query_one(
                    &format!(
                        "UPDATE \"{schema}\".enterprise_workspaces \
                         SET status = 'archived', updated_at_ms = $2 \
                         WHERE workspace_id = $1 \
                         RETURNING workspace_id, display_name, status, created_at_ms, updated_at_ms"
                    ),
                    &[&ws, &now],
                )
                .await
                .map_err(db_error)?;
            let record = workspace_row(&row)?;
            tx.commit().await.map_err(db_error)?;
            Ok(record)
        })
    }

    /// Build the aggregated Cluster Management overview: every workspace in the directory,
    /// its registered nodes, join grants, target summary, and observed sync instances.
    pub fn list_cluster_overview(&self) -> PortResult<Vec<ClusterWorkspaceEntry>> {
        let workspaces = self.list_workspaces()?;
        let nodes = self.list_nodes()?;
        let grants = self.list_grants()?;
        let targets = self.list_workspace_targets()?;
        let mut entries = Vec::with_capacity(workspaces.len());
        for ws in workspaces {
            let parsed = WorkspaceId::parse(ws.workspace_id.clone())
                .map_err(|_| corrupt("workspace_directory.workspace_id"))?;
            let instances = self.repository.for_workspace(parsed).gateway_instances()?;
            let target = targets.get(&ws.workspace_id).cloned();
            entries.push(ClusterWorkspaceEntry {
                nodes: nodes.get(&ws.workspace_id).cloned().unwrap_or_default(),
                grants: grants.get(&ws.workspace_id).cloned().unwrap_or_default(),
                target,
                instances,
                workspace_id: ws.workspace_id,
                display_name: ws.display_name,
                status: ws.status,
                created_at_ms: ws.created_at_ms,
                updated_at_ms: ws.updated_at_ms,
            });
        }
        Ok(entries)
    }

    fn list_workspace_targets(
        &self,
    ) -> PortResult<std::collections::BTreeMap<String, WorkspaceTargetSummary>> {
        let schema = self.repository.schema().to_owned();
        self.repository.run(move |pool| async move {
            let client = pool
                .get()
                .await
                .map_err(|_| unavailable("workspace_directory.pg.acquire"))?;
            let rows = client
                .query(
                    &format!(
                        "SELECT w.workspace_id, w.control_epoch, w.active_bundle_revision::text, \
                                encode(b.bundle_sha256, 'hex') \
                         FROM \"{schema}\".gateway_sync_workspaces w \
                         JOIN \"{schema}\".gateway_bundle_versions b \
                           ON b.workspace_id = w.workspace_id \
                          AND b.control_epoch = w.control_epoch \
                          AND b.bundle_revision = w.active_bundle_revision \
                         WHERE w.active_bundle_revision IS NOT NULL"
                    ),
                    &[],
                )
                .await
                .map_err(db_error)?;
            let mut targets = std::collections::BTreeMap::new();
            for row in rows {
                let workspace_id: String = row.try_get(0).map_err(db_error)?;
                let control_epoch: String = row.try_get(1).map_err(db_error)?;
                let revision: String = row.try_get(2).map_err(db_error)?;
                let digest: String = row.try_get(3).map_err(db_error)?;
                targets.insert(
                    workspace_id,
                    WorkspaceTargetSummary {
                        control_epoch,
                        revision,
                        digest,
                    },
                );
            }
            Ok(targets)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_name_validation_trims_and_bounds_length() {
        assert_eq!(normalize_display_name("  研发网关  ").unwrap(), "研发网关");
        assert!(normalize_display_name("   ").is_err());
        assert!(normalize_display_name("bad\nname").is_err());
        assert!(normalize_display_name(&"a".repeat(MAX_DISPLAY_NAME_CHARS)).is_ok());
        assert!(normalize_display_name(&"a".repeat(MAX_DISPLAY_NAME_CHARS + 1)).is_err());
    }
}
