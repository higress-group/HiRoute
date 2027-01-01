//! Workspace policy uses the same workspace lock as snapshot publication and sync.
use super::{PgControlRepository, records, sql::*};
use hiroute_domain::PortResult;

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
pub struct ContentCapturePolicy {
    pub enabled: bool,
    pub revision: u64,
}

fn decode(row: &tokio_postgres::Row) -> PortResult<ContentCapturePolicy> {
    Ok(ContentCapturePolicy {
        enabled: field(row, 0)?,
        revision: unsigned(field(row, 1)?)?,
    })
}

fn policy_query(schema: &str) -> String {
    format!(
        "SELECT e.recovery_ready AND COALESCE(w.content_capture_epoch = w.control_epoch, false),
                w.content_capture_revision, e.recovery_ready
         FROM \"{schema}\".gateway_sync_workspaces w
         JOIN \"{schema}\".gateway_control_epochs e USING (workspace_id, control_epoch)
         WHERE w.workspace_id = $1"
    )
}

impl PgControlRepository {
    pub fn content_capture_policy(&self) -> PortResult<ContentCapturePolicy> {
        let query = policy_query(self.schema());
        let workspace = self.workspace().to_string();
        self.run(move |pool| async move {
            let client = pool
                .get()
                .await
                .map_err(|_| unavailable("control.pg.acquire"))?;
            match client
                .query_opt(&query, &[&workspace])
                .await
                .map_err(database)?
            {
                Some(row) => decode(&row),
                None => Ok(ContentCapturePolicy {
                    enabled: false,
                    revision: 0,
                }),
            }
        })
    }

    /// A same-value write at the current revision is a no-op. The immediately
    /// preceding revision also succeeds if the requested change already landed.
    pub fn set_content_capture_policy(
        &self,
        expected_revision: u64,
        enabled: bool,
    ) -> PortResult<ContentCapturePolicy> {
        let schema = self.schema().to_owned();
        let workspace = self.workspace().to_string();
        self.run(move |pool| async move {
            let mut client = pool
                .get()
                .await
                .map_err(|_| unavailable("control.pg.acquire"))?;
            let tx = client.transaction().await.map_err(database)?;
            records::lock_workspace(&tx, &schema, &workspace).await?;
            let query = policy_query(&schema) + " FOR UPDATE OF w FOR SHARE OF e";
            let row = tx
                .query_opt(&query, &[&workspace])
                .await
                .map_err(database)?
                .ok_or_else(|| unavailable("content_capture.workspace_uninitialized"))?;
            if !field::<bool>(&row, 2)? {
                return Err(unavailable("content_capture.recovery_not_fenced"));
            }
            let current = decode(&row)?;
            if expected_revision != current.revision
                && !(current.enabled == enabled
                    && expected_revision.checked_add(1) == Some(current.revision))
            {
                return Err(conflict("content_capture.revision"));
            }
            let result = if current.enabled == enabled {
                current
            } else {
                let row = tx
                    .query_one(
                        &format!(
                            "UPDATE \"{schema}\".gateway_sync_workspaces
                         SET content_capture_epoch = CASE WHEN $2 THEN control_epoch ELSE NULL END,
                             content_capture_revision = content_capture_revision + 1,
                             material_revision = material_revision + 1
                         WHERE workspace_id = $1
                         RETURNING content_capture_revision"
                        ),
                        &[&workspace, &enabled],
                    )
                    .await
                    .map_err(database)?;
                ContentCapturePolicy {
                    enabled,
                    revision: unsigned(field(&row, 0)?)?,
                }
            };
            tx.commit().await.map_err(database)?;
            Ok(result)
        })
    }
}
