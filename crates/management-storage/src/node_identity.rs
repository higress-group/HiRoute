//! Preserve historical SQL identities while isolating certificate-authenticated
//! nodes in a namespace that no Kubernetes namespace could have used.
use hiroute_control_protocol::v1::InstanceIdentity;

pub(crate) const NODE_NAMESPACE: &str = "@hiroute-node";
pub(crate) const NODE_ACCOUNT: &str = "mtls";

pub(crate) fn valid_node_id(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub(crate) struct StoredNodeIdentity<'a> {
    pub namespace: &'static str,
    pub service_account: &'static str,
    pub pod_name: &'a str,
    pub pod_uid: &'a str,
    pub process_epoch: &'a str,
}

impl<'a> StoredNodeIdentity<'a> {
    pub fn new(identity: &'a InstanceIdentity) -> Option<Self> {
        if !valid_node_id(&identity.node_id)
            || identity.process_epoch.is_empty()
            || identity.process_epoch.len() > 256
            || identity.process_epoch.chars().any(char::is_control)
        {
            return None;
        }
        Some(Self {
            namespace: NODE_NAMESPACE,
            service_account: NODE_ACCOUNT,
            pod_name: &identity.node_id,
            pod_uid: &identity.node_id,
            process_epoch: &identity.process_epoch,
        })
    }
}

/// Keep the current process session shared-locked through the usage commit.
/// SyncConfig takes an exclusive row lock when it retires that process.
pub(crate) async fn require_live_session(
    tx: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    workspace: &str,
    epoch: &str,
    identity: &InstanceIdentity,
) -> Result<(), crate::PgError> {
    let stored = StoredNodeIdentity::new(identity).ok_or(crate::PgError::Permission)?;
    let row = tx
        .query_opt(
            &format!(
                "SELECT 1 FROM \"{schema}\".gateway_sync_sessions s
            JOIN \"{schema}\".gateway_sync_workspaces w USING(workspace_id,control_epoch)
            WHERE s.workspace_id=$1 AND s.control_epoch=$2 AND s.namespace=$3
              AND s.service_account=$4 AND s.pod_name=$5 AND s.pod_uid=$6
              AND s.process_epoch=$7 AND NOT s.superseded AND s.offered_revision IS NOT NULL
            FOR SHARE OF s,w"
            ),
            &[
                &workspace,
                &epoch,
                &stored.namespace,
                &stored.service_account,
                &stored.pod_name,
                &stored.pod_uid,
                &stored.process_epoch,
            ],
        )
        .await
        .map_err(crate::PgError::database)?;
    row.ok_or(crate::PgError::Permission)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_canonical_nodes_and_live_processes_enter_the_historical_key_space() {
        let identity = InstanceIdentity {
            node_id: "ab".repeat(32),
            process_epoch: "new-process".into(),
        };
        let stored = StoredNodeIdentity::new(&identity).unwrap();
        assert_eq!(stored.namespace, NODE_NAMESPACE);
        assert_eq!(stored.service_account, NODE_ACCOUNT);
        assert_eq!(stored.pod_uid, identity.node_id);
        assert_eq!(stored.pod_name, identity.node_id);
        for node in [
            "AB".repeat(32),
            "a".repeat(63),
            "g".repeat(64),
            "pod-uid".into(),
        ] {
            assert!(
                StoredNodeIdentity::new(&InstanceIdentity {
                    node_id: node,
                    ..identity.clone()
                })
                .is_none()
            );
        }
        for process in ["".into(), "bad\nprocess".into(), "a".repeat(257)] {
            assert!(
                StoredNodeIdentity::new(&InstanceIdentity {
                    process_epoch: process,
                    ..identity.clone()
                })
                .is_none()
            );
        }
    }
}
