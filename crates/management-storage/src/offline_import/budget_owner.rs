//! SQLite records who changed a definition in its operation effect, rather than
//! in the balance row. Recover that identity before the PG issuer admits credit.
use super::rows::{integer, json, text};
use super::*;
use hiroute_domain::{ComputeManagementMutation, KeyBudgetMutationV1};
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct BudgetOwners(BTreeMap<(String, String), (i64, String, CanonicalDigest)>);

impl BudgetOwners {
    pub(super) fn owner(
        &self,
        workspace: &str,
        budget: &str,
        digest: &CanonicalDigest,
    ) -> Option<&str> {
        let (_, owner, expected) = self.0.get(&(workspace.to_owned(), budget.to_owned()))?;
        (expected == digest).then_some(owner.as_str())
    }

    fn remember(
        &mut self,
        workspace: &str,
        budget: &str,
        revision: i64,
        operation: &str,
        digest: CanonicalDigest,
    ) -> Result<(), ImportError> {
        let key = (workspace.to_owned(), budget.to_owned());
        if let Some((current, old_operation, old_digest)) = self.0.get(&key) {
            if revision == *current && (old_operation != operation || *old_digest != digest) {
                return Err(ImportError::Reconciliation);
            }
            if *current >= revision {
                return Ok(());
            }
        }
        self.0.insert(key, (revision, operation.to_owned(), digest));
        Ok(())
    }
}

impl OfflineImportTarget {
    /// A stopped import can already have a sealed projection from before budget
    /// owners were reconstructed. Never rewrite an active target or an unsealed table.
    pub(super) fn refresh_budget_owners(
        &self,
        manifest: &ImportManifest,
    ) -> Result<(), ImportError> {
        if manifest.evidence.budget_balances.is_empty() {
            return Ok(());
        }
        let schema = self.quoted_schema();
        let placeholder = super::mapping::import_owner(manifest)?;
        let mut db = self.runtime.block_on(self.pool.get())?;
        let tx = self.runtime.block_on(db.transaction())?;
        self.runtime
            .block_on(tx.batch_execute("SET LOCAL synchronous_commit=on"))?;
        let rows = self.runtime.block_on(tx.query(&format!(
            "SELECT workspace_id,budget_id,definition_digest FROM {schema}.key_budget_definitions WHERE owner_operation_id=$1 FOR UPDATE"
        ), &[&placeholder]))?;
        if rows.is_empty() {
            return Ok(());
        }
        let unit = table_unit(DatabaseRole::Control, "compute_key_budgets");
        let columns = [
            "workspace_id",
            "budget_id",
            "definition_json",
            "definition_digest",
            "owner_operation_id",
        ];
        let seal = self.runtime.block_on(tx.query_one(&format!(
            "SELECT m.projection_digest FROM {schema}.offline_import_mapping m JOIN {schema}.offline_import_job j USING(source_id) WHERE m.source_id=$1 AND m.unit=$2 AND m.target_table='key_budget_definitions' AND j.state='mapped' FOR UPDATE OF m,j"
        ), &[&manifest.source_id,&unit]))?;
        if self.projection_digest(&tx, "key_budget_definitions", &columns)?
            != seal.get::<_, String>(0)
        {
            return Err(ImportError::Reconciliation);
        }
        let owners = self.source_budget_owners(&tx, manifest)?;
        for row in rows {
            let workspace: String = row.get(0);
            let budget: String = row.get(1);
            let digest = CanonicalDigest::parse(row.get::<_, String>(2))
                .map_err(|_| ImportError::Reconciliation)?;
            if let Some(owner) = owners.owner(&workspace, &budget, &digest) {
                self.runtime.block_on(tx.execute(&format!(
                    "UPDATE {schema}.key_budget_definitions SET owner_operation_id=$1 WHERE workspace_id=$2 AND budget_id=$3 AND owner_operation_id=$4"
                ), &[&owner,&workspace,&budget,&placeholder]))?;
            }
        }
        let digest = self.projection_digest(&tx, "key_budget_definitions", &columns)?;
        self.runtime.block_on(tx.execute(&format!(
            "UPDATE {schema}.offline_import_mapping SET projection_digest=$1 WHERE source_id=$2 AND unit=$3"
        ), &[&digest,&manifest.source_id,&unit]))?;
        self.runtime.block_on(tx.commit())?;
        Ok(())
    }

    pub(super) fn source_budget_owners(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        manifest: &ImportManifest,
    ) -> Result<BudgetOwners, ImportError> {
        let mut owners = BudgetOwners::default();
        if manifest.evidence.budget_balances.is_empty() {
            return Ok(owners);
        }
        let schema = self.quoted_schema();
        let sql = format!(
            "SELECT e.after_revision,e.staged_json,e.after_digest
            FROM {schema}.control_effects e JOIN {schema}.operations o
              ON o.workspace_id=e.workspace_id AND o.operation_id=e.operation_id
            WHERE e.workspace_id=$1 AND e.operation_id=$2 AND e.activated AND NOT e.compensated
              AND o.state='succeeded'"
        );
        self.table(
            tx,
            manifest,
            DatabaseRole::Control,
            "compute_key_budget_effects",
            |row| {
                if integer(&row, "applied")? != 1 || integer(&row, "compensated")? != 0 {
                    return Ok(());
                }
                let workspace = text(&row, "workspace_id")?;
                let operation = text(&row, "operation_id")?;
                let Some(effect) = self
                    .runtime
                    .block_on(tx.query_opt(&sql, &[&workspace, &operation]))?
                else {
                    return Ok(());
                };
                let staged: serde_json::Value = serde_json::from_str(&effect.get::<_, String>(1))
                    .map_err(|_| ImportError::Mapping)?;
                let desired =
                    super::mapping::normalized_control_value(&staged, &effect.get::<_, String>(2))?;
                let witness: KeyBudgetMutationV1 =
                    serde_json::from_value(json(&row, "witness_json")?)
                        .map_err(|_| ImportError::Mapping)?;
                if witness.definitions_after.is_empty() {
                    return Ok(());
                }
                let mutation: ComputeManagementMutation = serde_json::from_value(
                    desired
                        .get("compute_management_mutation")
                        .ok_or(ImportError::Reconciliation)?
                        .clone(),
                )
                .map_err(|_| ImportError::Mapping)?;
                if mutation.source_id() != text(&row, "source_id")?
                    || mutation.key_budgets() != Some(&witness)
                {
                    return Err(ImportError::Reconciliation);
                }
                for after in &witness.definitions_after {
                    if witness.definitions_before.contains(after) {
                        continue;
                    }
                    owners.remember(
                        workspace,
                        &after.budget_id,
                        effect.get(0),
                        operation,
                        CanonicalDigest::of(after).map_err(|_| ImportError::Mapping)?,
                    )?;
                }
                Ok(())
            },
        )?;
        Ok(owners)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_latest_exact_definition_can_name_an_owner() {
        let mut owners = BudgetOwners::default();
        let a = CanonicalDigest::of_bytes(b"first");
        let b = CanonicalDigest::of_bytes(b"next");
        owners
            .remember("ws", "budget", 3, "new", b.clone())
            .unwrap();
        owners
            .remember("ws", "budget", 2, "old", a.clone())
            .unwrap();
        assert_eq!(owners.owner("ws", "budget", &b), Some("new"));
        assert_eq!(owners.owner("ws", "budget", &a), None);
        assert_eq!(owners.owner("other", "budget", &b), None);
        assert!(owners.remember("ws", "budget", 3, "different", b).is_err());
    }
}
