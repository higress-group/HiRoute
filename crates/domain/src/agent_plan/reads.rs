//! Management reads shared by local and PostgreSQL repositories; no write authority.
use super::{
    AgentPlanId, PlanDraftV1, PlanExecutionRef, PlanHeadV1, PlanVersionError, PlanVersionV1,
};
use crate::WorkspaceId;

pub trait PlanManagementReadPort {
    fn published_plan_versions(
        &self,
        workspace: &WorkspaceId,
    ) -> Result<Vec<PlanVersionV1>, PlanVersionError>;
    fn plan_drafts(&self, workspace: &WorkspaceId) -> Result<Vec<PlanDraftV1>, PlanVersionError>;
    fn plan_draft(
        &self,
        workspace: &WorkspaceId,
        id: &str,
    ) -> Result<Option<PlanDraftV1>, PlanVersionError>;
    fn plan_head(
        &self,
        workspace: &WorkspaceId,
        id: &AgentPlanId,
    ) -> Result<Option<PlanHeadV1>, PlanVersionError>;
    fn plan_heads(&self, workspace: &WorkspaceId) -> Result<Vec<PlanHeadV1>, PlanVersionError>;
    fn lookup_exact_plan_version(
        &self,
        reference: &PlanExecutionRef,
    ) -> Result<PlanVersionV1, PlanVersionError>;
}
