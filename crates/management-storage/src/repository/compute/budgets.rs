//! Configuration witnesses only: never provision, reset or rewind execution balance.
use super::*;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(in crate::repository) struct BudgetStage {
    pub mutation: KeyBudgetMutationV1,
    before: Vec<(KeyBudgetDefinitionV1, String)>,
}

pub(in crate::repository) async fn definition<C: GenericClient + Sync>(
    db: &C,
    schema: &str,
    workspace: &str,
    id: &str,
) -> PortResult<Option<(KeyBudgetDefinitionV1, String)>> {
    let row=db.query_opt(&format!("SELECT definition_json,definition_digest,owner_operation_id FROM \"{schema}\".key_budget_definitions WHERE workspace_id=$1 AND budget_id=$2"),&[&workspace,&id]).await.map_err(database)?;
    row.as_ref()
        .map(|row| {
            let value: KeyBudgetDefinitionV1 = decode(&field::<String>(row, 0)?)?;
            value
                .validate()
                .map_err(|_| corrupt("compute.pg.budget_definition"))?;
            if value.budget_id != id
                || CanonicalDigest::of(&value)
                    .map_err(|_| corrupt("compute.pg.budget_digest"))?
                    .as_str()
                    != field::<String>(row, 1)?
            {
                return Err(corrupt("compute.pg.budget_identity"));
            }
            Ok((value, field(row, 2)?))
        })
        .transpose()
}

pub(in crate::repository) async fn bindings<C: GenericClient + Sync>(
    db: &C,
    schema: &str,
    workspace: &str,
    source: &str,
) -> PortResult<BTreeMap<String, String>> {
    let rows=db.query(&format!("SELECT b.key_id,b.budget_id,d.definition_json,d.definition_digest FROM \"{schema}\".key_budget_bindings b LEFT JOIN \"{schema}\".key_budget_definitions d ON d.workspace_id=b.workspace_id AND d.budget_id=b.budget_id WHERE b.workspace_id=$1 AND b.source_id=$2 ORDER BY b.key_id"),&[&workspace,&source]).await.map_err(database)?;
    let mut result = BTreeMap::new();
    for row in rows {
        let (key, budget) = binding_row(&row)?;
        result.insert(key, budget);
    }
    Ok(result)
}

pub(super) async fn snapshot_bindings<C: GenericClient + Sync>(
    db: &C,
    schema: &str,
    workspace: &str,
) -> PortResult<BTreeMap<String, BTreeMap<String, String>>> {
    let rows = db
        .query(
            &format!(
                "SELECT b.key_id,b.budget_id,d.definition_json,d.definition_digest,b.source_id \
             FROM \"{schema}\".key_budget_bindings b \
             JOIN \"{schema}\".compute_management_sources s USING(workspace_id,source_id) \
             LEFT JOIN \"{schema}\".key_budget_definitions d \
               ON d.workspace_id=b.workspace_id AND d.budget_id=b.budget_id \
             WHERE b.workspace_id=$1 ORDER BY b.source_id,b.key_id"
            ),
            &[&workspace],
        )
        .await
        .map_err(database)?;
    let mut result = BTreeMap::<String, BTreeMap<String, String>>::new();
    for row in rows {
        let (key, budget) = binding_row(&row)?;
        result
            .entry(field(&row, 4)?)
            .or_default()
            .insert(key, budget);
    }
    Ok(result)
}

fn binding_row(row: &tokio_postgres::Row) -> PortResult<(String, String)> {
    let value: KeyBudgetDefinitionV1 = decode(&field::<String>(row, 2)?)?;
    value
        .validate()
        .map_err(|_| corrupt("compute.pg.budget_definition"))?;
    let id: String = field(row, 1)?;
    if id != value.budget_id
        || CanonicalDigest::of(&value)
            .map_err(|_| corrupt("compute.pg.budget_digest"))?
            .as_str()
            != field::<String>(row, 3)?
    {
        return Err(corrupt("compute.pg.budget_binding"));
    }
    Ok((field(row, 0)?, id))
}

pub(in crate::repository) async fn budget_stage(
    db: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    workspace: &WorkspaceId,
    mutation: &ComputeManagementMutation,
    before_bindings: &BTreeMap<String, String>,
) -> PortResult<BudgetStage> {
    let witness = if let Some(witness) = mutation.key_budgets() {
        if &witness.bindings_before != before_bindings {
            return Err(conflict("compute.pg.budget_binding_cas"));
        }
        witness.clone()
    } else {
        KeyBudgetMutationV1 {
            bindings_before: before_bindings.clone(),
            bindings_after: before_bindings
                .iter()
                .filter(|(key, _)| {
                    mutation.desired().is_some_and(|value| {
                        value
                            .credentials
                            .iter()
                            .any(|credential| &credential.key_id == *key)
                    })
                })
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
            definitions_before: vec![],
            definitions_after: vec![],
            initial_remaining: BTreeMap::new(),
        }
    };
    let mut before = Vec::new();
    for value in &witness.definitions_before {
        let current = definition(db, schema, workspace.as_str(), &value.budget_id)
            .await?
            .ok_or_else(|| conflict("compute.pg.budget_missing"))?;
        if &current.0 != value {
            return Err(conflict("compute.pg.budget_cas"));
        }
        before.push(current);
    }
    for value in &witness.definitions_after {
        value
            .validate()
            .map_err(|_| invalid("compute.pg.budget_definition"))?;
        if !witness
            .definitions_before
            .iter()
            .any(|old| old.budget_id == value.budget_id)
            && definition(db, schema, workspace.as_str(), &value.budget_id)
                .await?
                .is_some()
        {
            return Err(conflict("compute.pg.budget_exists"));
        }
    }
    for id in witness.bindings_after.values() {
        if !witness
            .definitions_after
            .iter()
            .any(|value| &value.budget_id == id)
            && definition(db, schema, workspace.as_str(), id)
                .await?
                .is_none()
        {
            return Err(conflict("compute.pg.budget_binding_missing"));
        }
    }
    Ok(BudgetStage {
        mutation: witness,
        before,
    })
}

pub(in crate::repository) async fn budget_activate(
    db: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    workspace: &str,
    operation: &str,
    witness: &BudgetStage,
) -> PortResult<()> {
    for value in &witness.mutation.definitions_before {
        if definition(db, schema, workspace, &value.budget_id)
            .await?
            .as_ref()
            .map(|(current, _)| current)
            != Some(value)
        {
            return Err(conflict("compute.pg.budget_activation_cas"));
        }
    }
    for value in &witness.mutation.definitions_after {
        let encoded = encode(value)?;
        let digest = CanonicalDigest::of(value).map_err(|_| invalid("compute.pg.budget_digest"))?;
        db.execute(&format!("INSERT INTO \"{schema}\".key_budget_definitions(workspace_id,budget_id,definition_json,definition_digest,owner_operation_id) VALUES($1,$2,$3,$4,$5) ON CONFLICT(workspace_id,budget_id) DO UPDATE SET definition_json=excluded.definition_json,definition_digest=excluded.definition_digest,owner_operation_id=excluded.owner_operation_id"),&[&workspace,&value.budget_id,&encoded,&digest.as_str(),&operation]).await.map_err(database)?;
    }
    Ok(())
}

pub(in crate::repository) async fn budget_matches(
    db: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    workspace: &str,
    operation: &str,
    witness: &BudgetStage,
) -> PortResult<bool> {
    for value in &witness.mutation.definitions_after {
        let current = definition(db, schema, workspace, &value.budget_id).await?;
        if current.as_ref().map(|(definition, _)| definition) != Some(value)
            || current
                .as_ref()
                .is_some_and(|(_, owner)| owner != operation)
        {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(in crate::repository) async fn budget_restore(
    db: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    workspace: &str,
    operation: &str,
    witness: &BudgetStage,
) -> PortResult<()> {
    if !budget_matches(db, schema, workspace, operation, witness).await? {
        return Err(conflict("compute.pg.budget_ownership"));
    }
    for value in &witness.mutation.definitions_after {
        if let Some((before, owner)) = witness
            .before
            .iter()
            .find(|(before, _)| before.budget_id == value.budget_id)
        {
            let encoded = encode(before)?;
            let digest =
                CanonicalDigest::of(before).map_err(|_| invalid("compute.pg.budget_digest"))?;
            db.execute(&format!("UPDATE \"{schema}\".key_budget_definitions SET definition_json=$1,definition_digest=$2,owner_operation_id=$3 WHERE workspace_id=$4 AND budget_id=$5"),&[&encoded,&digest.as_str(),&owner,&workspace,&value.budget_id]).await.map_err(database)?;
        } else {
            db.execute(&format!("DELETE FROM \"{schema}\".key_budget_definitions WHERE workspace_id=$1 AND budget_id=$2"),&[&workspace,&value.budget_id]).await.map_err(database)?;
        }
    }
    Ok(())
}
