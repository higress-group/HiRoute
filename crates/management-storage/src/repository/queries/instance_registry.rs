//! Retirement fencing for T07's committed sync sessions.
use super::super::{PgControlRepository, sql::*};
use deadpool_postgres::Transaction;
use hiroute_control_protocol::v1::{BundleVersion, InstanceIdentity};
use hiroute_domain::{PortErrorCode, PortResult};

pub(crate) struct FencedSyncSession {
    pub control_epoch: String,
    pub offered: Option<u64>,
    pub offered_digest: Option<Vec<u8>>,
    pub confirmed: Option<u64>,
    pub confirmed_digest: Option<Vec<u8>>,
    pub delivered: u64,
    pub cleared: u64,
    pub reset: Option<u64>,
}

impl PgControlRepository {
    /// In the authenticated SyncConfig handler, call this before T07 changes a
    /// session. Use the returned server time for that write and commit both in
    /// the same READ COMMITTED transaction. On any error roll back the transaction.
    /// Retired sessions must outlive any request that could present that UID.
    pub(crate) async fn fence_sync_instance_with_session(
        &self,
        tx: &Transaction<'_>,
        identity: &InstanceIdentity,
        confirmed: Option<&BundleVersion>,
    ) -> PortResult<(u64, Option<FencedSyncSession>)> {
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
        let lock_stmt = tx
            .prepare_cached(
                "SELECT current_setting('transaction_isolation'), \
                 pg_advisory_xact_lock(hashtextextended($1, 0))",
            )
            .await
            .map_err(database)?;
        let lock = tx.query_one(&lock_stmt, &[&name]).await.map_err(database)?;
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
        let known_stmt = tx
            .prepare_cached(&format!(
                "SELECT s.superseded, s.last_contact_at_ms,
                    floor(extract(epoch FROM statement_timestamp()) * 1000)::bigint,
                    s.confirmed_revision::text, s.control_epoch, w.control_epoch,
                    s.offered_revision::text, s.offered_sha256, s.confirmed_sha256,
                    s.delivered_through::text, s.cleared_through::text, s.reset_through::text
                 FROM \"{schema}\".gateway_sync_workspaces w
                 LEFT JOIN {sessions} s ON s.workspace_id = w.workspace_id
                   AND s.namespace = $2 AND s.service_account = $3 AND s.pod_name = $4
                   AND s.pod_uid = $5 AND s.process_epoch = $6
                 WHERE w.workspace_id = $1"
            ))
            .await
            .map_err(database)?;
        let known = tx
            .query_opt(
                &known_stmt,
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
            let confirmed_revision = field::<Option<String>>(&known, 3)?
                .map(counter)
                .transpose()?;
            let control_epoch: String = field(&known, 4)?;
            if let Some(revision) = confirmed_revision {
                fence_confirmation(
                    confirmed,
                    &control_epoch,
                    revision,
                    &field::<String>(&known, 5)?,
                )?;
            }
            let session = FencedSyncSession {
                control_epoch,
                offered: field::<Option<String>>(&known, 6)?
                    .map(counter)
                    .transpose()?,
                offered_digest: field(&known, 7)?,
                confirmed: confirmed_revision,
                confirmed_digest: field(&known, 8)?,
                delivered: counter(field(&known, 9)?)?,
                cleared: counter(field(&known, 10)?)?,
                reset: field::<Option<String>>(&known, 11)?
                    .map(counter)
                    .transpose()?,
            };
            return Ok((timestamp, Some(session)));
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
        Ok((now, None))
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

#[cfg(test)]
mod tests {
    use super::*;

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
