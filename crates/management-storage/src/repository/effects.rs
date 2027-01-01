use super::{
    PgControlRepository, compute, operations::durable_transaction, queries, records, sql::*,
};
use hiroute_domain::*;
use serde_json::{Value, json};

fn owned(
    id: &OperationId,
    workspace: &WorkspaceId,
    before: Option<CanonicalDigest>,
    after: CanonicalDigest,
    revision: u64,
) -> OwnedEffectV1 {
    OwnedEffectV1 {effect_id:format!("control:{workspace}"),kind:OwnedEffectKind::Control,target:workspace.to_string(),before_fingerprint:before,after_fingerprint:Some(after),compensation:json!({"schema":"hiroute.control-compensation/v1","operation_id":id.as_str(),"after_revision":revision}).into()}
}
fn metadata(effect: &OwnedEffectV1, workspace: &WorkspaceId) -> PortResult<OperationId> {
    if effect.kind != OwnedEffectKind::Control
        || effect.target != workspace.as_str()
        || effect.effect_id != format!("control:{workspace}")
    {
        return Err(invalid("control.pg.effect_identity"));
    }
    OperationId::parse(
        effect
            .compensation
            .get("operation_id")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("control.pg.effect_metadata"))?,
    )
    .map_err(|_| invalid("control.pg.effect_operation"))
}
pub(super) async fn read_effect(
    db: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    workspace: &WorkspaceId,
    id: &OperationId,
) -> PortResult<Option<(OwnedEffectV1, bool, bool, String)>> {
    db.query_opt(&format!("SELECT before_digest,after_digest,after_revision,activated,compensated,staged_json FROM \"{schema}\".control_effects WHERE workspace_id=$1 AND operation_id=$2"),&[&workspace.as_str(),&id.as_str()]).await.map_err(database)?.as_ref().map(|row|{
        let before=field::<Option<String>>(row,0)?.as_deref().map(digest).transpose()?;let after=digest(&field::<String>(row,1)?)?;let revision=unsigned(field(row,2)?)?;
        let staged:String=field(row,5)?;let value:Value=decode(&staged)?;
        if CanonicalDigest::of(&value).map_err(|_|corrupt("control.pg.effect_digest"))?!=after{return Err(corrupt("control.pg.effect_digest"));}
        Ok((owned(id,workspace,before,after,revision),field(row,3)?,field(row,4)?,staged))
    }).transpose()
}
pub(super) async fn current(
    db: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    workspace: &WorkspaceId,
    id: &OperationId,
    effect: &OwnedEffectV1,
) -> PortResult<bool> {
    let row=db.query_opt(&format!("SELECT target_revision,desired_digest,owner_operation_id FROM \"{schema}\".workspace_state WHERE workspace_id=$1"),&[&workspace.as_str()]).await.map_err(database)?;
    let Some(row) = row else {
        return Ok(false);
    };
    if effect
        .compensation
        .get("after_revision")
        .and_then(Value::as_u64)
        != Some(unsigned(field(&row, 0)?)?)
        || effect
            .after_fingerprint
            .as_ref()
            .map(CanonicalDigest::as_str)
            != Some(field::<String>(&row, 1)?.as_str())
        || field::<Option<String>>(&row, 2)?.as_deref() != Some(id.as_str())
    {
        return Ok(false);
    }
    let operation = records::load(db, schema, workspace.as_str(), id.as_str())
        .await?
        .ok_or_else(|| corrupt("control.pg.effect_operation"))?;
    Ok(
        compute::matches(db, schema, workspace.as_str(), id.as_str()).await?
            && super::typed::matches(db, schema, &operation).await?
            && queries::current_matches_in(db, schema, &operation).await?,
    )
}

pub(super) fn stage(
    repository: &PgControlRepository,
    id: &OperationId,
    workspace: &WorkspaceId,
    expected: u64,
    desired: &Value,
) -> PortResult<OwnedEffectV1> {
    repository.check_workspace(workspace)?;
    let schema = repository.schema().to_owned();
    let id = id.clone();
    let workspace = workspace.clone();
    let desired = desired.clone();
    repository.run(move |pool| async move {
        let mut client = pool
            .get()
            .await
            .map_err(|_| unavailable("control.pg.acquire"))?;
        let tx = durable_transaction(&mut client).await?;
        let effect = stage_in(&tx, &schema, &id, &workspace, expected, &desired).await?;
        tx.commit().await.map_err(database)?;
        Ok(effect)
    })
}

pub(super) fn observe(
    repository: &PgControlRepository,
    id: &OperationId,
    workspace: &WorkspaceId,
) -> PortResult<EffectReconciliation> {
    repository.check_workspace(workspace)?;
    let schema = repository.schema().to_owned();
    let id = id.clone();
    let workspace = workspace.clone();
    repository.run(move |pool| async move {
        let mut client = pool
            .get()
            .await
            .map_err(|_| unavailable("control.pg.acquire"))?;
        let tx = client
            .build_transaction()
            .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .await
            .map_err(database)?;
        let result = match read_effect(&tx, &schema, &workspace, &id).await? {
            None => EffectReconciliation::Missing,
            Some((_, _, true, _)) => EffectReconciliation::Missing,
            Some((effect, false, false, _)) => EffectReconciliation::Staged(effect),
            Some((effect, true, false, _)) => {
                if current(&tx, &schema, &workspace, &id, &effect).await? {
                    EffectReconciliation::Applied(effect)
                } else {
                    EffectReconciliation::OwnershipLost(effect)
                }
            }
        };
        tx.commit().await.map_err(database)?;
        Ok(result)
    })
}

pub(super) fn activate(
    repository: &PgControlRepository,
    input: &OwnedEffectV1,
) -> PortResult<OwnedEffectV1> {
    let workspace = repository.workspace.clone();
    metadata(input, &workspace)?;
    let input = input.clone();
    let schema = repository.schema().to_owned();
    repository.run(move |pool| async move {
        let mut client = pool
            .get()
            .await
            .map_err(|_| unavailable("control.pg.acquire"))?;
        let tx = durable_transaction(&mut client).await?;
        let effect = activate_in(&tx, &schema, &workspace, &input).await?;
        tx.commit().await.map_err(database)?;
        Ok(effect)
    })
}

pub(super) fn compensate(
    repository: &PgControlRepository,
    input: &OwnedEffectV1,
) -> PortResult<CompensationOutcome> {
    let workspace = repository.workspace.clone();
    let id = metadata(input, &workspace)?;
    let input = input.clone();
    let schema = repository.schema().to_owned();
    repository.run(move|pool|async move {
        let mut client=pool.get().await.map_err(|_|unavailable("control.pg.acquire"))?;
        let tx = durable_transaction(&mut client).await?;
        records::lock_workspace(&tx,&schema,workspace.as_str()).await?;records::writer(&tx,&schema,workspace.as_str(),id.as_str()).await?;
        let (effect,activated,compensated,_)=read_effect(&tx,&schema,&workspace,&id).await?.ok_or_else(||error(PortErrorCode::NotFound,"control.pg.effect"))?;
        if effect!=input{return Err(error(PortErrorCode::PermissionDenied,"control.pg.effect_receipt"));}
        if compensated{return Ok(CompensationOutcome::AlreadyCompensated);}
        if activated {
            if !current(&tx,&schema,&workspace,&id,&effect).await?{return Ok(CompensationOutcome::OwnershipLost);}
            let row=tx.query_one(&format!("SELECT before_json,before_digest,before_owner_operation_id,after_revision FROM \"{schema}\".control_effects WHERE workspace_id=$1 AND operation_id=$2"),&[&workspace.as_str(),&id.as_str()]).await.map_err(database)?;
            let old:Option<String>=field(&row,0)?;let old_digest:Option<String>=field(&row,1)?;let old_owner:Option<String>=field(&row,2)?;let next=field::<i64>(&row,3)?.checked_add(1).ok_or_else(||corrupt("control.pg.revision_overflow"))?;
            if !compute::restore(&tx,&schema,workspace.as_str(),id.as_str()).await?{return Ok(CompensationOutcome::OwnershipLost);}
            let operation=records::load(&tx,&schema,workspace.as_str(),id.as_str()).await?.ok_or_else(||corrupt("control.pg.operation"))?;
            if !super::typed::compensate(&tx,&schema,&operation).await?{return Ok(CompensationOutcome::OwnershipLost);}
            if !queries::compensate_in(&tx,&schema,&operation).await?{return Ok(CompensationOutcome::OwnershipLost);}
            if let Some(old)=old {
                let expected=old_digest.ok_or_else(||corrupt("control.pg.before_digest"))?;let value:Value=decode(&old)?;
                if CanonicalDigest::of(&value).map_err(|_|corrupt("control.pg.before_digest"))?.as_str()!=expected{return Err(corrupt("control.pg.before_digest"));}
                tx.execute(&format!("UPDATE \"{schema}\".workspace_state SET desired_json=$1,target_revision=$2,desired_digest=$3,owner_operation_id=$4,updated_at=clock_timestamp() WHERE workspace_id=$5"),&[&old,&next,&expected,&old_owner,&workspace.as_str()]).await.map_err(database)?;
            }else {tx.execute(&format!("DELETE FROM \"{schema}\".workspace_state WHERE workspace_id=$1"),&[&workspace.as_str()]).await.map_err(database)?;}
            tx.execute(&format!("UPDATE \"{schema}\".workspace_revision_heads SET revision=$1 WHERE workspace_id=$2"),&[&next,&workspace.as_str()]).await.map_err(database)?;
        }
        tx.execute(&format!("UPDATE \"{schema}\".control_effects SET compensated=true WHERE workspace_id=$1 AND operation_id=$2"),&[&workspace.as_str(),&id.as_str()]).await.map_err(database)?;
        tx.commit().await.map_err(database)?;Ok(CompensationOutcome::Compensated)
    })
}

/// The same sealed-input staging used by live management and source recovery.
pub(super) async fn stage_in(
    tx: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    id: &OperationId,
    workspace: &WorkspaceId,
    expected: u64,
    desired: &Value,
) -> PortResult<OwnedEffectV1> {
    let head = records::lock_workspace(tx, schema, workspace.as_str()).await?;
    records::writer(tx, schema, workspace.as_str(), id.as_str()).await?;
    let operation = records::load(tx, schema, workspace.as_str(), id.as_str())
        .await?
        .ok_or_else(|| corrupt("control.pg.effect_operation"))?;
    if operation.plan.control() != desired || operation.expected_revisions.target != expected {
        return Err(error(
            PortErrorCode::PermissionDenied,
            "control.pg.effect_sealed_input",
        ));
    }
    if let Some((effect, activated, compensated, _)) =
        read_effect(tx, schema, workspace, id).await?
    {
        if compensated || activated && !current(tx, schema, workspace, id, &effect).await? {
            return Err(conflict("control.pg.effect_ownership"));
        }
        return Ok(effect);
    }
    if head != expected {
        return Err(conflict("control.pg.effect_revision"));
    }
    let after = CanonicalDigest::of(&desired).map_err(|_| invalid("control.pg.effect_digest"))?;
    let next = expected
        .checked_add(1)
        .ok_or_else(|| invalid("control.pg.revision_overflow"))?;
    let next_i = revision(next)?;
    let before=tx.query_opt(&format!("SELECT desired_json,desired_digest,owner_operation_id FROM \"{schema}\".workspace_state WHERE workspace_id=$1"),&[&workspace.as_str()]).await.map_err(database)?;
    let before_json = before
        .as_ref()
        .map(|row| field::<String>(row, 0))
        .transpose()?;
    let before_digest = before
        .as_ref()
        .map(|row| field::<String>(row, 1))
        .transpose()?;
    let before_owner = before
        .as_ref()
        .map(|row| field::<Option<String>>(row, 2))
        .transpose()?
        .flatten();
    let encoded = encode(&desired)?;
    let expected_i = revision(expected)?;
    tx.execute(&format!("INSERT INTO \"{schema}\".control_effects(operation_id,workspace_id,before_json,before_digest,before_owner_operation_id,before_revision,after_revision,after_digest,staged_json) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9)"),&[&id.as_str(),&workspace.as_str(),&before_json,&before_digest,&before_owner,&expected_i,&next_i,&after.as_str(),&encoded]).await.map_err(database)?;
    compute::stage(tx, schema, workspace, id, desired).await?;
    super::typed::stage(tx, schema, &operation).await?;
    queries::stage_in(tx, schema, &operation).await?;
    Ok(owned(
        id,
        workspace,
        before_digest.as_deref().map(digest).transpose()?,
        after,
        next,
    ))
}

/// Activate an original effect under the production ownership/revision checks.
pub(super) async fn activate_in(
    tx: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    workspace: &WorkspaceId,
    input: &OwnedEffectV1,
) -> PortResult<OwnedEffectV1> {
    let id = metadata(input, workspace)?;
    let head = records::lock_workspace(tx, schema, workspace.as_str()).await?;
    records::writer(tx, schema, workspace.as_str(), id.as_str()).await?;
    let (effect, activated, compensated, staged) =
        read_effect(tx, schema, workspace, &id)
            .await?
            .ok_or_else(|| error(PortErrorCode::NotFound, "control.pg.effect"))?;
    if input != &effect {
        return Err(error(
            PortErrorCode::PermissionDenied,
            "control.pg.effect_receipt",
        ));
    }
    if compensated {
        return Err(conflict("control.pg.effect_compensated"));
    }
    if activated {
        if !current(tx, schema, workspace, &id, &effect).await? {
            return Err(conflict("control.pg.effect_ownership"));
        }
        return Ok(effect);
    }
    let expected = effect
        .compensation
        .get("after_revision")
        .and_then(Value::as_u64)
        .and_then(|value| value.checked_sub(1))
        .ok_or_else(|| corrupt("control.pg.effect_revision"))?;
    if head != expected {
        return Err(conflict("control.pg.activate_revision"));
    }
    let operation = records::load(tx, schema, workspace.as_str(), id.as_str())
        .await?
        .ok_or_else(|| corrupt("control.pg.operation"))?;
    compute::activate(tx, schema, workspace.as_str(), id.as_str()).await?;
    super::typed::activate(tx, schema, &operation).await?;
    queries::activate_in(tx, schema, &operation).await?;
    let next = revision(expected + 1)?;
    let after = effect
        .after_fingerprint
        .as_ref()
        .ok_or_else(|| corrupt("control.pg.effect_digest"))?;
    tx.execute(&format!("INSERT INTO \"{schema}\".workspace_state(workspace_id,desired_json,target_revision,desired_digest,owner_operation_id) VALUES($1,$2,$3,$4,$5) ON CONFLICT(workspace_id) DO UPDATE SET desired_json=excluded.desired_json,target_revision=excluded.target_revision,desired_digest=excluded.desired_digest,owner_operation_id=excluded.owner_operation_id,updated_at=clock_timestamp()"),&[&workspace.as_str(),&staged,&next,&after.as_str(),&id.as_str()]).await.map_err(database)?;
    tx.execute(
        &format!(
            "UPDATE \"{schema}\".workspace_revision_heads SET revision=$1 WHERE workspace_id=$2"
        ),
        &[&next, &workspace.as_str()],
    )
    .await
    .map_err(database)?;
    tx.execute(&format!("UPDATE \"{schema}\".control_effects SET activated=true WHERE operation_id=$1 AND workspace_id=$2"),&[&id.as_str(),&workspace.as_str()]).await.map_err(database)?;
    Ok(effect)
}
