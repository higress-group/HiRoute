//! Validate immutable stage identity before retaining its independent witness.
use crate::tier1::ReportError;
use hiroute_domain::*;
pub(super) fn merge(
    old: &ExecutionFactEnvelopeV1,
    new: &ExecutionFactEnvelopeV1,
) -> Result<ExecutionFactEnvelopeV1, ReportError> {
    if old.correlation.workspace_id != new.correlation.workspace_id
        || old.correlation.conversation_id != new.correlation.conversation_id
    {
        return Err(ReportError::DataLoss);
    }
    let old_fact = serde_json::to_value(&old.fact).map_err(|_| ReportError::DataLoss)?;
    let new_fact = serde_json::to_value(&new.fact).map_err(|_| ReportError::DataLoss)?;
    for field in [
        "segment_id",
        "plan_id",
        "plan_revision",
        "selected_branch_id",
        "executed_branch_id",
        "model_configuration_id",
        "profile_digest",
        "attribution",
    ] {
        if old_fact.get(field) != new_fact.get(field) {
            return Err(ReportError::DataLoss);
        }
    }
    let old_execution = old_fact.get("branch_execution").filter(|v| !v.is_null());
    let new_execution = new_fact.get("branch_execution").filter(|v| !v.is_null());
    if old_execution
        .zip(new_execution)
        .is_some_and(|(a, b)| a != b)
    {
        return Err(ReportError::DataLoss);
    }
    if old_fact.get("ordinal") == new_fact.get("ordinal")
        && old_fact.get("agent_turn_id") != new_fact.get("agent_turn_id")
    {
        return Err(ReportError::DataLoss);
    }
    Ok(if old_execution.is_none() && new_execution.is_some() {
        new.clone()
    } else {
        old.clone()
    })
}
