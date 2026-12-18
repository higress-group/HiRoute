//! Visibility and retirement of T07's committed sync sessions.
use super::super::{PgControlRepository, sql::*};
use deadpool_postgres::Transaction;
use hiroute_control_protocol::v1::{BundleVersion, InstanceIdentity};
use hiroute_domain::{
    PortErrorCode, PortResult,
    sync_instance::{SyncInstanceStatus, SyncInstanceView},
};
use tokio_postgres::Row;

impl PgControlRepository {
    /// In the authenticated SyncConfig handler, call this before T07 changes a
    /// session. Use the returned server time for that write and commit both in
    /// the same READ COMMITTED transaction. On any error roll back the transaction.
    /// Retired sessions must outlive any request that could present that UID.
    pub async fn fence_sync_instance(
        &self,
        tx: &Transaction<'_>,
        identity: &InstanceIdentity,
        confirmed: Option<&BundleVersion>,
    ) -> PortResult<u64> {
        if [
            &identity.namespace,
            &identity.service_account,
            &identity.pod_name,
            &identity.pod_uid,
            &identity.process_epoch,
        ]
        .iter()
        .any(|field| field.is_empty())
        {
            return Err(invalid("sync_instance.identity"));
        }
        let workspace = self.workspace().as_str();
        if confirmed.is_some_and(|report| report.workspace_id != workspace) {
            return Err(error(
                PortErrorCode::PermissionDenied,
                "sync_instance.workspace",
            ));
        }
        let schema = self.schema();
        // Include the schema and use unambiguous tuple encoding. A hash collision
        // only serializes two names. The lock covers the first insert as well.
        let name = encode(&(schema, workspace, &identity.namespace, &identity.pod_name))?;
        let lock = tx
            .query_one(
                "SELECT current_setting('transaction_isolation'), \
                 pg_advisory_xact_lock(hashtextextended($1, 0))",
                &[&name],
            )
            .await
            .map_err(database)?;
        if !matches!(
            field::<String>(&lock, 0)?.as_str(),
            "read committed" | "read uncommitted"
        ) {
            // After waiting for a concurrent replacement we need a fresh snapshot.
            return Err(invalid("sync_instance.transaction_isolation"));
        }

        let sessions = format!("\"{schema}\".gateway_sync_sessions");
        // Steady-state sync is a primary-key lookup, independent of the number
        // of other Pods and retired processes. Only new sessions inspect lineage.
        let known = tx
            .query_opt(
                &format!(
                    "SELECT s.superseded, s.last_contact_at_ms,
                        floor(extract(epoch FROM statement_timestamp()) * 1000)::bigint,
                        s.confirmed_revision::text, s.control_epoch, w.control_epoch
                 FROM \"{schema}\".gateway_sync_workspaces w
                 LEFT JOIN {sessions} s ON s.workspace_id = w.workspace_id
                   AND s.namespace = $2 AND s.service_account = $3 AND s.pod_name = $4
                   AND s.pod_uid = $5 AND s.process_epoch = $6
                 WHERE w.workspace_id = $1"
                ),
                &[
                    &workspace,
                    &identity.namespace,
                    &identity.service_account,
                    &identity.pod_name,
                    &identity.pod_uid,
                    &identity.process_epoch,
                ],
            )
            .await
            .map_err(database)?
            .ok_or_else(|| error(PortErrorCode::NotFound, "sync_instance.workspace"))?;
        let now = unsigned(field(&known, 2)?)?;
        if let Some(timestamp) = known_contact(field(&known, 0)?, field(&known, 1)?, now)? {
            if let Some(revision) = field::<Option<String>>(&known, 3)? {
                fence_confirmation(
                    confirmed,
                    &field::<String>(&known, 4)?,
                    counter(revision)?,
                    &field::<String>(&known, 5)?,
                )?;
            }
            return Ok(timestamp);
        }

        // A new process within the current UID is a cold start. Any previous
        // incarnation of a different UID fences that UID, even for a process
        // epoch we have never seen. The fence also survives an SA change.
        let lineage = tx
            .query_one(
                &format!(
                    "SELECT live.pod_uid, live.service_account,
                        EXISTS (SELECT 1 FROM {sessions} retired
                                WHERE retired.workspace_id = $1 AND retired.namespace = $2
                                  AND retired.pod_name = $3 AND retired.pod_uid = $4
                                  AND retired.superseded)
                 FROM (VALUES (1)) AS seed(n)
                 LEFT JOIN {sessions} live ON live.workspace_id = $1
                   AND live.namespace = $2 AND live.pod_name = $3 AND NOT live.superseded"
                ),
                &[
                    &workspace,
                    &identity.namespace,
                    &identity.pod_name,
                    &identity.pod_uid,
                ],
            )
            .await
            .map_err(database)?;
        if replaces_session(
            identity,
            field::<Option<String>>(&lineage, 0)?.as_deref(),
            field::<Option<String>>(&lineage, 1)?.as_deref(),
            field(&lineage, 2)?,
        )? {
            tx.execute(
                &format!(
                    "UPDATE {sessions} SET superseded = true
                     WHERE workspace_id = $1 AND namespace = $2 AND pod_name = $3
                       AND NOT superseded"
                ),
                &[&workspace, &identity.namespace, &identity.pod_name],
            )
            .await
            .map_err(database)?;
        }
        Ok(now)
    }

    /// Read one statement snapshot for this workspace. The contact window is
    /// management policy. Expiry changes only the projected status.
    pub fn list_sync_instances(&self, contact_window_ms: u64) -> PortResult<Vec<SyncInstanceView>> {
        if contact_window_ms == 0 {
            return Err(invalid("sync_instance.contact_window"));
        }
        let schema = self.schema().to_owned();
        let workspace = self.workspace().to_string();
        self.run(move |pool| async move {
            let client = pool.get().await.map_err(|_| unavailable("sync_instance.pg.acquire"))?;
            let rows = client.query(
                &format!(
                    "SELECT s.namespace, s.service_account, s.pod_name, s.pod_uid, s.process_epoch,
                            w.control_epoch, w.active_bundle_revision::text,
                            s.control_epoch, s.confirmed_revision::text,
                            s.delivered_through::text, s.cleared_through::text, s.last_contact_at_ms,
                            floor(extract(epoch FROM statement_timestamp()) * 1000)::bigint
                     FROM \"{schema}\".gateway_sync_sessions s
                     JOIN \"{schema}\".gateway_sync_workspaces w USING (workspace_id)
                     WHERE s.workspace_id = $1 AND NOT s.superseded
                     ORDER BY s.namespace, s.pod_name"
                ),
                &[&workspace],
            ).await.map_err(database)?;
            rows.iter().map(|row| project(row, contact_window_ms)).collect()
        })
    }
}

fn known_contact(retired: Option<bool>, last: Option<i64>, now: u64) -> PortResult<Option<u64>> {
    match (retired, last) {
        (None, None) => Ok(None),
        (Some(true), _) => Err(conflict("sync_instance.retired")),
        (Some(false), Some(last)) => Ok(Some(now.max(unsigned(last)?))),
        _ => Err(corrupt("sync_instance.contact")),
    }
}

// Called only when the exact process key has never been registered. Old
// process history for a still-current UID cannot retire that UID itself.
fn replaces_session(
    incoming: &InstanceIdentity,
    current_uid: Option<&str>,
    current_account: Option<&str>,
    uid_has_retired_session: bool,
) -> PortResult<bool> {
    if current_uid == Some(&incoming.pod_uid) {
        if current_account != Some(&incoming.service_account) {
            return Err(conflict("sync_instance.service_account"));
        }
    } else if uid_has_retired_session {
        return Err(conflict("sync_instance.retired"));
    }
    Ok(current_uid.is_some())
}

// Compare only against already committed T07 progress. The T07 writer
// verifies the offer, digest and recovery transition before accepting an ACK.
fn fence_confirmation(
    reported: Option<&BundleVersion>,
    session_epoch: &str,
    confirmed_revision: u64,
    target_epoch: &str,
) -> PortResult<()> {
    let current = reported.is_some_and(|version| {
        if version.control_epoch == session_epoch {
            version.bundle_revision >= confirmed_revision
        } else {
            version.control_epoch == target_epoch
        }
    });
    if current {
        Ok(())
    } else {
        Err(conflict("sync_instance.late_confirmation"))
    }
}

fn counter(value: String) -> PortResult<u64> {
    value.parse().map_err(|_| corrupt("sync_instance.counter"))
}

fn status(now: u64, contact: u64, window: u64, confirmed: Option<u64>) -> SyncInstanceStatus {
    if now.saturating_sub(contact) > window {
        SyncInstanceStatus::Unknown
    } else if confirmed.is_none() {
        SyncInstanceStatus::Unconfirmed
    } else {
        SyncInstanceStatus::Contacted
    }
}

fn project(row: &Row, window: u64) -> PortResult<SyncInstanceView> {
    let confirmed = field::<Option<String>>(row, 8)?.map(counter).transpose()?;
    let contact = unsigned(field(row, 11)?)?;
    let now = unsigned(field(row, 12)?)?;
    Ok(SyncInstanceView {
        namespace: field(row, 0)?,
        service_account: field(row, 1)?,
        pod_name: field(row, 2)?,
        pod_uid: field(row, 3)?,
        process_epoch: field(row, 4)?,
        target_control_epoch: field(row, 5)?,
        target_revision: field::<Option<String>>(row, 6)?.map(counter).transpose()?,
        control_epoch: field(row, 7)?,
        confirmed_revision: confirmed,
        delivered_through: counter(field(row, 9)?)?,
        cleared_through: counter(field(row, 10)?)?,
        last_contact_at_ms: contact,
        status: status(now, contact, window, confirmed),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_boundary_and_unconfirmed_sessions() {
        assert_eq!(status(110, 100, 10, None), SyncInstanceStatus::Unconfirmed);
        assert_eq!(status(110, 100, 10, Some(1)), SyncInstanceStatus::Contacted);
        assert_eq!(status(111, 100, 10, Some(1)), SyncInstanceStatus::Unknown);
        assert_eq!(status(111, 100, 10, None), SyncInstanceStatus::Unknown);
        assert_eq!(status(99, 100, 10, Some(1)), SyncInstanceStatus::Contacted);
    }

    #[test]
    fn only_a_current_session_can_renew_contact() {
        assert_eq!(known_contact(None, None, 500).unwrap(), None);
        assert_eq!(
            known_contact(Some(false), Some(300), 500).unwrap(),
            Some(500)
        );
        assert_eq!(
            known_contact(Some(false), Some(600), 500).unwrap(),
            Some(600)
        );
        assert_eq!(
            known_contact(Some(true), Some(300), 500).unwrap_err().code,
            PortErrorCode::Conflict
        );
        assert!(known_contact(Some(false), Some(-1), 500).is_err());
    }

    #[test]
    fn delayed_confirmation_cannot_rewind_a_session_or_reopen_a_previous_epoch() {
        let v1 = BundleVersion {
            control_epoch: "old".into(),
            bundle_revision: 1,
            ..Default::default()
        };
        let v2 = BundleVersion {
            bundle_revision: 2,
            ..v1.clone()
        };
        let recovered = BundleVersion {
            control_epoch: "recovery".into(),
            ..v1.clone()
        };
        assert!(fence_confirmation(None, "old", 2, "old").is_err());
        assert!(fence_confirmation(Some(&v1), "old", 2, "old").is_err());
        assert!(fence_confirmation(Some(&v2), "old", 2, "old").is_ok());
        assert!(fence_confirmation(Some(&v2), "old", 2, "recovery").is_ok());
        assert!(fence_confirmation(Some(&recovered), "old", 2, "recovery").is_ok());
        assert!(fence_confirmation(Some(&v2), "recovery", 1, "recovery").is_err());
    }

    #[test]
    fn a_retired_uid_cannot_return_with_a_fresh_process_epoch() {
        let caller = InstanceIdentity {
            pod_uid: "b".into(),
            service_account: "gateway".into(),
            ..Default::default()
        };
        assert!(!replaces_session(&caller, None, None, false).unwrap());
        assert!(replaces_session(&caller, Some("a"), Some("gateway"), false).unwrap());
        assert!(replaces_session(&caller, Some("c"), Some("gateway"), true).is_err());
        assert!(replaces_session(&caller, None, None, true).is_err());
        // Restart after two or more rotations within the same current UID.
        assert!(replaces_session(&caller, Some("b"), Some("gateway"), true).unwrap());
        assert!(replaces_session(&caller, Some("b"), Some("different"), false).is_err());
    }

    #[test]
    fn revisions_preserve_the_protocol_uint64_range() {
        assert_eq!(counter(u64::MAX.to_string()).unwrap(), u64::MAX);
        assert!(counter("18446744073709551616".into()).is_err());
    }
}
