//! Close only a current draft rollback whose actual compensation already exists.
//! This reader does not compensate resources or infer completion from a flag.
use super::{effects, import_recovery, operations, queries, records, sql::*};
use deadpool_postgres::Transaction;
use hiroute_domain::*;

pub(super) async fn verified_compensated_draft(
    tx: &Transaction<'_>,
    schema: &str,
    operation: &OperationV1,
) -> PortResult<u64> {
    if import_recovery::admitted_plan(operation)?.is_some()
        || !operation
            .steps
            .iter()
            .all(|step| step.status == OperationStepStatus::Compensated)
        || !matches!(
            operation.state,
            OperationState::RollingBack
                | OperationState::NeedsAttention
                | OperationState::RolledBack
        )
    {
        return Err(unavailable("control.pg.recovery.rollback_owner_required"));
    }
    let (effect, activated, compensated, staged) =
        effects::read_effect(tx, schema, &operation.workspace_id, &operation.operation_id)
            .await?
            .ok_or_else(|| unavailable("control.pg.recovery.effect_missing"))?;
    let recorded = operation
        .steps
        .iter()
        .flat_map(|step| &step.effects)
        .collect::<Vec<_>>();
    if !compensated
        || recorded.is_empty()
        || recorded.iter().any(|value| *value != &effect)
        || decode::<serde_json::Value>(&staged)? != *operation.plan.control()
    {
        return Err(conflict("control.pg.recovery.rollback_receipt"));
    }
    let before = tx.query_one(&format!("SELECT before_json,before_digest,before_owner_operation_id,before_revision,after_revision FROM \"{schema}\".control_effects WHERE operation_id=$1 AND workspace_id=$2"), &[&operation.operation_id.as_str(), &operation.workspace_id.as_str()]).await.map_err(database)?;
    let before_revision = unsigned(field(&before, 3)?)?;
    let after_revision = unsigned(field(&before, 4)?)?;
    if before_revision != operation.expected_revisions.target
        || before_revision.checked_add(1) != Some(after_revision)
    {
        return Err(conflict("control.pg.recovery.rollback_revision"));
    }
    let revision = if activated {
        after_revision
            .checked_add(1)
            .ok_or_else(|| corrupt("control.pg.recovery.rollback_revision"))?
    } else {
        before_revision
    };
    if records::revisions(tx, schema, operation.workspace_id.as_str())
        .await?
        .target
        != revision
    {
        return Err(conflict("control.pg.recovery.rollback_head"));
    }
    let current = tx.query_opt(&format!("SELECT desired_json,desired_digest,owner_operation_id,target_revision FROM \"{schema}\".workspace_state WHERE workspace_id=$1"), &[&operation.workspace_id.as_str()]).await.map_err(database)?;
    let before_json: Option<String> = field(&before, 0)?;
    let before_digest: Option<String> = field(&before, 1)?;
    let before_owner: Option<String> = field(&before, 2)?;
    match (before_json, current) {
        (Some(before_json), Some(current)) => {
            let expected: serde_json::Value = decode(&before_json)?;
            let expected_digest = CanonicalDigest::of(&expected)
                .map_err(|_| corrupt("control.pg.recovery.rollback_digest"))?;
            let actual: serde_json::Value = decode(&field::<String>(&current, 0)?)?;
            // Current Local compensation records the restoring original Operation
            // as workspace owner; an unactivated stage retains the prior owner.
            let owner = if activated {
                Some(operation.operation_id.as_str())
            } else {
                before_owner.as_deref()
            };
            if before_digest.as_deref() != Some(expected_digest.as_str())
                || effect.before_fingerprint.as_ref() != Some(&expected_digest)
                || actual != expected
                || field::<String>(&current, 1)? != expected_digest.as_str()
                || field::<Option<String>>(&current, 2)?.as_deref() != owner
                || unsigned(field(&current, 3)?)? != revision
            {
                return Err(conflict("control.pg.recovery.rollback_before_state"));
            }
        }
        (None, None)
            if before_digest.is_none()
                && before_owner.is_none()
                && effect.before_fingerprint.is_none() => {}
        _ => return Err(conflict("control.pg.recovery.rollback_before_state")),
    }
    queries::validate_unfinished_draft(tx, schema, operation).await?;
    if operation.state == OperationState::RolledBack {
        let unresolved: bool = tx.query_one(&format!("SELECT finalization_pending OR EXISTS(SELECT 1 FROM \"{schema}\".writer_claim WHERE operation_id=$1) FROM \"{schema}\".operations WHERE operation_id=$1"), &[&operation.operation_id.as_str()]).await.map_err(database)?.get(0);
        if unresolved {
            return Err(conflict("control.pg.recovery.finalization_pending"));
        }
    }
    Ok(revision)
}

pub(super) async fn resume_compensated_draft(
    tx: &Transaction<'_>,
    schema: &str,
    mut operation: OperationV1,
) -> PortResult<import_recovery::RecoveredActivation> {
    records::lock_workspace(tx, schema, operation.workspace_id.as_str()).await?;
    // The import caller proved the retained source writer claim before entering
    // this transaction. Reclaim only that same workspace/Operation identity.
    tx.execute(&format!("INSERT INTO \"{schema}\".writer_claim(workspace_id,operation_id) VALUES($1,$2) ON CONFLICT(workspace_id) DO NOTHING"), &[&operation.workspace_id.as_str(), &operation.operation_id.as_str()]).await.map_err(database)?;
    records::writer(
        tx,
        schema,
        operation.workspace_id.as_str(),
        operation.operation_id.as_str(),
    )
    .await?;
    let prepared: bool = tx.query_one(&format!("SELECT EXISTS(SELECT 1 FROM \"{schema}\".publication_heads WHERE workspace_id=$1 AND prepared_revision IS NOT NULL)"), &[&operation.workspace_id.as_str()]).await.map_err(database)?.get(0);
    if prepared {
        return Err(unavailable(
            "control.pg.recovery.publication_owner_required",
        ));
    }
    let control_revision = verified_compensated_draft(tx, schema, &operation).await?;
    let before_generation = operation.generation;
    let before_digest = CanonicalDigest::of(&operation)
        .map_err(|_| invalid("control.pg.recovery.journal_digest"))?;
    operation
        .transition(OperationState::RolledBack)
        .map_err(|_| invalid("control.pg.recovery.transition"))?;
    let (generation, revision) = operations::finish_operation_in(tx, schema, &operation).await?;
    if revision != control_revision {
        return Err(conflict("control.pg.recovery.revision_changed"));
    }
    operation.acknowledge_journal_commit(generation);
    operations::finalize_operation_in(tx, schema, &operation).await?;
    verified_compensated_draft(tx, schema, &operation).await?;
    Ok(import_recovery::RecoveredActivation {
        workspace: operation.workspace_id.to_string(),
        before_generation,
        after_generation: generation,
        before_digest,
        after_digest: CanonicalDigest::of(&operation)
            .map_err(|_| invalid("control.pg.recovery.journal_digest"))?,
        control_revision,
    })
}
