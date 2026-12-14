//! One-time execution opening from authenticated source state and a durable T29
//! issuer grant. PG claim commits before the production Redis callback executes.
use super::*;
use crate::quota_provision::{QuotaProvisionClaim, QuotaProvisionGrant, companion_schema};
use hiroute_domain::WorkspaceId;
use serde::Deserialize;

#[derive(Serialize, Deserialize)]
struct Receipt {
    source_id: String,
    workspace: String,
    budget_id: String,
    control_epoch: String,
    grant_id: String,
    grant_digest: String,
    opening_digest: String,
    ledger_address: String,
    policy_digest: String,
    redis_target: String,
    redis_prefix: String,
    period_id: String,
    budget_epoch: u64,
    expires_at_ms: u64,
    definition_digest: String,
}

impl OfflineImportTarget {
    pub(super) fn budget_openings_verified(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
    ) -> Result<bool, ImportError> {
        let s = self.quoted_schema();
        let companion = companion_schema(&self.schema);
        for account in &m.evidence.budget_balances {
            let Some(row)=self.runtime.block_on(tx.query_opt(&format!("SELECT body,verified FROM {s}.offline_import_budget_receipt WHERE source_id=$1 AND workspace_id=$2 AND budget_id=$3"),&[&m.source_id,&account.workspace_id,&account.budget_id]))? else {return Ok(false);};
            if !row.get::<_, bool>(1) {
                return Ok(false);
            }
            let receipt: Receipt = serde_json::from_str(&row.get::<_, String>(0))
                .map_err(|_| ImportError::Reconciliation)?;
            let opening = self.budget_opening(tx, m, &account.workspace_id, &account.budget_id)?;
            let epoch = self.epoch(tx, &account.workspace_id)?;
            let grant=self.runtime.block_on(tx.query_one(&format!("SELECT grant_digest,claimed,ledger_address,redis_target,redis_prefix FROM \"{companion}\".quota_provision_grants WHERE grant_id=$1"),&[&receipt.grant_id]))?;
            let current=self.runtime.block_on(tx.query_one(&format!("SELECT d.definition_digest,p.definition_digest,p.budget_epoch::text,p.period_id,p.expires_at_ms,d.definition_json FROM {s}.key_budget_definitions d JOIN {s}.gateway_budget_periods p ON p.workspace_id=d.workspace_id AND p.budget_id=d.budget_id AND p.control_epoch=$3 WHERE d.workspace_id=$1 AND d.budget_id=$2 ORDER BY p.budget_epoch DESC LIMIT 1"),&[&account.workspace_id,&account.budget_id,&epoch]))?;
            let budget = hiroute_control_protocol::snapshots::KeySpendingBudgetV1 {
                definition: serde_json::from_str(&current.get::<_, String>(5))
                    .map_err(|_| ImportError::Reconciliation)?,
                budget_epoch: receipt.budget_epoch,
                period_id: receipt.period_id.clone(),
                expires_at_unix_ms: receipt.expires_at_ms,
            };
            let now: i64 = self
                .runtime
                .block_on(tx.query_one(
                    "SELECT floor(extract(epoch FROM clock_timestamp())*1000)::bigint",
                    &[],
                ))?
                .get(0);
            if receipt.source_id != m.source_id
                || receipt.workspace != account.workspace_id
                || receipt.budget_id != account.budget_id
                || receipt.control_epoch != epoch
                || receipt.opening_digest
                    != opening
                        .digest()
                        .map_err(|_| ImportError::Reconciliation)?
                        .as_str()
                || grant.get::<_, String>(0) != receipt.grant_digest
                || !grant.get::<_, bool>(1)
                || grant.get::<_, String>(2) != receipt.ledger_address
                || grant.get::<_, String>(3) != receipt.redis_target
                || grant.get::<_, String>(4) != receipt.redis_prefix
                || current.get::<_, String>(0) != receipt.definition_digest
                || current.get::<_, String>(1) != receipt.definition_digest
                || current.get::<_, String>(2) != receipt.budget_epoch.to_string()
                || current.get::<_, String>(3) != receipt.period_id
                || current.get::<_, i64>(4).to_string() != receipt.expires_at_ms.to_string()
                || u64::try_from(now).map_err(|_| ImportError::Reconciliation)?
                    >= receipt.expires_at_ms
                || budget.ledger_address(&account.workspace_id, &epoch) != receipt.ledger_address
                || budget
                    .ledger_policy_digest()
                    .map_err(|_| ImportError::Reconciliation)?
                    .as_str()
                    != receipt.policy_digest
            {
                return Err(ImportError::Reconciliation);
            }
        }
        Ok(true)
    }

    /// The callback is the trusted management Redis adapter, never an operator
    /// success flag. A lost claim ACK cannot authorize another creation attempt.
    pub fn provision_budget_opening(
        &self,
        source: &OfflineImportSource,
        workspace: &WorkspaceId,
        grant_id: &str,
        redis_target: &str,
        redis_prefix: &str,
        execute: impl FnOnce(QuotaProvisionClaim) -> Result<(), ImportError>,
    ) -> Result<(), ImportError> {
        self.begin(source.manifest())?;
        if self.status()?.ok_or(ImportError::Identity)?.state != "mapped" {
            return Err(ImportError::Reconciliation);
        }
        let m = source.manifest();
        let s = self.quoted_schema();
        let companion = companion_schema(&self.schema);
        let mut db = self.runtime.block_on(self.pool.get())?;
        let tx = self.runtime.block_on(db.transaction())?;
        self.runtime
            .block_on(tx.batch_execute("SET LOCAL synchronous_commit=on"))?;
        self.runtime
            .block_on(crate::quota_provision::install::require_schema(
                &tx,
                &self.schema,
                &companion,
            ))
            .map_err(|_| ImportError::Mapping)?;
        let row=self.runtime.block_on(tx.query_one(&format!("SELECT grant_json,grant_digest,claimed,workspace_id,redis_target,redis_prefix,ledger_address FROM \"{companion}\".quota_provision_grants WHERE grant_id=$1 FOR UPDATE"),&[&grant_id]))?;
        let grant: QuotaProvisionGrant =
            serde_json::from_str(&row.get::<_, String>(0)).map_err(|_| ImportError::Mapping)?;
        grant.validate().map_err(|_| ImportError::Mapping)?;
        let binding = grant.import.as_ref().ok_or(ImportError::Identity)?;
        let digest = CanonicalDigest::of(&grant).map_err(|_| ImportError::Mapping)?;
        let epoch = self.epoch(&tx, workspace.as_str())?;
        let ready:bool=self.runtime.block_on(tx.query_one(&format!("SELECT recovery_ready FROM {s}.gateway_control_epochs WHERE workspace_id=$1 AND control_epoch=$2"),&[&workspace.as_str(),&epoch]))?.get(0);
        if ready
            || grant.grant_id != grant_id
            || grant.workspace_id != *workspace
            || grant.control_epoch != epoch
            || row.get::<_, String>(1) != digest.as_str()
            || row.get::<_, String>(3) != workspace.as_str()
            || row.get::<_, String>(4) != redis_target
            || grant.redis_target != redis_target
            || row.get::<_, String>(5) != redis_prefix
            || grant.redis_prefix != redis_prefix
            || binding.source_id != m.source_id
            || binding.manifest_digest
                != CanonicalDigest::of(m).map_err(|_| ImportError::Identity)?
        {
            return Err(ImportError::Identity);
        }
        let imported = self.budget_opening(&tx, m, workspace.as_str(), &grant.budget_id)?;
        let source_account = m
            .evidence
            .budget_balances
            .iter()
            .find(|a| a.workspace_id == workspace.as_str() && a.budget_id == grant.budget_id)
            .ok_or(ImportError::Identity)?;
        let total = i128::from(imported.available_micros)
            + i128::from(imported.occupied_micros)
            + i128::from(imported.spent_micros);
        if total != i128::from(grant.opening_micros)
            || binding.source_budget_epoch != source_account.budget_epoch
            || binding.source_renewal_index != source_account.renewal_index
        {
            return Err(ImportError::Reconciliation);
        }
        let definition=self.runtime.block_on(tx.query_one(&format!("SELECT d.definition_json,d.definition_digest,d.owner_operation_id,o.state,o.finalization_pending FROM {s}.key_budget_definitions d JOIN {s}.operations o ON o.workspace_id=d.workspace_id AND o.operation_id=d.owner_operation_id WHERE d.workspace_id=$1 AND d.budget_id=$2"),&[&workspace.as_str(),&grant.budget_id]))?;
        let budget = grant
            .execution_budget(definition.get(0), definition.get(1), definition.get(2))
            .map_err(|_| ImportError::Mapping)?;
        if definition.get::<_, String>(3) != "succeeded"
            || definition.get::<_, bool>(4)
            || budget.definition.policy.currency != source_account.currency
        {
            return Err(ImportError::Reconciliation);
        }
        let now: i64 = self
            .runtime
            .block_on(tx.query_one(
                "SELECT floor(extract(epoch FROM clock_timestamp())*1000)::bigint",
                &[],
            ))?
            .get(0);
        if u64::try_from(now).map_err(|_| ImportError::Mapping)? >= grant.expires_at_unix_ms {
            return Err(ImportError::Reconciliation);
        }
        let address = budget.ledger_address(workspace.as_str(), &epoch);
        if row.get::<_, String>(6) != address {
            return Err(ImportError::Identity);
        }
        let receipt = Receipt {
            source_id: m.source_id.clone(),
            workspace: workspace.to_string(),
            budget_id: grant.budget_id.clone(),
            control_epoch: epoch,
            grant_id: grant_id.into(),
            grant_digest: digest.to_string(),
            opening_digest: imported
                .digest()
                .map_err(|_| ImportError::Mapping)?
                .to_string(),
            ledger_address: address,
            policy_digest: budget
                .ledger_policy_digest()
                .map_err(|_| ImportError::Mapping)?
                .to_string(),
            redis_target: redis_target.into(),
            redis_prefix: redis_prefix.into(),
            period_id: budget.period_id.clone(),
            budget_epoch: budget.budget_epoch,
            expires_at_ms: budget.expires_at_unix_ms,
            definition_digest: grant.definition_digest.to_string(),
        };
        let body = serde_json::to_string(&receipt).map_err(|_| ImportError::Mapping)?;
        let prior=self.runtime.block_on(tx.query_opt(&format!("SELECT body FROM {s}.offline_import_budget_receipt WHERE source_id=$1 AND workspace_id=$2 AND budget_id=$3"),&[&m.source_id,&workspace.as_str(),&grant.budget_id]))?;
        let claimed: bool = row.get(2);
        if let Some(prior) = prior {
            if prior.get::<_, String>(0) != body || !claimed {
                return Err(ImportError::Identity);
            }
        } else {
            if claimed {
                return Err(ImportError::Reconciliation);
            }
            self.runtime.block_on(tx.execute(&format!("INSERT INTO {s}.offline_import_budget_receipt(source_id,workspace_id,budget_id,grant_id,body) VALUES($1,$2,$3,$4,$5)"),&[&m.source_id,&workspace.as_str(),&grant.budget_id,&grant_id,&body]))?;
        }
        if !claimed {
            let changed=self.runtime.block_on(tx.execute(&format!("UPDATE \"{companion}\".quota_provision_grants SET claimed=true WHERE grant_id=$1 AND claimed=false"),&[&grant_id]))?;
            if changed != 1 {
                return Err(ImportError::Reconciliation);
            }
        }
        self.runtime.block_on(tx.commit())?;
        execute(QuotaProvisionClaim {
            budget,
            control_epoch: grant.control_epoch,
            opening_micros: grant.opening_micros,
            grant_digest: digest.to_string(),
            first_use: !claimed,
            imported: Some(imported),
        })?;
        self.confirm_budget_opening(&receipt, &body)
    }

    fn confirm_budget_opening(&self, receipt: &Receipt, body: &str) -> Result<(), ImportError> {
        let s = self.quoted_schema();
        let mut db = self.runtime.block_on(self.pool.get())?;
        let tx = self.runtime.block_on(db.transaction())?;
        self.runtime
            .block_on(tx.batch_execute("SET LOCAL synchronous_commit=on"))?;
        let existing=self.runtime.block_on(tx.query_opt(&format!("SELECT definition_digest,budget_epoch::text,period_id,expires_at_ms FROM {s}.gateway_budget_periods WHERE workspace_id=$1 AND control_epoch=$2 AND budget_id=$3 ORDER BY budget_epoch DESC LIMIT 1"),&[&receipt.workspace,&receipt.control_epoch,&receipt.budget_id]))?;
        if let Some(row) = existing {
            if row.get::<_, String>(0) != receipt.definition_digest
                || row.get::<_, String>(1) != receipt.budget_epoch.to_string()
                || row.get::<_, String>(2) != receipt.period_id
                || row.get::<_, i64>(3).to_string() != receipt.expires_at_ms.to_string()
            {
                return Err(ImportError::Reconciliation);
            }
        } else {
            self.runtime.block_on(tx.execute(&format!("INSERT INTO {s}.gateway_budget_periods(workspace_id,control_epoch,budget_id,definition_digest,budget_epoch,period_id,expires_at_ms) VALUES($1,$2,$3,$4,$5::text::numeric,$6,$7)"),&[&receipt.workspace,&receipt.control_epoch,&receipt.budget_id,&receipt.definition_digest,&receipt.budget_epoch.to_string(),&receipt.period_id,&i64::try_from(receipt.expires_at_ms).map_err(|_|ImportError::Mapping)?]))?;
        }
        let changed=self.runtime.block_on(tx.execute(&format!("UPDATE {s}.offline_import_budget_receipt SET verified=true WHERE source_id=$1 AND workspace_id=$2 AND budget_id=$3 AND body=$4 AND EXISTS(SELECT 1 FROM {s}.offline_import_job WHERE singleton AND source_id=$1 AND state='mapped')"),&[&receipt.source_id,&receipt.workspace,&receipt.budget_id,&body]))?;
        if changed != 1 {
            return Err(ImportError::Reconciliation);
        }
        self.runtime.block_on(tx.commit())?;
        Ok(())
    }
}
