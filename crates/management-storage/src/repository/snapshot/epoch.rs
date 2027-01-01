//! Read-only deployment discovery of the durable Gateway accounting generation.
use crate::{PgError, PgPool};

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct GatewayEpochStatus {
    pub workspace_id: String,
    pub control_epoch: Option<String>,
    pub recovery_ready: bool,
}

impl PgPool {
    /// Discover an existing epoch with the ordinary management runtime identity.
    /// This never creates a workspace, rotates an epoch or opens recovery admission.
    pub async fn gateway_epoch(&self, workspace: &str) -> Result<GatewayEpochStatus, PgError> {
        let workspace =
            hiroute_domain::WorkspaceId::parse(workspace).map_err(|_| PgError::Configuration)?;
        let mut client = self.get().await?;
        let tx = client
            .build_transaction()
            .read_only(true)
            .start()
            .await
            .map_err(PgError::database)?;
        self.check_runtime_role(&tx).await?;
        let schema = &self.config.schema;
        super::schema::require(&tx, schema).await?;
        let row = tx
            .query_opt(
                &format!(
                    "SELECT w.control_epoch,e.recovery_ready FROM \"{schema}\".gateway_sync_workspaces w \
                     JOIN \"{schema}\".gateway_control_epochs e USING(workspace_id,control_epoch) \
                     WHERE w.workspace_id=$1"
                ),
                &[&workspace.as_str()],
            )
            .await
            .map_err(PgError::database)?;
        let (control_epoch, recovery_ready) = match row {
            Some(row) => (
                Some(row.try_get(0).map_err(|_| PgError::Schema)?),
                row.try_get(1).map_err(|_| PgError::Schema)?,
            ),
            None => (None, false),
        };
        tx.commit().await.map_err(PgError::database)?;
        Ok(GatewayEpochStatus {
            workspace_id: workspace.to_string(),
            control_epoch,
            recovery_ready,
        })
    }
}
