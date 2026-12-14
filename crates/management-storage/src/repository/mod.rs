//! Workspace-bound PostgreSQL configuration repository for enterprise management.
mod bridge;
mod capabilities;
mod compute;
mod content_capture;
mod upstream_capture;
pub use content_capture::ContentCapturePolicy;
pub use upstream_capture::UpstreamCapturePolicy;
mod decisions;
mod effects;
pub mod employee_grant;
#[cfg(feature = "offline-import")]
mod import_draft_rollback;
#[cfg(feature = "offline-import")]
pub(crate) mod import_recovery;
pub mod key_budget_query;
mod operations;
mod publication;
mod queries;
mod records;
pub(crate) mod schema;
pub mod snapshot;
mod sql;
mod typed;

use crate::{PgConfig, PgPool};
use bridge::Bridge;
use hiroute_domain::{PortErrorCode, PortResult, WorkspaceId};
use std::{future::Future, sync::Arc};

#[derive(Clone)]
pub struct PgControlRepository {
    workspace: WorkspaceId,
    bridge: Arc<Bridge>,
}

impl PgControlRepository {
    /// This constructor owns the driver's runtime. Calling synchronous domain
    /// ports from a management handler never blocks a Gateway/model runtime.
    pub fn open(config: PgConfig, workspace: WorkspaceId) -> PortResult<Self> {
        Ok(Self {
            workspace,
            bridge: Arc::new(Bridge::open(config)?),
        })
    }

    pub fn for_workspace(&self, workspace: WorkspaceId) -> Self {
        Self {
            workspace,
            bridge: Arc::clone(&self.bridge),
        }
    }

    pub(crate) fn check_workspace(&self, workspace: &WorkspaceId) -> PortResult<()> {
        if workspace != &self.workspace {
            return Err(sql::error(
                PortErrorCode::PermissionDenied,
                "control.pg.workspace",
            ));
        }
        Ok(())
    }

    /// Reuse this admitted management pool for Tier 1 and observation queries. The sync
    /// handler retains the repository, so its driver runtime outlives the shared
    /// RPC server. Never construct a second database identity from report input.
    pub fn usage_pool(&self) -> PortResult<PgPool> {
        self.run(|pool| async move { Ok(pool) })
    }

    /// Register this real serving process before any startup mutation or listener.
    pub fn backup_participant(&self) -> PortResult<crate::backup_gate::BackupParticipant> {
        self.bridge.backup_participant()
    }

    pub fn close_and_drain(&self, timeout: std::time::Duration) -> PortResult<()> {
        self.bridge.close_and_drain(timeout)
    }

    pub fn workspace(&self) -> &WorkspaceId {
        &self.workspace
    }
    pub(crate) fn schema(&self) -> &str {
        self.bridge.schema()
    }

    pub(crate) fn run<T, F, Fut>(&self, execute: F) -> PortResult<T>
    where
        T: Send + 'static,
        F: FnOnce(PgPool) -> Fut + Send + 'static,
        Fut: Future<Output = PortResult<T>> + Send + 'static,
    {
        self.bridge.run(execute)
    }
}

/// Provider secret effects can only consume a real, current admitted journal.
/// This is not an alternate capability or a way to execute arbitrary mutations.
pub(crate) async fn admitted_provider_secret_operation_in(
    tx: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    workspace: &str,
    id: &hiroute_domain::OperationId,
    phase: crate::provider_secrets::Phase,
) -> PortResult<hiroute_domain::OperationV1> {
    use crate::provider_secrets::Phase;
    use hiroute_domain::{OperationState, OperationStepKind, OperationStepStatus};
    if !matches!(phase, Phase::Observe) {
        records::lock_workspace(tx, schema, workspace).await?;
    }
    let value = records::load(tx, schema, workspace, id.as_str())
        .await?
        .ok_or_else(|| sql::conflict("provider_secret.operation_missing"))?;
    if !records::current(tx, schema, &value).await? {
        return Err(sql::conflict("provider_secret.operation_changed"));
    }
    let allowed = match phase {
        Phase::Observe => true,
        Phase::Apply => {
            value.state == OperationState::ApplyingSecrets
                && value.step(OperationStepKind::ApplySecrets).status
                    == OperationStepStatus::Started
        }
        Phase::Activate => {
            value.state == OperationState::Activating
                && value.step(OperationStepKind::Activate).status == OperationStepStatus::Started
        }
        Phase::Compensate => {
            value.state == OperationState::RollingBack
                && value.step(OperationStepKind::ApplySecrets).status
                    == OperationStepStatus::Compensating
        }
    };
    if !allowed {
        return Err(sql::conflict("provider_secret.operation_stage"));
    }
    if !matches!(phase, Phase::Observe) {
        records::writer(tx, schema, workspace, id.as_str()).await?;
    }
    Ok(value)
}

/// Offline staging must prove the installed domain reader accepts every retained
/// operation identity and generation before it can expose idempotency history.
#[cfg(feature = "offline-import")]
pub(crate) async fn validate_imported_operations(
    tx: &deadpool_postgres::Transaction<'_>,
    schema: &str,
) -> Result<(), crate::PgError> {
    let rows = tx
        .query(
            &format!(
                "SELECT {} FROM \"{schema}\".operations ORDER BY operation_id",
                records::OPERATION_COLUMNS
            ),
            &[],
        )
        .await
        .map_err(crate::PgError::database)?;
    for row in rows {
        records::operation(&row).map_err(|_| crate::PgError::Schema)?;
    }
    let sources=tx.query(&format!("SELECT workspace_id,source_id FROM \"{schema}\".compute_management_sources ORDER BY workspace_id,source_id"),&[]).await.map_err(crate::PgError::database)?;
    for row in sources {
        let workspace = hiroute_domain::WorkspaceId::parse(row.get::<_, String>(0))
            .map_err(|_| crate::PgError::Schema)?;
        compute::load(tx, schema, workspace.as_str(), row.get::<_, &str>(1))
            .await
            .map_err(|_| crate::PgError::Schema)?
            .ok_or(crate::PgError::Schema)?;
    }
    Ok(())
}

#[cfg(feature = "offline-import")]
pub(crate) async fn recover_imported_terminal_tail(
    tx: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    id: &str,
) -> Result<(String, String, u64), crate::PgError> {
    let operation = operations::admitted_terminal_tail(tx, schema, id)
        .await
        .map_err(|_| crate::PgError::Schema)?;
    operations::finalize_operation_in(tx, schema, &operation)
        .await
        .map_err(|_| crate::PgError::Schema)?;
    Ok((
        operation.workspace_id.to_string(),
        hiroute_domain::CanonicalDigest::of(&operation)
            .map_err(|_| crate::PgError::Schema)?
            .to_string(),
        operation.generation,
    ))
}
#[cfg(feature = "offline-import")]
pub(crate) async fn imported_terminal_tail_identity(
    tx: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    id: &str,
) -> Result<(String, String, u64), crate::PgError> {
    let operation = operations::admitted_terminal_tail(tx, schema, id)
        .await
        .map_err(|_| crate::PgError::Schema)?;
    Ok((
        operation.workspace_id.to_string(),
        hiroute_domain::CanonicalDigest::of(&operation)
            .map_err(|_| crate::PgError::Schema)?
            .to_string(),
        operation.generation,
    ))
}

/// Strict read-only original-journal handoff for offline recovery consumers.
/// Reading an Operation grants no permission to skip any of its effect stages.
#[cfg(feature = "offline-import")]
pub(crate) async fn load_imported_operation_in(
    tx: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    id: &str,
) -> hiroute_domain::PortResult<hiroute_domain::OperationV1> {
    let row = tx
        .query_one(
            &format!(
                "SELECT {} FROM \"{schema}\".operations WHERE operation_id=$1",
                records::OPERATION_COLUMNS
            ),
            &[&id],
        )
        .await
        .map_err(sql::database)?;
    let operation = records::operation(&row)?;
    if !records::current(tx, schema, &operation).await? {
        return Err(sql::conflict("control.pg.import.journal_current"));
    }
    Ok(operation)
}

#[cfg(feature = "offline-import")]
pub(crate) async fn decode_projected_operation_in(
    tx: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    projected: &str,
) -> hiroute_domain::PortResult<hiroute_domain::OperationV1> {
    let row = tx
        .query_one(
            &format!(
                "SELECT {} FROM json_populate_record(NULL::\"{schema}\".operations,$1::text::json)",
                records::OPERATION_COLUMNS
            ),
            &[&projected],
        )
        .await
        .map_err(sql::database)?;
    records::operation(&row)
}
