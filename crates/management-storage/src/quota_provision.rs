//! Explicit management authority for opening a T29 ledger exactly once.
//!
//! T92 persists definitions, while a separately privileged issuer supplies the
//! period and opening balance in this companion store. Claiming authority is
//! committed before Redis is contacted. A repeated claim only permits checking
//! the existing Redis ledger, including after a missing COMMIT acknowledgement.
use crate::{PgPool, config::identifier};
use hiroute_control_protocol::snapshots::KeySpendingBudgetV1;
use hiroute_domain::{CanonicalDigest, KeyBudgetDefinitionV1, MAX_KEY_BUDGET_MICROS, WorkspaceId};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::time::Duration;

mod fresh;
pub(crate) mod read_install;
pub use fresh::{QuotaAuthorizationReceipt, QuotaBudgetWitness};
pub(crate) mod install;
mod retired;

#[derive(Clone, Copy)]
enum ClaimMode {
    Opening,
    Retired,
    ManagedRetired,
}

impl ClaimMode {
    fn validate_period(
        self,
        claimed: bool,
        now: u64,
        expires_at: u64,
    ) -> Result<(), QuotaProvisionError> {
        match self {
            Self::Opening if now < expires_at => Ok(()),
            Self::Retired | Self::ManagedRetired if claimed && now >= expires_at => Ok(()),
            _ => Err(QuotaProvisionError::InvalidGrant),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QuotaProvisionGrant {
    pub grant_id: String,
    pub workspace_id: WorkspaceId,
    pub control_epoch: String,
    pub budget_id: String,
    pub definition_digest: CanonicalDigest,
    pub definition_owner_operation_id: String,
    pub period_id: String,
    pub budget_epoch: u64,
    pub expires_at_unix_ms: u64,
    /// A trusted issuer must supply this amount explicitly, even when zero.
    pub opening_micros: u64,
    /// Literal credential-free endpoint from the selected RedisConfig, including DB.
    pub redis_target: String,
    pub redis_prefix: String,
}

#[non_exhaustive]
pub struct QuotaProvisionClaim {
    pub budget: KeySpendingBudgetV1,
    pub control_epoch: String,
    pub opening_micros: u64,
    pub grant_digest: String,
    pub first_use: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, thiserror::Error)]
#[serde(rename_all = "snake_case")]
pub enum QuotaProvisionError {
    #[error("invalid quota provision input")]
    InvalidGrant,
    #[error("trusted quota provision authority is missing")]
    MissingAuthority,
    #[error("quota provision definition is stale or corrupt")]
    StaleDefinition,
    #[error("quota provision requires completed configuration recovery")]
    RecoveryRequired,
    #[error("quota provision schema is absent or incompatible")]
    Schema,
    #[error("quota provision permission denied")]
    Permission,
    #[error("quota provision PostgreSQL operation unavailable or unacknowledged")]
    Unavailable,
}

/// Separate schema prevents T92's default runtime DML grants from minting credit.
pub fn companion_schema(control_schema: &str) -> String {
    format!(
        "hiroute_quota_{}",
        &format!("{:x}", Sha256::digest(control_schema))[..32]
    )
}

fn valid_text(value: &str) -> bool {
    !value.is_empty() && value.len() <= 256 && !value.chars().any(char::is_control)
}

impl QuotaProvisionGrant {
    pub(crate) fn execution_budget(
        &self,
        definition_json: &str,
        stored_digest: &str,
        owner_operation_id: &str,
    ) -> Result<KeySpendingBudgetV1, QuotaProvisionError> {
        let stale = QuotaProvisionError::StaleDefinition;
        let definition: KeyBudgetDefinitionV1 =
            serde_json::from_str(definition_json).map_err(|_| stale)?;
        definition.validate().map_err(|_| stale)?;
        let digest = CanonicalDigest::of(&definition).map_err(|_| stale)?;
        if definition.budget_id != self.budget_id
            || digest != self.definition_digest
            || digest.as_str() != stored_digest
            || self.definition_owner_operation_id != owner_operation_id
        {
            return Err(stale);
        }
        Ok(KeySpendingBudgetV1 {
            definition,
            period_id: self.period_id.clone(),
            budget_epoch: self.budget_epoch,
            expires_at_unix_ms: self.expires_at_unix_ms,
        })
    }

    pub fn validate(&self) -> Result<(), QuotaProvisionError> {
        if [
            &self.grant_id,
            &self.control_epoch,
            &self.budget_id,
            &self.definition_owner_operation_id,
            &self.period_id,
            &self.redis_target,
        ]
        .into_iter()
        .any(|value| !valid_text(value))
            || self.budget_epoch == 0
            || self.expires_at_unix_ms == 0
            || self.expires_at_unix_ms > 9_007_199_254_740_991
            || self.opening_micros > MAX_KEY_BUDGET_MICROS
            || !valid_text(&self.redis_prefix)
            || !self.redis_prefix.ends_with(':')
            || self.redis_prefix.contains(['*', '?', '[', ']'])
        {
            return Err(QuotaProvisionError::InvalidGrant);
        }
        Ok(())
    }
}

impl PgPool {
    /// Consume a pre-authorized grant. Returning `first_use=false` never grants
    /// permission to create a missing Redis account. No automatic retry occurs.
    pub async fn claim_quota_provision(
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
                ClaimMode::Opening,
            ),
        )
        .await
        .map_err(|_| QuotaProvisionError::Unavailable)?
    }

    async fn claim_quota_provision_in(
        &self,
        workspace: &WorkspaceId,
        grant_id: &str,
        redis_target: &str,
        redis_prefix: &str,
        mode: ClaimMode,
    ) -> Result<QuotaProvisionClaim, QuotaProvisionError> {
        use QuotaProvisionError as Error;
        self.probe().await.map_err(|error| match error {
            crate::PgError::Permission | crate::PgError::Authentication => Error::Permission,
            crate::PgError::Schema | crate::PgError::UnsupportedServer => Error::Schema,
            _ => Error::Unavailable,
        })?;
        let mut client = self.get().await.map_err(|_| Error::Unavailable)?;
        let managed = matches!(mode, ClaimMode::ManagedRetired);
        let mut transaction = client.build_transaction().read_only(managed);
        if managed {
            transaction =
                transaction.isolation_level(tokio_postgres::IsolationLevel::RepeatableRead);
        }
        let tx = transaction.start().await.map_err(|_| Error::Unavailable)?;
        let schema = &self.config.schema;
        let companion = companion_schema(schema);
        let managed_epoch = if managed {
            Some(retired::managed_admission(&tx, schema, &companion, workspace).await?)
        } else {
            install::require_schema(&tx, schema, &companion).await?;
            // Serialize with every T92 configuration writer and compensation path.
            let locked = tx
                .query_one(
                    &format!("SELECT \"{companion}\".quota_lock_workspace($1)"),
                    &[&workspace.as_str()],
                )
                .await
                .map_err(|_| Error::Unavailable)?;
            if !locked.try_get::<_, bool>(0).map_err(|_| Error::Schema)? {
                return Err(Error::MissingAuthority);
            }
            None
        };
        let recovering = tx
            .query_one(
                &format!(
                    "SELECT EXISTS(SELECT 1 FROM \"{schema}\".writer_claim WHERE workspace_id=$1)"
                ),
                &[&workspace.as_str()],
            )
            .await
            .map_err(|_| Error::Unavailable)?;
        if recovering
            .try_get::<_, bool>(0)
            .map_err(|_| Error::Schema)?
        {
            return Err(Error::RecoveryRequired);
        }
        let grant_lock = if managed { "" } else { " FOR UPDATE" };
        let row = tx.query_opt(
            &format!("SELECT grant_json,grant_digest,claimed,workspace_id,redis_target,redis_prefix,ledger_address FROM \"{companion}\".quota_provision_grants WHERE grant_id=$1{grant_lock}"),
            &[&grant_id],
        ).await.map_err(|_| Error::Unavailable)?.ok_or(Error::MissingAuthority)?;
        let encoded: String = row.try_get(0).map_err(|_| Error::InvalidGrant)?;
        let grant: QuotaProvisionGrant =
            serde_json::from_str(&encoded).map_err(|_| Error::InvalidGrant)?;
        grant.validate()?;
        let grant_digest = CanonicalDigest::of(&grant).map_err(|_| Error::InvalidGrant)?;
        let stored_digest: String = row.try_get(1).map_err(|_| Error::InvalidGrant)?;
        let stored_workspace: String = row.try_get(3).map_err(|_| Error::InvalidGrant)?;
        let stored_target: String = row.try_get(4).map_err(|_| Error::InvalidGrant)?;
        let stored_prefix: String = row.try_get(5).map_err(|_| Error::InvalidGrant)?;
        if grant.grant_id != grant_id
            || grant.workspace_id != *workspace
            || stored_workspace != workspace.as_str()
            || grant.redis_target != redis_target
            || stored_target != redis_target
            || grant.redis_prefix != redis_prefix
            || stored_prefix != redis_prefix
            || stored_digest != grant_digest.as_str()
        {
            return Err(Error::InvalidGrant);
        }
        let definition = tx.query_opt(
            &format!("SELECT d.definition_json,d.definition_digest,d.owner_operation_id,o.state,o.finalization_pending FROM \"{schema}\".key_budget_definitions d JOIN \"{schema}\".operations o ON o.operation_id=d.owner_operation_id AND o.workspace_id=d.workspace_id WHERE d.workspace_id=$1 AND d.budget_id=$2"),
            &[&workspace.as_str(), &grant.budget_id],
        ).await.map_err(|_| Error::Unavailable)?.ok_or(Error::StaleDefinition)?;
        let budget = grant.execution_budget(
            definition.try_get(0).map_err(|_| Error::StaleDefinition)?,
            definition.try_get(1).map_err(|_| Error::StaleDefinition)?,
            definition.try_get(2).map_err(|_| Error::StaleDefinition)?,
        )?;
        if definition
            .try_get::<_, String>(3)
            .map_err(|_| Error::RecoveryRequired)?
            != "succeeded"
            || definition
                .try_get::<_, bool>(4)
                .map_err(|_| Error::RecoveryRequired)?
        {
            return Err(Error::RecoveryRequired);
        }
        let address = budget.ledger_address(workspace.as_str(), &grant.control_epoch);
        if row
            .try_get::<_, String>(6)
            .map_err(|_| Error::InvalidGrant)?
            != address
        {
            return Err(Error::InvalidGrant);
        }
        let now = tx
            .query_one(
                "SELECT floor(extract(epoch FROM clock_timestamp())*1000)::bigint",
                &[],
            )
            .await
            .map_err(|_| Error::Unavailable)?
            .try_get::<_, i64>(0)
            .map_err(|_| Error::Unavailable)?;
        let claimed: bool = row.try_get(2).map_err(|_| Error::InvalidGrant)?;
        mode.validate_period(
            claimed,
            u64::try_from(now).map_err(|_| Error::Unavailable)?,
            grant.expires_at_unix_ms,
        )?;
        if managed_epoch
            .as_ref()
            .is_some_and(|epoch| epoch != &grant.control_epoch)
        {
            return Err(Error::MissingAuthority);
        }
        if matches!(mode, ClaimMode::Retired) {
            retired::require_workspace(&tx, &companion, workspace, &grant.control_epoch).await?;
        }
        if matches!(mode, ClaimMode::Opening) && !claimed {
            let changed = tx.execute(
                &format!("UPDATE \"{companion}\".quota_provision_grants SET claimed=true WHERE grant_id=$1 AND claimed=false"),
                &[&grant_id],
            ).await.map_err(|_| Error::Unavailable)?;
            if changed != 1 {
                return Err(Error::Unavailable);
            }
        }
        // A lost COMMIT acknowledgement returns Unavailable. The next call sees
        // claimed=true and can only verify, never reopen, the Redis account.
        tx.commit().await.map_err(|_| Error::Unavailable)?;
        Ok(QuotaProvisionClaim {
            budget,
            control_epoch: grant.control_epoch,
            opening_micros: grant.opening_micros,
            grant_digest: grant_digest.as_str().to_owned(),
            first_use: !claimed,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grant() -> QuotaProvisionGrant {
        QuotaProvisionGrant {
            grant_id: "synthetic-grant".into(),
            workspace_id: WorkspaceId::parse("synthetic-workspace").unwrap(),
            control_epoch: "control-1".into(),
            budget_id: "budget-1".into(),
            definition_digest: CanonicalDigest::of(&"synthetic-definition").unwrap(),
            definition_owner_operation_id: "synthetic-operation".into(),
            period_id: "period-1".into(),
            budget_epoch: 1,
            expires_at_unix_ms: 2_000_000_000_000,
            opening_micros: 0,
            redis_target: "rediss://localhost:6379/0".into(),
            redis_prefix: "synthetic:".into(),
        }
    }

    #[test]
    fn persisted_owner_and_definition_bind_the_authorized_period() {
        let mut grant = grant();
        let definition = serde_json::json!({
            "budget_id": grant.budget_id, "revision": 23, "display_name": "Fixture",
            "policy": {"currency": "USD", "amount_micros": 5000, "renewal": null}
        });
        grant.definition_digest = CanonicalDigest::of(&definition).unwrap();
        let json = definition.to_string();
        let digest = grant.definition_digest.as_str();
        let owner = &grant.definition_owner_operation_id;
        let budget = grant.execution_budget(&json, digest, owner).unwrap();
        assert_eq!(budget.definition.revision, 23);
        assert_eq!(budget.budget_epoch, 1);
        assert_eq!(budget.period_id, "period-1");
        assert_eq!(budget.expires_at_unix_ms, grant.expires_at_unix_ms);
        for (definition, stored_digest, operation) in [
            (json.as_str(), digest, "compensating-owner"),
            (json.as_str(), "wrong-digest", owner),
            (&json.replace("5000", "6000"), digest, owner),
        ] {
            assert!(matches!(
                grant.execution_budget(definition, stored_digest, operation),
                Err(QuotaProvisionError::StaleDefinition)
            ));
        }
    }

    #[test]
    fn trusted_balance_is_explicit_and_zero_is_valid() {
        let grant = grant();
        grant.validate().unwrap();
        let mut value = serde_json::to_value(&grant).unwrap();
        value.as_object_mut().unwrap().remove("opening_micros");
        assert!(serde_json::from_value::<QuotaProvisionGrant>(value).is_err());
    }

    #[test]
    fn ordinary_grant_preserves_its_canonical_shape_when_decoded() {
        let grant = grant();
        let old = serde_json::to_value(&grant).unwrap();
        assert!(old.get("import").is_none());
        let decoded: QuotaProvisionGrant = serde_json::from_value(old).unwrap();
        assert_eq!(
            CanonicalDigest::of(&grant).unwrap(),
            CanonicalDigest::of(&decoded).unwrap()
        );
    }

    #[test]
    fn unsafe_or_unrepresentable_authority_is_refused() {
        let mut grant = grant();
        grant.opening_micros = MAX_KEY_BUDGET_MICROS + 1;
        assert_eq!(grant.validate(), Err(QuotaProvisionError::InvalidGrant));
        grant.opening_micros = 0;
        grant.expires_at_unix_ms = 9_007_199_254_740_992;
        assert_eq!(grant.validate(), Err(QuotaProvisionError::InvalidGrant));
        grant.expires_at_unix_ms = 2_000_000_000_000;
        grant.budget_epoch = 0;
        assert_eq!(grant.validate(), Err(QuotaProvisionError::InvalidGrant));
        grant.budget_epoch = 1;
        grant.redis_prefix = "other*tenant:".into();
        assert_eq!(grant.validate(), Err(QuotaProvisionError::InvalidGrant));
    }

    #[test]
    fn companion_names_remain_distinct_at_postgres_identifier_limit() {
        let a = companion_schema(&"a".repeat(63));
        let b = companion_schema(&"b".repeat(63));
        assert_ne!(a, b);
        assert!(identifier(&a));
        assert!(identifier(&b));
        assert_eq!(companion_schema("control"), companion_schema("control"));
    }
}
