//! Control-plane directory of enterprise Workspaces and their Kubernetes workload SA bindings.
use crate::{PgError, PgPool, repository::PgControlRepository};
use deadpool_postgres::{GenericClient, Transaction};
use hiroute_domain::{PortError, PortErrorCode, PortResult, WorkspaceId};
use serde::{Deserialize, Serialize};
use tokio_postgres::Row;

const TABLES: [&str; 2] = ["enterprise_workspaces", "enterprise_workspace_workloads"];
const MAX_DISPLAY_NAME_CHARS: usize = 128;
const MAX_KUBE_NAME_LEN: usize = 253;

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

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkloadBinding {
    pub namespace: String,
    pub service_account: String,
    pub workspace_id: String,
    pub binding_generation: u64,
    pub active: bool,
    pub updated_at_ms: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedWorkload {
    pub workspace_id: WorkspaceId,
    pub binding_generation: u64,
    pub status: WorkspaceStatus,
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
    pub workloads: Vec<WorkloadBinding>,
    pub target: Option<WorkspaceTargetSummary>,
    pub instances: crate::repository::GatewayInstances,
}

pub fn valid_kube_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_KUBE_NAME_LEN
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'.'))
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value.as_bytes()[value.len() - 1].is_ascii_alphanumeric()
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

fn workload_row(row: &Row) -> PortResult<WorkloadBinding> {
    Ok(WorkloadBinding {
        namespace: row.try_get(0).map_err(db_error)?,
        service_account: row.try_get(1).map_err(db_error)?,
        workspace_id: row.try_get(2).map_err(db_error)?,
        binding_generation: to_u64(row.try_get(3).map_err(db_error)?)?,
        active: row.try_get(4).map_err(db_error)?,
        updated_at_ms: to_u64(row.try_get(5).map_err(db_error)?)?,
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
    if count != TABLES.len() as i64 {
        return Err(PgError::Schema);
    }
    Ok(())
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
    require(tx, schema).await?;
    tx.batch_execute(&format!(
        "REVOKE DELETE ON {quoted}.enterprise_workspaces, {quoted}.enterprise_workspace_workloads FROM \"{runtime_role}\";"
    ))
    .await
    .map_err(PgError::database)?;
    Ok(())
}

impl PgPool {
    /// Resolve an active Kubernetes workload ServiceAccount to its bound Workspace
    /// and current binding generation. Returns `Ok(None)` if unbound.
    pub async fn resolve_active_workload(
        &self,
        namespace: &str,
        service_account: &str,
    ) -> Result<Option<ResolvedWorkload>, PgError> {
        let schema = &self.config.schema;
        let client = self.get_fast().await?;
        let stmt = client
            .prepare_cached(&format!(
                "SELECT w.workspace_id, b.binding_generation, w.status \
                 FROM \"{schema}\".enterprise_workspace_workloads b \
                 JOIN \"{schema}\".enterprise_workspaces w ON w.workspace_id = b.workspace_id \
                 WHERE b.namespace = $1 AND b.service_account = $2 AND b.active"
            ))
            .await
            .map_err(PgError::database)?;
        let Some(row) = client
            .query_opt(&stmt, &[&namespace, &service_account])
            .await
            .map_err(PgError::database)?
        else {
            return Ok(None);
        };
        let workspace_raw: String = row.try_get(0).map_err(|_| PgError::Schema)?;
        let workspace_id = WorkspaceId::parse(workspace_raw).map_err(|_| PgError::Schema)?;
        let generation_raw: i64 = row.try_get(1).map_err(|_| PgError::Schema)?;
        let binding_generation = u64::try_from(generation_raw).map_err(|_| PgError::Schema)?;
        let status_raw: String = row.try_get(2).map_err(|_| PgError::Schema)?;
        let status = WorkspaceStatus::parse(&status_raw).ok_or(PgError::Schema)?;
        Ok(Some(ResolvedWorkload {
            workspace_id,
            binding_generation,
            status,
        }))
    }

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

    /// Idempotently register the startup default workspace and (if it has no prior
    /// binding history at all) its default Gateway ServiceAccount binding.
    pub fn ensure_default_workspace_and_workload(
        &self,
        workspace_id: &WorkspaceId,
        display_name: &str,
        workload: Option<(&str, &str)>,
        now_ms: u64,
    ) -> PortResult<WorkspaceRecord> {
        let display_name = normalize_display_name(display_name)?;
        if let Some((ns, sa)) = workload
            && (!valid_kube_identifier(ns) || !valid_kube_identifier(sa))
        {
            return Err(invalid("workspace_directory.workload.identifier"));
        }
        let schema = self.repository.schema().to_owned();
        let ws = workspace_id.to_string();
        let now = to_i64(now_ms)?;
        let workload = workload.map(|(ns, sa)| (ns.to_owned(), sa.to_owned()));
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
            if record.status == WorkspaceStatus::Active
                && let Some((ns, sa)) = workload
            {
                lock_workload_pair(&tx, &schema, &ns, &sa).await?;
                let has_history: bool = tx
                    .query_one(
                        &format!(
                            "SELECT EXISTS(SELECT 1 FROM \"{schema}\".enterprise_workspace_workloads \
                             WHERE namespace = $1 AND service_account = $2)"
                        ),
                        &[&ns, &sa],
                    )
                    .await
                    .map_err(db_error)?
                    .get(0);
                if !has_history {
                    tx.execute(
                        &format!(
                            "INSERT INTO \"{schema}\".enterprise_workspace_workloads \
                             (namespace, service_account, workspace_id, binding_generation, active, updated_at_ms) \
                             VALUES ($1, $2, $3, 1, true, $4)"
                        ),
                        &[&ns, &sa, &ws, &now],
                    )
                    .await
                    .map_err(db_error)?;
                }
            }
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

    pub fn create_workspace(
        &self,
        workspace_id: &WorkspaceId,
        display_name: &str,
        now_ms: u64,
    ) -> PortResult<WorkspaceRecord> {
        self.create_workspace_with_workload(workspace_id, display_name, None, now_ms)
            .map(|(workspace, _)| workspace)
    }

    /// Create the workspace and its optional initial workload in one transaction.
    /// A conflicting binding leaves neither the workspace nor binding history.
    pub fn create_workspace_with_workload(
        &self,
        workspace_id: &WorkspaceId,
        display_name: &str,
        workload: Option<(&str, &str)>,
        now_ms: u64,
    ) -> PortResult<(WorkspaceRecord, Option<WorkloadBinding>)> {
        if let Some((ns, sa)) = workload
            && (!valid_kube_identifier(ns) || !valid_kube_identifier(sa))
        {
            return Err(invalid("workspace_directory.workload.identifier"));
        }
        let workload = workload.map(|(ns, sa)| (ns.to_owned(), sa.to_owned()));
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
            if let Some((ns, sa)) = &workload {
                lock_workload_pair(&tx, &schema, ns, sa).await?;
            }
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
            let binding = if let Some((ns, sa)) = workload {
                Some(bind_workload_in(&tx, &schema, &ws, &ns, &sa, now).await?)
            } else {
                None
            };
            tx.commit().await.map_err(db_error)?;
            Ok((record, binding))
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

    /// Archive a workspace and atomically deactivate any remaining active workload SA bindings.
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
            tx.execute(
                &format!(
                    "UPDATE \"{schema}\".enterprise_workspace_workloads \
                     SET active = false, updated_at_ms = $2 \
                     WHERE workspace_id = $1 AND active"
                ),
                &[&ws, &now],
            )
            .await
            .map_err(db_error)?;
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

    pub fn list_active_workloads(
        &self,
        workspace_id: Option<&WorkspaceId>,
    ) -> PortResult<Vec<WorkloadBinding>> {
        let schema = self.repository.schema().to_owned();
        let ws = workspace_id.map(ToString::to_string);
        self.repository.run(move |pool| async move {
            let client = pool
                .get()
                .await
                .map_err(|_| unavailable("workspace_directory.pg.acquire"))?;
            let rows = if let Some(ws) = ws {
                client
                    .query(
                        &format!(
                            "SELECT namespace, service_account, workspace_id, binding_generation, active, updated_at_ms \
                             FROM \"{schema}\".enterprise_workspace_workloads \
                             WHERE active AND workspace_id = $1 \
                             ORDER BY namespace ASC, service_account ASC"
                        ),
                        &[&ws],
                    )
                    .await
                    .map_err(db_error)?
            } else {
                client
                    .query(
                        &format!(
                            "SELECT namespace, service_account, workspace_id, binding_generation, active, updated_at_ms \
                             FROM \"{schema}\".enterprise_workspace_workloads \
                             WHERE active \
                             ORDER BY workspace_id ASC, namespace ASC, service_account ASC"
                        ),
                        &[],
                    )
                    .await
                    .map_err(db_error)?
            };
            rows.iter().map(workload_row).collect()
        })
    }

    /// Bind `(namespace, service_account)` to an active workspace with a monotonically
    /// increasing `binding_generation`. Rejects if the SA is actively bound to a different workspace.
    pub fn bind_workload(
        &self,
        workspace_id: &WorkspaceId,
        namespace: &str,
        service_account: &str,
        now_ms: u64,
    ) -> PortResult<WorkloadBinding> {
        if !valid_kube_identifier(namespace) || !valid_kube_identifier(service_account) {
            return Err(invalid("workspace_directory.workload.identifier"));
        }
        let schema = self.repository.schema().to_owned();
        let ws = workspace_id.to_string();
        let ns = namespace.to_owned();
        let sa = service_account.to_owned();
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
            lock_workload_pair(&tx, &schema, &ns, &sa).await?;
            let ws_row = tx
                .query_opt(
                    &format!(
                        "SELECT status FROM \"{schema}\".enterprise_workspaces \
                         WHERE workspace_id = $1 FOR SHARE"
                    ),
                    &[&ws],
                )
                .await
                .map_err(db_error)?
                .ok_or_else(|| not_found("workspace_directory.missing"))?;
            let status: String = ws_row.try_get(0).map_err(db_error)?;
            if status != WorkspaceStatus::Active.as_str() {
                return Err(conflict("workspace_directory.archived"));
            }
            let binding = bind_workload_in(&tx, &schema, &ws, &ns, &sa, now).await?;
            tx.commit().await.map_err(db_error)?;
            Ok(binding)
        })
    }

    /// Deactivate the active binding for `(namespace, service_account)`.
    pub fn unbind_workload(
        &self,
        namespace: &str,
        service_account: &str,
        workspace_id: Option<&WorkspaceId>,
        expected_generation: Option<u64>,
        now_ms: u64,
    ) -> PortResult<WorkloadBinding> {
        if !valid_kube_identifier(namespace) || !valid_kube_identifier(service_account) {
            return Err(invalid("workspace_directory.workload.identifier"));
        }
        let schema = self.repository.schema().to_owned();
        let ns = namespace.to_owned();
        let sa = service_account.to_owned();
        let ws = workspace_id.map(ToString::to_string);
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
            lock_workload_pair(&tx, &schema, &ns, &sa).await?;
            let active = tx
                .query_opt(
                    &format!(
                        "SELECT namespace, service_account, workspace_id, binding_generation, active, updated_at_ms \
                         FROM \"{schema}\".enterprise_workspace_workloads \
                         WHERE namespace = $1 AND service_account = $2 AND active FOR UPDATE"
                    ),
                    &[&ns, &sa],
                )
                .await
                .map_err(db_error)?
                .ok_or_else(|| not_found("workspace_directory.workload.missing"))?;
            let current = workload_row(&active)?;
            if let Some(expected_ws) = ws.as_deref()
                && current.workspace_id != expected_ws
            {
                return Err(conflict("workspace_directory.workload.workspace_mismatch"));
            }
            if expected_generation.is_some_and(|generation| generation != current.binding_generation) {
                return Err(conflict("workspace_directory.workload.generation_mismatch"));
            }
            let row = tx
                .query_one(
                    &format!(
                        "UPDATE \"{schema}\".enterprise_workspace_workloads \
                         SET active = false, updated_at_ms = $4 \
                         WHERE namespace = $1 AND service_account = $2 AND binding_generation = $3 \
                         RETURNING namespace, service_account, workspace_id, binding_generation, active, updated_at_ms"
                    ),
                    &[&ns, &sa, &to_i64(current.binding_generation)?, &now],
                )
                .await
                .map_err(db_error)?;
            let updated = workload_row(&row)?;
            tx.commit().await.map_err(db_error)?;
            Ok(updated)
        })
    }

    /// Build the aggregated Cluster Management overview: every workspace in the directory,
    /// its active SA bindings, active target bundle summary, and observed sync instances.
    pub fn list_cluster_overview(&self) -> PortResult<Vec<ClusterWorkspaceEntry>> {
        let workspaces = self.list_workspaces()?;
        let workloads = self.list_active_workloads(None)?;
        let targets = self.list_workspace_targets()?;
        let mut by_ws: std::collections::BTreeMap<String, Vec<WorkloadBinding>> =
            std::collections::BTreeMap::new();
        for binding in workloads {
            by_ws
                .entry(binding.workspace_id.clone())
                .or_default()
                .push(binding);
        }
        let mut entries = Vec::with_capacity(workspaces.len());
        for ws in workspaces {
            let parsed = WorkspaceId::parse(ws.workspace_id.clone())
                .map_err(|_| corrupt("workspace_directory.workspace_id"))?;
            let instances = self.repository.for_workspace(parsed).gateway_instances()?;
            let target = targets.get(&ws.workspace_id).cloned();
            entries.push(ClusterWorkspaceEntry {
                workloads: by_ws.remove(&ws.workspace_id).unwrap_or_default(),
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

async fn bind_workload_in(
    tx: &Transaction<'_>,
    schema: &str,
    ws: &str,
    ns: &str,
    sa: &str,
    now: i64,
) -> PortResult<WorkloadBinding> {
    let active = tx
        .query_opt(
            &format!(
                "SELECT namespace, service_account, workspace_id, binding_generation, active, updated_at_ms \
                 FROM \"{schema}\".enterprise_workspace_workloads \
                 WHERE namespace = $1 AND service_account = $2 AND active"
            ),
            &[&ns, &sa],
        )
        .await
        .map_err(db_error)?;
    if let Some(active) = active {
        let binding = workload_row(&active)?;
        return if binding.workspace_id == ws {
            Ok(binding)
        } else {
            Err(conflict("workspace_directory.workload.already_bound"))
        };
    }
    let max_gen: i64 = tx
        .query_one(
            &format!(
                "SELECT COALESCE(MAX(binding_generation), 0) \
                 FROM \"{schema}\".enterprise_workspace_workloads \
                 WHERE namespace = $1 AND service_account = $2"
            ),
            &[&ns, &sa],
        )
        .await
        .map_err(db_error)?
        .try_get(0)
        .map_err(db_error)?;
    let next_gen = max_gen
        .checked_add(1)
        .ok_or_else(|| corrupt("workspace_directory.workload.generation"))?;
    let row = tx
        .query_one(
            &format!(
                "INSERT INTO \"{schema}\".enterprise_workspace_workloads \
                 (namespace, service_account, workspace_id, binding_generation, active, updated_at_ms) \
                 VALUES ($1, $2, $3, $4, true, $5) \
                 RETURNING namespace, service_account, workspace_id, binding_generation, active, updated_at_ms"
            ),
            &[&ns, &sa, &ws, &next_gen, &now],
        )
        .await
        .map_err(db_error)?;
    workload_row(&row)
}

async fn lock_workload_pair(
    tx: &Transaction<'_>,
    schema: &str,
    namespace: &str,
    service_account: &str,
) -> PortResult<()> {
    tx.query_one(
        "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
        &[&format!(
            "hiroute-workspace-workload:{schema}:{namespace}:{service_account}"
        )],
    )
    .await
    .map_err(db_error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kube_identifier_validation_accepts_valid_names_and_rejects_invalid() {
        for valid in ["hiroute", "hiroute-gw-dev", "a", "gw.prod-1"] {
            assert!(valid_kube_identifier(valid), "{valid} should be valid");
        }
        for invalid in [
            "",
            "-leading",
            "trailing-",
            "UpperCase",
            "has space",
            "has/slash",
            &"a".repeat(254),
        ] {
            assert!(
                !valid_kube_identifier(invalid),
                "{invalid} should be invalid"
            );
        }
    }

    #[test]
    fn display_name_validation_trims_and_bounds_length() {
        assert_eq!(normalize_display_name("  研发网关  ").unwrap(), "研发网关");
        assert!(normalize_display_name("   ").is_err());
        assert!(normalize_display_name("bad\nname").is_err());
        assert!(normalize_display_name(&"a".repeat(MAX_DISPLAY_NAME_CHARS)).is_ok());
        assert!(normalize_display_name(&"a".repeat(MAX_DISPLAY_NAME_CHARS + 1)).is_err());
    }
}
