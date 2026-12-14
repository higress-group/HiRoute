//! Fresh deployment operations. Issuance requires the separately installed
//! financial identity; a policy maximum is never treated as an opening balance.
use super::*;
use deadpool_postgres::Transaction;

#[derive(Clone, Debug, Serialize)]
pub struct QuotaBudgetWitness {
    pub workspace_id: WorkspaceId,
    pub control_epoch: String,
    pub definition: KeyBudgetDefinitionV1,
    pub definition_digest: CanonicalDigest,
    pub definition_owner_operation_id: String,
}
#[derive(Clone, Debug, Serialize)]
pub struct QuotaAuthorizationReceipt {
    pub grant_id: String,
    pub grant_digest: CanonicalDigest,
    pub ledger_address: String,
    pub existing: bool,
}
fn failed(_: impl std::fmt::Debug) -> QuotaProvisionError {
    QuotaProvisionError::Unavailable
}
async fn issuer(tx: &Transaction<'_>, control: &str) -> Result<String, QuotaProvisionError> {
    let companion = companion_schema(control);
    install::require_schema(tx, control, &companion).await?;
    let row=tx.query_one(&format!("SELECT authorizer_role=current_user::text FROM \"{companion}\".quota_provision_meta WHERE singleton"),&[]).await.map_err(failed)?;
    if !row.try_get::<_, bool>(0).map_err(failed)? {
        return Err(QuotaProvisionError::Permission);
    }
    Ok(companion)
}
async fn witness(
    tx: &Transaction<'_>,
    control: &str,
    companion: &str,
    workspace: &WorkspaceId,
    budget_id: &str,
) -> Result<QuotaBudgetWitness, QuotaProvisionError> {
    let found: bool = tx
        .query_one(
            &format!("SELECT \"{companion}\".quota_lock_workspace($1)"),
            &[&workspace.as_str()],
        )
        .await
        .map_err(failed)?
        .try_get(0)
        .map_err(failed)?;
    if !found {
        return Err(QuotaProvisionError::MissingAuthority);
    }
    let recovering:bool=tx.query_one(&format!("SELECT EXISTS(SELECT 1 FROM \"{control}\".writer_claim WHERE workspace_id=$1) OR EXISTS(SELECT 1 FROM \"{control}\".operations WHERE workspace_id=$1 AND finalization_pending)"),&[&workspace.as_str()]).await.map_err(failed)?.try_get(0).map_err(failed)?;
    if recovering {
        return Err(QuotaProvisionError::RecoveryRequired);
    }
    let row=tx.query_opt(&format!("SELECT w.control_epoch,e.recovery_ready FROM \"{control}\".gateway_sync_workspaces w JOIN \"{control}\".gateway_control_epochs e USING(workspace_id,control_epoch) WHERE workspace_id=$1"),&[&workspace.as_str()]).await.map_err(|_|QuotaProvisionError::Schema)?.ok_or(QuotaProvisionError::MissingAuthority)?;
    if !row.try_get::<_, bool>(1).map_err(failed)? {
        return Err(QuotaProvisionError::RecoveryRequired);
    }
    let epoch: String = row.try_get(0).map_err(failed)?;
    let row=tx.query_opt(&format!("SELECT d.definition_json,d.definition_digest,d.owner_operation_id,o.state,o.finalization_pending FROM \"{control}\".key_budget_definitions d JOIN \"{control}\".operations o ON o.workspace_id=d.workspace_id AND o.operation_id=d.owner_operation_id WHERE d.workspace_id=$1 AND d.budget_id=$2"),&[&workspace.as_str(),&budget_id]).await.map_err(failed)?.ok_or(QuotaProvisionError::StaleDefinition)?;
    if row.try_get::<_, String>(3).map_err(failed)? != "succeeded"
        || row.try_get::<_, bool>(4).map_err(failed)?
    {
        return Err(QuotaProvisionError::RecoveryRequired);
    }
    let definition: KeyBudgetDefinitionV1 =
        serde_json::from_str(&row.try_get::<_, String>(0).map_err(failed)?)
            .map_err(|_| QuotaProvisionError::StaleDefinition)?;
    definition
        .validate()
        .map_err(|_| QuotaProvisionError::StaleDefinition)?;
    let digest =
        CanonicalDigest::of(&definition).map_err(|_| QuotaProvisionError::StaleDefinition)?;
    if definition.budget_id != budget_id
        || digest.as_str() != row.try_get::<_, String>(1).map_err(failed)?
    {
        return Err(QuotaProvisionError::StaleDefinition);
    }
    Ok(QuotaBudgetWitness {
        workspace_id: workspace.clone(),
        control_epoch: epoch,
        definition,
        definition_digest: digest,
        definition_owner_operation_id: row.try_get(2).map_err(failed)?,
    })
}
impl PgPool {
    pub async fn quota_budget_witness(
        &self,
        workspace: &WorkspaceId,
        budget_id: &str,
    ) -> Result<QuotaBudgetWitness, QuotaProvisionError> {
        if !valid_text(budget_id) {
            return Err(QuotaProvisionError::InvalidGrant);
        }
        self.probe().await.map_err(failed)?;
        let mut db = self.get().await.map_err(failed)?;
        let tx = db.transaction().await.map_err(failed)?;
        let companion = issuer(&tx, &self.config.schema).await?;
        let value = witness(&tx, &self.config.schema, &companion, workspace, budget_id).await?;
        tx.commit().await.map_err(failed)?;
        Ok(value)
    }
    /// Register only the caller's explicit financial authorization. Same-ID retries
    /// compare the immutable grant and never reset its consumed marker.
    pub async fn authorize_quota_provision(
        &self,
        workspace: &WorkspaceId,
        grant: &QuotaProvisionGrant,
    ) -> Result<QuotaAuthorizationReceipt, QuotaProvisionError> {
        grant.validate()?;
        if grant.import.is_some() || grant.workspace_id != *workspace {
            return Err(QuotaProvisionError::InvalidGrant);
        }
        self.probe().await.map_err(failed)?;
        let mut db = self.get().await.map_err(failed)?;
        let tx = db.transaction().await.map_err(failed)?;
        tx.batch_execute("SET LOCAL synchronous_commit=on")
            .await
            .map_err(failed)?;
        let companion = issuer(&tx, &self.config.schema).await?;
        let current = witness(
            &tx,
            &self.config.schema,
            &companion,
            workspace,
            &grant.budget_id,
        )
        .await?;
        if current.control_epoch != grant.control_epoch
            || current.definition_digest != grant.definition_digest
            || current.definition_owner_operation_id != grant.definition_owner_operation_id
        {
            return Err(QuotaProvisionError::StaleDefinition);
        }
        let now: i64 = tx
            .query_one(
                "SELECT floor(extract(epoch FROM clock_timestamp())*1000)::bigint",
                &[],
            )
            .await
            .map_err(failed)?
            .try_get(0)
            .map_err(failed)?;
        if u64::try_from(now).map_err(failed)? >= grant.expires_at_unix_ms {
            return Err(QuotaProvisionError::InvalidGrant);
        }
        let budget = KeySpendingBudgetV1 {
            definition: current.definition,
            period_id: grant.period_id.clone(),
            budget_epoch: grant.budget_epoch,
            expires_at_unix_ms: grant.expires_at_unix_ms,
        };
        let address = budget.ledger_address(workspace.as_str(), &grant.control_epoch);
        let digest = CanonicalDigest::of(grant).map_err(|_| QuotaProvisionError::InvalidGrant)?;
        let body = serde_json::to_string(grant).map_err(|_| QuotaProvisionError::InvalidGrant)?;
        let changed=tx.execute(&format!("INSERT INTO \"{companion}\".quota_provision_grants(grant_id,workspace_id,redis_target,redis_prefix,ledger_address,grant_json,grant_digest) VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT(grant_id) DO NOTHING"),&[&grant.grant_id,&workspace.as_str(),&grant.redis_target,&grant.redis_prefix,&address,&body,&digest.as_str()]).await.map_err(failed)?;
        let stored=tx.query_one(&format!("SELECT workspace_id,redis_target,redis_prefix,ledger_address,grant_json,grant_digest FROM \"{companion}\".quota_provision_grants WHERE grant_id=$1"),&[&grant.grant_id]).await.map_err(failed)?;
        let old: QuotaProvisionGrant =
            serde_json::from_str(&stored.try_get::<_, String>(4).map_err(failed)?)
                .map_err(|_| QuotaProvisionError::InvalidGrant)?;
        if stored.try_get::<_, String>(0).map_err(failed)? != workspace.as_str()
            || stored.try_get::<_, String>(1).map_err(failed)? != grant.redis_target
            || stored.try_get::<_, String>(2).map_err(failed)? != grant.redis_prefix
            || stored.try_get::<_, String>(3).map_err(failed)? != address
            || stored.try_get::<_, String>(5).map_err(failed)? != digest.as_str()
            || CanonicalDigest::of(&old).map_err(failed)? != digest
        {
            return Err(QuotaProvisionError::InvalidGrant);
        }
        tx.commit().await.map_err(failed)?;
        Ok(QuotaAuthorizationReceipt {
            grant_id: grant.grant_id.clone(),
            grant_digest: digest,
            ledger_address: address,
            existing: changed == 0,
        })
    }
    /// Trusted provisioner calls only after the actual Redis EVAL returned
    /// created/existing. The only write target is T07's existing period metadata.
    pub async fn publish_quota_provision_period(
        &self,
        grant_id: &str,
        grant_digest: &str,
    ) -> Result<(), QuotaProvisionError> {
        if !valid_text(grant_id) || CanonicalDigest::parse(grant_digest).is_err() {
            return Err(QuotaProvisionError::InvalidGrant);
        }
        self.probe().await.map_err(failed)?;
        let mut db = self.get().await.map_err(failed)?;
        let tx = db.transaction().await.map_err(failed)?;
        tx.batch_execute("SET LOCAL synchronous_commit=on")
            .await
            .map_err(failed)?;
        let companion = companion_schema(&self.config.schema);
        install::require_schema(&tx, &self.config.schema, &companion).await?;
        let ok: bool = tx
            .query_one(
                &format!("SELECT \"{companion}\".quota_publish_verified_period($1,$2)"),
                &[&grant_id, &grant_digest],
            )
            .await
            .map_err(failed)?
            .try_get(0)
            .map_err(failed)?;
        if !ok {
            return Err(QuotaProvisionError::StaleDefinition);
        }
        tx.commit().await.map_err(failed)
    }
}
