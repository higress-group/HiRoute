use super::*;
use compute::SourceState;

pub(super) async fn check(
    db: &Transaction<'_>,
    schema: &str,
    operation: &OperationV1,
    decision: &DecisionServiceOperationState,
    retained: &[DecisionServiceRecord],
) -> PortResult<()> {
    let expected: BTreeMap<_, _> = decision
        .input
        .change
        .expected_source_revisions
        .iter()
        .map(|r| (r.source_id.as_str(), r.revision))
        .collect();
    if expected.len() != decision.sources.len() {
        return Err(conflict("decision.pg.source_closure"));
    }
    let mut supplied = BTreeSet::new();
    for mutation in &decision.sources {
        let before = &mutation.before;
        if !supplied.insert(before.source_id.clone())
            || expected.get(before.source_id.as_str()) != Some(&before.revision)
            || compute::load(
                db,
                schema,
                operation.workspace_id.as_str(),
                &before.source_id,
            )
            .await?
            .as_ref()
            .map(|(s, _)| &s.source)
                != Some(before)
        {
            return Err(conflict("decision.pg.source_cas"));
        }
        let planned = match &decision.input.change.service {
            Some(service) => register_decision_consumer_record(before, service).map(Some),
            None => remove_decision_consumers(before, &decision.input.change.id),
        }
        .map_err(|_| invalid("decision.pg.source_transition"))?
        .ok_or_else(|| invalid("decision.pg.source_transition"))?;
        if planned.after != mutation.after {
            return Err(invalid("decision.pg.source_transition"));
        }
    }
    let required: BTreeSet<String> = match &decision.input.change.service {
        Some(service) => service
            .credential_binding()
            .map_err(|_| invalid("decision.pg.binding"))?
            .map(|b| b.source_id)
            .into_iter()
            .collect(),
        None => retained
            .iter()
            .filter_map(|s| s.credential_binding().transpose())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| corrupt("decision.pg.retained_binding"))?
            .into_iter()
            .map(|b| b.source_id)
            .collect(),
    };
    if supplied != required {
        return Err(conflict("decision.pg.source_closure"));
    }
    Ok(())
}

pub(super) async fn stage(
    db: &Transaction<'_>,
    schema: &str,
    operation: &OperationV1,
    decision: &DecisionServiceOperationState,
) -> PortResult<()> {
    for mutation in &decision.sources {
        let (before, owner) = compute::load(
            db,
            schema,
            operation.workspace_id.as_str(),
            &mutation.before.source_id,
        )
        .await?
        .ok_or_else(|| conflict("decision.pg.source_missing"))?;
        let after = SourceState {
            source: mutation.after.clone(),
            ..before.clone()
        };
        db.execute(&format!("INSERT INTO \"{schema}\".decision_source_effects(workspace_id,operation_id,source_id,before_json,after_json,before_owner_operation_id) VALUES($1,$2,$3,$4,$5,$6)"),&[&operation.workspace_id.as_str(),&operation.operation_id.as_str(),&mutation.before.source_id,&encode(&before)?,&encode(&after)?,&owner]).await.map_err(database)?;
    }
    Ok(())
}

pub(super) async fn activate(
    db: &Transaction<'_>,
    schema: &str,
    operation: &OperationV1,
    decision: &DecisionServiceOperationState,
) -> PortResult<()> {
    for mutation in &decision.sources {
        let row=db.query_one(&format!("SELECT before_json,after_json,before_owner_operation_id FROM \"{schema}\".decision_source_effects WHERE workspace_id=$1 AND operation_id=$2 AND source_id=$3"),&[&operation.workspace_id.as_str(),&operation.operation_id.as_str(),&mutation.before.source_id]).await.map_err(database)?;
        let before: SourceState = decode(&field::<String>(&row, 0)?)?;
        let after: SourceState = decode(&field::<String>(&row, 1)?)?;
        if compute::load(
            db,
            schema,
            operation.workspace_id.as_str(),
            &mutation.before.source_id,
        )
        .await?
            != Some((before, field(&row, 2)?))
        {
            return Err(conflict("decision.pg.source_activation_owner"));
        }
        compute::write(
            db,
            schema,
            operation.workspace_id.as_str(),
            &mutation.before.source_id,
            Some(&after),
            Some(operation.operation_id.as_str()),
        )
        .await?;
    }
    Ok(())
}

pub(super) async fn matches(
    db: &Transaction<'_>,
    schema: &str,
    operation: &OperationV1,
    decision: &DecisionServiceOperationState,
) -> PortResult<bool> {
    for mutation in &decision.sources {
        let row=db.query_opt(&format!("SELECT after_json FROM \"{schema}\".decision_source_effects WHERE workspace_id=$1 AND operation_id=$2 AND source_id=$3"),&[&operation.workspace_id.as_str(),&operation.operation_id.as_str(),&mutation.after.source_id]).await.map_err(database)?;
        let Some(row) = row else { return Ok(false) };
        let expected: SourceState = decode(&field::<String>(&row, 0)?)?;
        if compute::load(
            db,
            schema,
            operation.workspace_id.as_str(),
            &mutation.after.source_id,
        )
        .await?
            != Some((expected, operation.operation_id.to_string()))
        {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) async fn compensate(
    db: &Transaction<'_>,
    schema: &str,
    operation: &OperationV1,
    decision: &DecisionServiceOperationState,
) -> PortResult<bool> {
    if !matches(db, schema, operation, decision).await? {
        return Ok(false);
    }
    for mutation in &decision.sources {
        let row=db.query_one(&format!("SELECT before_json,before_owner_operation_id FROM \"{schema}\".decision_source_effects WHERE workspace_id=$1 AND operation_id=$2 AND source_id=$3"),&[&operation.workspace_id.as_str(),&operation.operation_id.as_str(),&mutation.before.source_id]).await.map_err(database)?;
        let before: SourceState = decode(&field::<String>(&row, 0)?)?;
        let owner: String = field(&row, 1)?;
        compute::write(
            db,
            schema,
            operation.workspace_id.as_str(),
            &mutation.before.source_id,
            Some(&before),
            Some(&owner),
        )
        .await?;
    }
    Ok(true)
}
