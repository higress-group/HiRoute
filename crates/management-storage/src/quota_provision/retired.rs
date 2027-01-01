//! Read existing, consumed authority for retiring expired Redis ledger state.
use super::*;
use deadpool_postgres::Transaction;

impl PgPool {
    /// Return a bounded, ordered page of candidate IDs, never issuance authority.
    /// The caller must still obtain a fresh retired claim for every Redis page.
    pub async fn retired_quota_candidates(
        &self,
        workspace: &WorkspaceId,
        redis_target: &str,
        redis_prefix: &str,
        after: Option<&str>,
    ) -> Result<Vec<String>, QuotaProvisionError> {
        self.retired_candidates_in(workspace, redis_target, redis_prefix, after, false)
            .await
    }

    /// Read-only maintenance discovery using the existing Management identity.
    /// No financial role or new permission is acquired by this entry point.
    pub async fn managed_retired_quota_candidates(
        &self,
        workspace: &WorkspaceId,
        redis_target: &str,
        redis_prefix: &str,
        after: Option<&str>,
    ) -> Result<Vec<String>, QuotaProvisionError> {
        tokio::time::timeout(
            Duration::from_millis(self.config.statement_timeout_ms),
            self.retired_candidates_in(workspace, redis_target, redis_prefix, after, true),
        )
        .await
        .map_err(|_| QuotaProvisionError::Unavailable)?
    }

    async fn retired_candidates_in(
        &self,
        workspace: &WorkspaceId,
        redis_target: &str,
        redis_prefix: &str,
        after: Option<&str>,
        managed: bool,
    ) -> Result<Vec<String>, QuotaProvisionError> {
        use QuotaProvisionError as Error;
        if !valid_text(redis_target) || !valid_text(redis_prefix) {
            return Err(Error::InvalidGrant);
        }
        if managed {
            self.probe().await.map_err(pg_error)?;
        }
        let mut client = self.get().await.map_err(|_| Error::Unavailable)?;
        let mut transaction = client.build_transaction().read_only(managed);
        if managed {
            transaction =
                transaction.isolation_level(tokio_postgres::IsolationLevel::RepeatableRead);
        }
        let tx = transaction.start().await.map_err(|_| Error::Unavailable)?;
        let schema = &self.config.schema;
        let companion = companion_schema(schema);
        let epoch = if managed {
            Some(managed_admission(&tx, schema, &companion, workspace).await?)
        } else {
            install::require_schema(&tx, schema, &companion).await?;
            let admission = tx
                .query_one(
                    &format!(
                        r#"SELECT provisioner_role=session_user::text,
                    (SELECT datconnlimit<>0 FROM pg_database WHERE datname=current_database())
                    FROM "{companion}".quota_provision_meta WHERE singleton"#
                    ),
                    &[],
                )
                .await
                .map_err(|_| Error::Schema)?;
            if !admission.try_get::<_, bool>(0).map_err(|_| Error::Schema)? {
                return Err(Error::Permission);
            }
            if !admission.try_get::<_, bool>(1).map_err(|_| Error::Schema)? {
                return Err(Error::RecoveryRequired);
            }
            None
        };
        let epoch_filter = if managed {
            "grant_json::json->>'control_epoch'=$5".to_owned()
        } else {
            format!(
                r#""{companion}".quota_retired_workspace($1,grant_json::json->>'control_epoch') AND $5::text IS NULL"#
            )
        };
        // Only return identifiers. Grant validation, including digest, immutable
        // address and current definition, stays in claim_quota_provision_in.
        // An invalid expiry never authorizes a ledger operation.
        let rows = tx
            .query(
                &format!(
                    r#"SELECT grant_id FROM "{companion}".quota_provision_grants
                WHERE workspace_id=$1 AND redis_target=$2 AND redis_prefix=$3
                  AND claimed AND ($4::text IS NULL OR grant_id > $4)
                  AND CASE WHEN grant_json IS JSON OBJECT THEN
                    CASE WHEN (grant_json::json->>'expires_at_unix_ms') ~ '^[0-9]{{1,16}}$'
                        THEN (grant_json::json->>'expires_at_unix_ms')::bigint
                             <= floor(extract(epoch FROM statement_timestamp())*1000)::bigint
                        ELSE false END
                    AND {epoch_filter}
                  ELSE false END
                ORDER BY grant_id LIMIT 32"#
                ),
                &[
                    &workspace.as_str(),
                    &redis_target,
                    &redis_prefix,
                    &after,
                    &epoch,
                ],
            )
            .await
            .map_err(|_| Error::Unavailable)?;
        tx.commit().await.map_err(|_| Error::Unavailable)?;
        rows.into_iter()
            .map(|row| row.try_get(0).map_err(|_| Error::Schema))
            .collect()
    }

    /// Verify an already claimed, expired grant in the current
    /// control epoch. This never registers, claims or changes a grant. The
    /// returned original expiry must also be checked against Redis server time
    /// and its terminal-state retention window before Redis cleanup.
    pub async fn retired_quota_provision(
        &self,
        workspace: &WorkspaceId,
        grant_id: &str,
        redis_target: &str,
        redis_prefix: &str,
    ) -> Result<QuotaProvisionClaim, QuotaProvisionError> {
        if !valid_text(grant_id) || !valid_text(redis_target) || !valid_text(redis_prefix) {
            return Err(QuotaProvisionError::InvalidGrant);
        }
        tokio::time::timeout(
            Duration::from_millis(self.config.statement_timeout_ms),
            self.claim_quota_provision_in(
                workspace,
                grant_id,
                redis_target,
                redis_prefix,
                ClaimMode::Retired,
            ),
        )
        .await
        .map_err(|_| QuotaProvisionError::Unavailable)?
    }

    /// Verify immutable, consumed authority without locking or updating a grant.
    pub async fn managed_retired_quota_provision(
        &self,
        workspace: &WorkspaceId,
        grant_id: &str,
        redis_target: &str,
        redis_prefix: &str,
    ) -> Result<QuotaProvisionClaim, QuotaProvisionError> {
        if !valid_text(grant_id) || !valid_text(redis_target) || !valid_text(redis_prefix) {
            return Err(QuotaProvisionError::InvalidGrant);
        }
        tokio::time::timeout(
            Duration::from_millis(self.config.statement_timeout_ms),
            self.claim_quota_provision_in(
                workspace,
                grant_id,
                redis_target,
                redis_prefix,
                ClaimMode::ManagedRetired,
            ),
        )
        .await
        .map_err(|_| QuotaProvisionError::Unavailable)?
    }
}

fn pg_error(error: crate::PgError) -> QuotaProvisionError {
    match error {
        crate::PgError::Permission | crate::PgError::Authentication => {
            QuotaProvisionError::Permission
        }
        crate::PgError::Schema | crate::PgError::UnsupportedServer => QuotaProvisionError::Schema,
        _ => QuotaProvisionError::Unavailable,
    }
}

pub(super) async fn managed_admission(
    tx: &Transaction<'_>,
    schema: &str,
    companion: &str,
    workspace: &WorkspaceId,
) -> Result<String, QuotaProvisionError> {
    use QuotaProvisionError as Error;
    // The installed Management reader has SELECT columns only. Reject financial
    // identities here; their original entry points retain their own admission.
    let financial: bool = tx.query_one(
        "SELECT has_any_column_privilege(current_user,$1,'INSERT, UPDATE') OR has_table_privilege(current_user,$1,'DELETE, TRUNCATE')",
        &[&format!("{companion}.quota_provision_grants")],
    ).await.map_err(|_| Error::Permission)?.try_get(0).map_err(|_| Error::Schema)?;
    if financial {
        return Err(Error::Permission);
    }
    // The reader cannot access companion metadata. Check the immutable grant
    // trigger through public catalogs before relying on a consumed row.
    let immutable: bool = tx.query_one(
        "SELECT EXISTS(SELECT 1 FROM pg_trigger t JOIN pg_class c ON c.oid=t.tgrelid JOIN pg_namespace n ON n.oid=c.relnamespace JOIN pg_proc p ON p.oid=t.tgfoid JOIN pg_namespace pn ON pn.oid=p.pronamespace WHERE n.nspname=$1 AND c.relname='quota_provision_grants' AND t.tgname='quota_provision_immutable' AND t.tgenabled='O' AND t.tgtype=27 AND NOT t.tgisinternal AND pn.nspname=$1 AND p.proname='quota_provision_immutable')",
        &[&companion],
    ).await.map_err(|_| Error::Schema)?.try_get(0).map_err(|_| Error::Schema)?;
    if !immutable {
        return Err(Error::Schema);
    }
    let row = tx.query_opt(&format!(r#"SELECT w.control_epoch,e.recovery_ready,
        EXISTS(SELECT 1 FROM "{schema}".writer_claim WHERE workspace_id=$1)
        OR EXISTS(SELECT 1 FROM "{schema}".operations WHERE workspace_id=$1 AND finalization_pending),
        (SELECT datconnlimit<>0 FROM pg_database WHERE datname=current_database()),
        (SELECT freeze_id IS NULL AND previous_connection_limit IS NULL
           FROM "{schema}".management_backup_gate WHERE singleton)
        FROM "{schema}".gateway_sync_workspaces w
        JOIN "{schema}".gateway_control_epochs e USING(workspace_id,control_epoch)
        WHERE w.workspace_id=$1"#), &[&workspace.as_str()])
        .await.map_err(|_| Error::Unavailable)?.ok_or(Error::MissingAuthority)?;
    if !row.try_get::<_, bool>(1).map_err(|_| Error::Schema)?
        || row.try_get::<_, bool>(2).map_err(|_| Error::Schema)?
        || !row.try_get::<_, bool>(3).map_err(|_| Error::Schema)?
        || !row.try_get::<_, bool>(4).map_err(|_| Error::Schema)?
    {
        return Err(Error::RecoveryRequired);
    }
    row.try_get(0).map_err(|_| Error::Schema)
}

pub(super) async fn require_workspace(
    tx: &Transaction<'_>,
    companion: &str,
    workspace: &WorkspaceId,
    control_epoch: &str,
) -> Result<(), QuotaProvisionError> {
    let valid: bool = tx
        .query_one(
            &format!("SELECT \"{companion}\".quota_retired_workspace($1,$2) AND (SELECT datconnlimit <> 0 FROM pg_database WHERE datname=current_database())"),
            &[&workspace.as_str(), &control_epoch],
        )
        .await
        .map_err(|error| match error.code() {
            Some(code) if *code == tokio_postgres::error::SqlState::UNDEFINED_FUNCTION => {
                QuotaProvisionError::Schema
            }
            Some(code) if *code == tokio_postgres::error::SqlState::INSUFFICIENT_PRIVILEGE => {
                QuotaProvisionError::Permission
            }
            _ => QuotaProvisionError::Unavailable,
        })?
        .try_get(0)
        .map_err(|_| QuotaProvisionError::Schema)?;
    if !valid {
        return Err(QuotaProvisionError::MissingAuthority);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retirement_requires_consumed_authority_at_the_original_expiry() {
        for (claimed, now, accepted) in [
            (false, 9, false),
            (false, 10, false),
            (false, 11, false),
            (true, 9, false),
            (true, 10, true),
            (true, 11, true),
        ] {
            for mode in [ClaimMode::Retired, ClaimMode::ManagedRetired] {
                assert_eq!(mode.validate_period(claimed, now, 10).is_ok(), accepted);
            }
        }
    }

    #[test]
    fn normal_claims_still_refuse_expiry_even_after_consumption() {
        for claimed in [false, true] {
            assert!(ClaimMode::Opening.validate_period(claimed, 9, 10).is_ok());
            for now in [10, 11] {
                assert!(
                    ClaimMode::Opening
                        .validate_period(claimed, now, 10)
                        .is_err()
                );
            }
        }
    }
}
