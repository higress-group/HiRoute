//! Workspace policy uses the same workspace lock as snapshot publication and sync.
use super::{PgControlRepository, records, sql::*};
use hiroute_control_protocol::upstream_capture::UpstreamCaptureLimits;
use hiroute_domain::PortResult;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct UpstreamCapturePolicy {
    pub enabled: bool,
    pub revision: u64,
    pub limits: UpstreamCaptureLimits,
}

pub(super) fn limits(
    row: &tokio_postgres::Row,
    request: usize,
    response: usize,
) -> PortResult<UpstreamCaptureLimits> {
    UpstreamCaptureLimits::new(
        field::<i32>(row, request)? as u32,
        field::<i32>(row, response)? as u32,
    )
    .ok_or_else(|| corrupt("upstream_capture.limits"))
}

fn decode(row: &tokio_postgres::Row) -> PortResult<UpstreamCapturePolicy> {
    Ok(UpstreamCapturePolicy {
        enabled: field(row, 0)?,
        revision: unsigned(field(row, 1)?)?,
        limits: limits(row, 3, 4)?,
    })
}

fn policy_query(schema: &str) -> String {
    format!(
        "SELECT e.recovery_ready AND COALESCE(w.upstream_capture_epoch = w.control_epoch, false),
                w.upstream_capture_revision, e.recovery_ready,
                w.upstream_capture_request_kib, w.upstream_capture_response_kib
         FROM \"{schema}\".gateway_sync_workspaces w
         JOIN \"{schema}\".gateway_control_epochs e USING (workspace_id, control_epoch)
         WHERE w.workspace_id = $1"
    )
}

impl PgControlRepository {
    pub fn upstream_capture_policy(&self) -> PortResult<UpstreamCapturePolicy> {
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
                None => Ok(UpstreamCapturePolicy::default()),
            }
        })
    }

    /// A same-value write at the current revision is a no-op. The immediately
    /// preceding revision also succeeds if the requested change already landed.
    pub fn set_upstream_capture_policy(
        &self,
        expected_revision: u64,
        enabled: bool,
    ) -> PortResult<UpstreamCapturePolicy> {
        self.set_upstream_capture_policy_with_limits(expected_revision, enabled, None)
    }

    pub fn set_upstream_capture_policy_with_limits(
        &self,
        expected_revision: u64,
        enabled: bool,
        requested_limits: Option<UpstreamCaptureLimits>,
    ) -> PortResult<UpstreamCapturePolicy> {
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
                .ok_or_else(|| unavailable("upstream_capture.workspace_uninitialized"))?;
            if !field::<bool>(&row, 2)? {
                return Err(unavailable("upstream_capture.recovery_not_fenced"));
            }
            let current = decode(&row)?;
            let limits = requested_limits.unwrap_or(current.limits);
            let same_value = current.enabled == enabled && current.limits == limits;
            if expected_revision != current.revision
                && !(same_value && expected_revision.checked_add(1) == Some(current.revision))
            {
                return Err(conflict("upstream_capture.revision"));
            }
            let result = if same_value {
                current
            } else {
                let row = tx
                    .query_one(
                        &format!(
                            "UPDATE \"{schema}\".gateway_sync_workspaces
                         SET upstream_capture_epoch = CASE WHEN $2 THEN control_epoch ELSE NULL END,
                             upstream_capture_request_kib = $3,
                             upstream_capture_response_kib = $4,
                             upstream_capture_revision = upstream_capture_revision + 1,
                             material_revision = material_revision + 1
                         WHERE workspace_id = $1
                         RETURNING upstream_capture_revision"
                        ),
                        &[
                            &workspace,
                            &enabled,
                            &(limits.request_kib() as i32),
                            &(limits.response_kib() as i32),
                        ],
                    )
                    .await
                    .map_err(database)?;
                UpstreamCapturePolicy {
                    enabled,
                    revision: unsigned(field(&row, 0)?)?,
                    limits,
                }
            };
            tx.commit().await.map_err(database)?;
            Ok(result)
        })
    }
}
