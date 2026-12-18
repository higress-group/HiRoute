//! Resume original sealed pure Control stages through their actual PG effects.
//! Already committed work is observed; no fresh command acceptance is created.
use super::{compute, effects, operations, records, sql::*};
use deadpool_postgres::Transaction;
use hiroute_domain::*;

pub(crate) struct RecoveredActivation {
    pub workspace: String,
    pub before_generation: u64,
    pub after_generation: u64,
    pub before_digest: CanonicalDigest,
    pub after_digest: CanonicalDigest,
    pub control_revision: u64,
}
pub(super) fn admitted_plan(
    operation: &OperationV1,
) -> PortResult<Option<ComputeManagementMutation>> {
    let plan = &operation.plan;
    if !plan.external().is_empty()
        || !plan.secrets().is_empty()
        || !plan.runtime().is_empty()
        || !plan.agent_access_grants().is_empty()
        || plan.compute_source().is_some()
        || plan.credential_pool().is_some()
        || plan.worker_dependency_selection().is_some()
        || plan.source_price_change().is_some()
        || plan
            .plan_content_control()
            .map_err(|_| invalid("control.pg.recovery.content"))?
            .is_some()
        || plan
            .draft_legacy_source()
            .map_err(|_| invalid("control.pg.recovery.draft"))?
            .is_some()
    {
        return Err(unavailable(
            "control.pg.recovery.external_authority_required",
        ));
    }
    if plan
        .plan_draft_change()
        .map_err(|_| invalid("control.pg.recovery.draft"))?
        .is_some()
    {
        if operation
            .steps
            .iter()
            .flat_map(|step| &step.effects)
            .any(|effect| effect.kind != OwnedEffectKind::Control)
        {
            return Err(unavailable("control.pg.recovery.effect_authority_required"));
        }
        return Ok(None);
    }
    let mutation: ComputeManagementMutation = serde_json::from_value(
        plan.control()
            .get("compute_management_mutation")
            .ok_or_else(|| unavailable("control.pg.recovery.control_kind"))?
            .clone(),
    )
    .map_err(|_| invalid("control.pg.recovery.mutation"))?;
    if mutation.key_budgets().is_some() {
        return Err(unavailable(
            "control.pg.recovery.budget_effect_owner_required",
        ));
    }
    if operation
        .steps
        .iter()
        .flat_map(|step| &step.effects)
        .any(|effect| effect.kind != OwnedEffectKind::Control)
    {
        return Err(unavailable("control.pg.recovery.effect_authority_required"));
    }
    Ok(Some(mutation))
}
async fn committed_effect(
    tx: &Transaction<'_>,
    schema: &str,
    operation: &OperationV1,
) -> PortResult<(OwnedEffectV1, u64)> {
    let mutation = admitted_plan(operation)?;
    let Some((effect, activated, compensated, staged)) =
        effects::read_effect(tx, schema, &operation.workspace_id, &operation.operation_id).await?
    else {
        return Err(unavailable("control.pg.recovery.effect_missing"));
    };
    if !activated
        || compensated
        || decode::<serde_json::Value>(&staged)? != *operation.plan.control()
        || !effects::current(
            tx,
            schema,
            &operation.workspace_id,
            &operation.operation_id,
            &effect,
        )
        .await?
    {
        return Err(conflict("control.pg.recovery.effect_not_committed"));
    }
    if operation
        .steps
        .iter()
        .flat_map(|step| &step.effects)
        .any(|recorded| recorded != &effect)
    {
        return Err(conflict("control.pg.recovery.receipt_identity"));
    }
    if let Some(mutation) = mutation {
        let state = compute::load(
            tx,
            schema,
            operation.workspace_id.as_str(),
            mutation.source_id(),
        )
        .await?;
        if state.as_ref().map(|(state, _)| &state.source) != mutation.desired()
            || state
                .as_ref()
                .is_some_and(|(_, owner)| owner != operation.operation_id.as_str())
        {
            return Err(conflict("control.pg.recovery.source_owner"));
        }
        if let Some((state, _)) = state
            && (mutation
                .preferences()
                .is_some_and(|(_, after)| &state.preferences != after)
                || mutation
                    .network()
                    .is_some_and(|change| state.network != change.after)
                || mutation.api_link_change().is_some_and(|(_, after)| {
                    state.api_links != after.clone().into_iter().collect::<Vec<_>>()
                }))
        {
            return Err(conflict("control.pg.recovery.companion_state"));
        }
    }
    let revision = effect
        .compensation
        .get("after_revision")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| invalid("control.pg.recovery.effect_revision"))?;
    Ok((effect, revision))
}

pub(crate) async fn resume_committed_activation(
    tx: &Transaction<'_>,
    schema: &str,
    id: &str,
) -> PortResult<RecoveredActivation> {
    let mut operation = super::load_imported_operation_in(tx, schema, id).await?;
    if operation.state != OperationState::Activating
        || operation.steps.iter().any(|step| {
            step.kind != OperationStepKind::Activate && step.status != OperationStepStatus::Applied
        })
        || !matches!(
            operation.step(OperationStepKind::Activate).status,
            OperationStepStatus::Started | OperationStepStatus::Applied
        )
    {
        return Err(unavailable("control.pg.recovery.stage_authority_required"));
    }
    let (effect, control_revision) = committed_effect(tx, schema, &operation).await?;
    let before_generation = operation.generation;
    let before_digest = CanonicalDigest::of(&operation)
        .map_err(|_| invalid("control.pg.recovery.journal_digest"))?;
    records::lock_workspace(tx, schema, operation.workspace_id.as_str()).await?;
    let prepared:bool=tx.query_one(&format!("SELECT EXISTS(SELECT 1 FROM \"{schema}\".publication_heads WHERE workspace_id=$1 AND prepared_revision IS NOT NULL)"),&[&operation.workspace_id.as_str()]).await.map_err(database)?.get(0);
    if prepared {
        return Err(unavailable(
            "control.pg.recovery.publication_owner_required",
        ));
    }
    tx.execute(&format!("INSERT INTO \"{schema}\".writer_claim(workspace_id,operation_id) VALUES($1,$2) ON CONFLICT(workspace_id) DO NOTHING"),&[&operation.workspace_id.as_str(),&operation.operation_id.as_str()]).await.map_err(database)?;
    records::writer(
        tx,
        schema,
        operation.workspace_id.as_str(),
        operation.operation_id.as_str(),
    )
    .await?;
    let stage = operation.step_mut(OperationStepKind::MaterializeSources);
    if stage.effects.is_empty() {
        stage.effects.push(effect)
    }
    operation.step_mut(OperationStepKind::Activate).status = OperationStepStatus::Applied;
    operation
        .transition(OperationState::Succeeded)
        .map_err(|_| invalid("control.pg.recovery.transition"))?;
    let (generation, revision) = operations::finish_operation_in(tx, schema, &operation).await?;
    if revision != control_revision {
        return Err(conflict("control.pg.recovery.revision_changed"));
    }
    operation.acknowledge_journal_commit(generation);
    operations::finalize_operation_in(tx, schema, &operation).await?;
    super::queries::validate_finished_control_in(tx, schema, &operation).await?;
    let after_digest = CanonicalDigest::of(&operation)
        .map_err(|_| invalid("control.pg.recovery.journal_digest"))?;
    Ok(RecoveredActivation {
        workspace: operation.workspace_id.to_string(),
        before_generation,
        after_generation: generation,
        before_digest,
        after_digest,
        control_revision,
    })
}

pub(crate) async fn verified_completed_activation(
    tx: &Transaction<'_>,
    schema: &str,
    id: &str,
) -> PortResult<(String, u64, CanonicalDigest, u64)> {
    let operation = super::load_imported_operation_in(tx, schema, id).await?;
    if operation.state == OperationState::RolledBack {
        let revision =
            super::import_draft_rollback::verified_compensated_draft(tx, schema, &operation)
                .await?;
        return Ok((
            operation.workspace_id.to_string(),
            operation.generation,
            CanonicalDigest::of(&operation)
                .map_err(|_| invalid("control.pg.recovery.journal_digest"))?,
            revision,
        ));
    }
    if operation.state != OperationState::Succeeded
        || operation
            .steps
            .iter()
            .any(|step| step.status != OperationStepStatus::Applied)
    {
        return Err(conflict("control.pg.recovery.not_completed"));
    }
    let (_, revision) = committed_effect(tx, schema, &operation).await?;
    super::queries::validate_finished_control_in(tx, schema, &operation).await?;
    let pending: bool = tx
        .query_one(
            &format!(
                "SELECT finalization_pending FROM \"{schema}\".operations WHERE operation_id=$1"
            ),
            &[&id],
        )
        .await
        .map_err(database)?
        .get(0);
    if pending {
        return Err(conflict("control.pg.recovery.finalization_pending"));
    }
    Ok((
        operation.workspace_id.to_string(),
        operation.generation,
        CanonicalDigest::of(&operation)
            .map_err(|_| invalid("control.pg.recovery.journal_digest"))?,
        revision,
    ))
}

fn admitted_prefix(operation: &OperationV1) -> PortResult<()> {
    if operation.state == OperationState::Accepted {
        if operation
            .steps
            .iter()
            .any(|step| step.status != OperationStepStatus::Pending)
        {
            return Err(conflict("control.pg.recovery.journal_prefix"));
        }
        return Ok(());
    }
    let phase = OperationStepKind::ALL
        .iter()
        .position(|kind| kind.state() == operation.state)
        .ok_or_else(|| unavailable("control.pg.recovery.rollback_owner_required"))?;
    for (index, step) in operation.steps.iter().enumerate() {
        let valid = if index < phase {
            step.status == OperationStepStatus::Applied
        } else if index == phase {
            matches!(
                step.status,
                OperationStepStatus::Started | OperationStepStatus::Applied
            )
        } else {
            step.status == OperationStepStatus::Pending
        };
        if !valid {
            return Err(conflict("control.pg.recovery.journal_prefix"));
        }
    }
    Ok(())
}

/// Resume the already accepted pure Control plan using the same production
/// staging, activation and terminal transaction as live management. All other
/// stages are proven empty by admitted_plan; no new authorization is invented.
pub(crate) async fn resume_original_control(
    tx: &Transaction<'_>,
    schema: &str,
    id: &str,
) -> PortResult<RecoveredActivation> {
    let mut operation = super::load_imported_operation_in(tx, schema, id).await?;
    if matches!(
        operation.state,
        OperationState::RollingBack | OperationState::NeedsAttention
    ) {
        return super::import_draft_rollback::resume_compensated_draft(tx, schema, operation).await;
    }
    admitted_plan(&operation)?;
    admitted_prefix(&operation)?;
    let before_generation = operation.generation;
    let before_digest = CanonicalDigest::of(&operation)
        .map_err(|_| invalid("control.pg.recovery.journal_digest"))?;
    records::lock_workspace(tx, schema, operation.workspace_id.as_str()).await?;
    let prepared:bool=tx.query_one(&format!("SELECT EXISTS(SELECT 1 FROM \"{schema}\".publication_heads WHERE workspace_id=$1 AND prepared_revision IS NOT NULL)"),&[&operation.workspace_id.as_str()]).await.map_err(database)?.get(0);
    if prepared {
        return Err(unavailable(
            "control.pg.recovery.publication_owner_required",
        ));
    }
    tx.execute(&format!("INSERT INTO \"{schema}\".writer_claim(workspace_id,operation_id) VALUES($1,$2) ON CONFLICT(workspace_id) DO NOTHING"),&[&operation.workspace_id.as_str(),&operation.operation_id.as_str()]).await.map_err(database)?;
    records::writer(tx, schema, operation.workspace_id.as_str(), id).await?;
    let existing =
        effects::read_effect(tx, schema, &operation.workspace_id, &operation.operation_id).await?;
    if existing
        .as_ref()
        .is_some_and(|(_, _, compensated, _)| *compensated)
    {
        return Err(unavailable("control.pg.recovery.rollback_owner_required"));
    }
    if existing.is_none()
        && (operation.step(OperationStepKind::MaterializeSources).status
            == OperationStepStatus::Applied
            || operation.steps.iter().any(|step| !step.effects.is_empty()))
    {
        return Err(conflict("control.pg.recovery.recorded_effect_missing"));
    }
    let effect = if let Some((effect, true, false, _)) = existing.as_ref() {
        committed_effect(tx, schema, &operation).await?;
        effect.clone()
    } else {
        // Local's generic staged row is imported, but its typed before/after
        // companion is reconstructed through the real PG stage on the unchanged
        // source before-state. It is not a new business command.
        if existing.is_some() {
            let staged:bool=tx.query_one(&format!("SELECT EXISTS(SELECT 1 FROM \"{schema}\".compute_management_effects WHERE operation_id=$1)"),&[&id]).await.map_err(database)?.get(0);
            if staged {
                return Err(conflict("control.pg.recovery.staged_projection_owner"));
            }
            compute::stage(
                tx,
                schema,
                &operation.workspace_id,
                &operation.operation_id,
                operation.plan.control(),
            )
            .await?;
        }
        let effect = effects::stage_in(
            tx,
            schema,
            &operation.operation_id,
            &operation.workspace_id,
            operation.expected_revisions.target,
            operation.plan.control(),
        )
        .await?;
        if operation
            .steps
            .iter()
            .flat_map(|step| &step.effects)
            .any(|recorded| recorded != &effect)
        {
            return Err(conflict("control.pg.recovery.receipt_identity"));
        }
        effects::activate_in(tx, schema, &operation.workspace_id, &effect).await?
    };
    for kind in OperationStepKind::ALL {
        if operation.step(kind).status == OperationStepStatus::Applied
            && kind != OperationStepKind::Activate
        {
            continue;
        }
        if operation.state != kind.state() {
            operation
                .transition(kind.state())
                .map_err(|_| invalid("control.pg.recovery.transition"))?;
        }
        let step = operation.step_mut(kind);
        if step.status == OperationStepStatus::Pending {
            step.attempts = step.attempts.saturating_add(1)
        }
        step.status = OperationStepStatus::Applied;
        step.terminal_result = Some("applied".into());
        if kind == OperationStepKind::MaterializeSources && step.effects.is_empty() {
            step.effects.push(effect.clone())
        }
    }
    let (_, control_revision) = committed_effect(tx, schema, &operation).await?;
    operation
        .transition(OperationState::Succeeded)
        .map_err(|_| invalid("control.pg.recovery.transition"))?;
    let (generation, revision) = operations::finish_operation_in(tx, schema, &operation).await?;
    if revision != control_revision {
        return Err(conflict("control.pg.recovery.revision_changed"));
    }
    operation.acknowledge_journal_commit(generation);
    operations::finalize_operation_in(tx, schema, &operation).await?;
    super::queries::validate_finished_control_in(tx, schema, &operation).await?;
    Ok(RecoveredActivation {
        workspace: operation.workspace_id.to_string(),
        before_generation,
        after_generation: generation,
        before_digest,
        after_digest: CanonicalDigest::of(&operation)
            .map_err(|_| invalid("control.pg.recovery.journal_digest"))?,
        control_revision,
    })
}
