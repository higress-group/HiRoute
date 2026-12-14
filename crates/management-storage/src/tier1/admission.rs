use hiroute_control_protocol::v1::InstanceIdentity;
use tokio_postgres::Transaction;

use super::ReportError;

#[derive(Clone, Copy)]
pub(super) enum SessionFence {
    RecoveryOnly,
    Required,
}

/// Hold the serving epoch and the required confirmed process session through
/// the same COMMIT that authorizes a durable receipt.
pub(super) async fn require_instance(
    tx: &Transaction<'_>,
    schema: &str,
    workspace: &str,
    epoch: &str,
    instance: Option<&InstanceIdentity>,
    session_fence: SessionFence,
) -> Result<(), ReportError> {
    let generation = tx
        .query_opt(
            &format!(
                "SELECT e.recovery_ready,e.previous_control_epoch \
                 FROM \"{schema}\".gateway_sync_workspaces w \
                 JOIN \"{schema}\".gateway_control_epochs e USING(workspace_id,control_epoch) \
                 WHERE w.workspace_id=$1 AND w.control_epoch=$2 FOR SHARE OF w,e"
            ),
            &[&workspace, &epoch],
        )
        .await?
        .ok_or(ReportError::WrongScope)?;
    if !generation.get::<_, bool>(0) {
        return Err(ReportError::WrongScope);
    }
    if matches!(session_fence, SessionFence::RecoveryOnly)
        && generation.get::<_, Option<String>>(1).is_none()
    {
        return Ok(());
    }
    let instance = instance.ok_or(ReportError::WrongScope)?;
    // The confirmed bundle can precede a newer publication. Its immutable
    // persisted identity proves this process installed the restored generation.
    let session = tx
        .query_opt(
            &format!(
                "SELECT 1 FROM \"{schema}\".gateway_sync_sessions s \
                 JOIN \"{schema}\".gateway_bundle_versions b \
                   ON b.workspace_id=s.workspace_id AND b.control_epoch=s.control_epoch \
                  AND b.bundle_revision=s.confirmed_revision AND b.bundle_sha256=s.confirmed_sha256 \
                 WHERE s.workspace_id=$1 AND s.control_epoch=$2 \
                   AND s.namespace=$3 AND s.service_account=$4 AND s.pod_name=$5 \
                   AND s.pod_uid=$6 AND s.process_epoch=$7 \
                   AND NOT s.superseded AND s.reset_through IS NULL FOR SHARE OF s"
            ),
            &[
                &workspace,
                &epoch,
                &instance.namespace,
                &instance.service_account,
                &instance.pod_name,
                &instance.pod_uid,
                &instance.process_epoch,
            ],
        )
        .await?;
    session.ok_or(ReportError::WrongScope)?;
    Ok(())
}
