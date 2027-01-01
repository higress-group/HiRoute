use super::*;

fn plan_error(value: PortError) -> PlanVersionError {
    match value.code {
        PortErrorCode::NotFound => PlanVersionError::Unavailable,
        PortErrorCode::Conflict => PlanVersionError::Conflict,
        PortErrorCode::Corrupt | PortErrorCode::InvalidData | PortErrorCode::PermissionDenied => {
            PlanVersionError::Invalid
        }
        _ => PlanVersionError::StorageUnavailable,
    }
}
pub(in super::super) async fn heads_in<C: deadpool_postgres::GenericClient + Sync>(
    client: &C,
    schema: &str,
    workspace: &WorkspaceId,
) -> PortResult<Vec<PlanHeadV1>> {
    let rows = client.query(&format!("SELECT plan_id,head_json,head_revision FROM \"{schema}\".plan_heads WHERE workspace_id=$1 ORDER BY plan_id"), &[&workspace.as_str()]).await.map_err(database)?;
    rows.iter()
        .map(|row| {
            let value: PlanHeadV1 = decode(&field::<String>(row, 1)?)?;
            value.validate().map_err(|_| corrupt("plans.pg.head"))?;
            if value.reference.workspace_id != *workspace
                || value.reference.plan_id.as_str() != field::<String>(row, 0)?
                || value.head_revision != unsigned(field(row, 2)?)?
            {
                return Err(corrupt("plans.pg.head_identity"));
            }
            Ok(value)
        })
        .collect()
}
impl PgControlRepository {
    pub fn published_plan_versions(
        &self,
        workspace: &WorkspaceId,
    ) -> PortResult<Vec<PlanVersionV1>> {
        self.published_plan_versions_matching(workspace, None, None)
    }

    pub fn published_plan_versions_for_trust(
        &self,
        workspace: &WorkspaceId,
        plan_id: &AgentPlanId,
        content_revision: Option<u64>,
    ) -> PortResult<Vec<PlanVersionV1>> {
        self.published_plan_versions_matching(workspace, Some(plan_id), content_revision)
    }

    fn published_plan_versions_matching(
        &self,
        workspace: &WorkspaceId,
        plan_id: Option<&AgentPlanId>,
        content_revision: Option<u64>,
    ) -> PortResult<Vec<PlanVersionV1>> {
        self.check_workspace(workspace)?;
        let schema = self.schema().to_owned();
        let workspace = workspace.clone();
        let plan_id = plan_id.map(|id| id.as_str().to_owned());
        let content_revision = content_revision.map(revision).transpose()?;
        self.run(move |pool| async move {
            let client = pool.get().await.map_err(|_| unavailable("plans.pg.acquire"))?;
            let rows = client.query(
                &format!("SELECT plan_id,content_revision,content_digest,version_json FROM \"{schema}\".plan_versions \
                    WHERE workspace_id=$1 AND state='published' \
                    AND ($2::text IS NULL OR plan_id=$2) AND ($3::bigint IS NULL OR content_revision=$3) \
                    ORDER BY plan_id,content_revision LIMIT 10001"),
                &[&workspace.as_str(), &plan_id, &content_revision],
            ).await.map_err(database)?;
            if rows.len() > 10000 { return Err(invalid("plans.pg.version_bound")); }
            rows.iter().map(|row| {
                let value: PlanVersionV1 = decode(&field::<String>(row,3)?)?;
                value.validate().map_err(|_|corrupt("plans.pg.version"))?;
                if value.reference.workspace_id != workspace || value.reference.plan_id.as_str() != field::<String>(row,0)? || value.reference.content_revision != unsigned(field(row,1)?)? || value.reference.content_digest.as_str() != field::<String>(row,2)? { return Err(corrupt("plans.pg.version_identity")); }
                Ok(value)
            }).collect()
        })
    }
    pub fn plan_heads(&self, workspace: &WorkspaceId) -> PortResult<Vec<PlanHeadV1>> {
        self.check_workspace(workspace)?;
        let schema = self.schema().to_owned();
        let workspace = workspace.clone();
        self.run(move |pool| async move {
            let client = pool
                .get()
                .await
                .map_err(|_| unavailable("plans.pg.acquire"))?;
            heads_in(&client, &schema, &workspace).await
        })
    }
    pub fn plan_drafts(&self, workspace: &WorkspaceId) -> PortResult<Vec<PlanDraftV1>> {
        self.check_workspace(workspace)?;
        let schema = self.schema().to_owned();
        let workspace = workspace.clone();
        self.run(move |pool| async move {
            let client = pool.get().await.map_err(|_|unavailable("plans.pg.acquire"))?;
            let rows = client.query(&format!("SELECT draft_id,draft_json,revision FROM \"{schema}\".plan_drafts WHERE workspace_id=$1 ORDER BY draft_id"), &[&workspace.as_str()]).await.map_err(database)?;
            rows.iter().map(|row| {
                let value: PlanDraftV1 = decode(&field::<String>(row,1)?)?;
                value.validate().map_err(|_|corrupt("plans.pg.draft"))?;
                if value.workspace_id != workspace || value.draft_id != field::<String>(row,0)? || value.revision != unsigned(field(row,2)?)? { return Err(corrupt("plans.pg.draft_identity")); }
                Ok(value)
            }).collect()
        })
    }
}
impl PlanManagementReadPort for PgControlRepository {
    fn published_plan_versions(
        &self,
        workspace: &WorkspaceId,
    ) -> Result<Vec<PlanVersionV1>, PlanVersionError> {
        PgControlRepository::published_plan_versions(self, workspace).map_err(plan_error)
    }
    fn plan_heads(&self, workspace: &WorkspaceId) -> Result<Vec<PlanHeadV1>, PlanVersionError> {
        PgControlRepository::plan_heads(self, workspace).map_err(plan_error)
    }
    fn plan_head(
        &self,
        workspace: &WorkspaceId,
        id: &AgentPlanId,
    ) -> Result<Option<PlanHeadV1>, PlanVersionError> {
        PgControlRepository::plan_head(self, workspace, id).map_err(plan_error)
    }
    fn plan_drafts(&self, workspace: &WorkspaceId) -> Result<Vec<PlanDraftV1>, PlanVersionError> {
        PgControlRepository::plan_drafts(self, workspace).map_err(plan_error)
    }
    fn plan_draft(
        &self,
        workspace: &WorkspaceId,
        id: &str,
    ) -> Result<Option<PlanDraftV1>, PlanVersionError> {
        PgControlRepository::plan_draft(self, workspace, id).map_err(plan_error)
    }
    fn lookup_exact_plan_version(
        &self,
        reference: &PlanExecutionRef,
    ) -> Result<PlanVersionV1, PlanVersionError> {
        PgControlRepository::lookup_exact_plan_version(self, reference).map_err(plan_error)
    }
}
impl SourcePriceReadPort for PgControlRepository {
    fn source_price_override(
        &self,
        target: &PriceTargetV1,
    ) -> PortResult<Option<SourcePriceOverrideV1>> {
        PgControlRepository::source_price_override(self, target)
    }
    fn source_price_overrides(
        &self,
        workspace: &WorkspaceId,
    ) -> PortResult<Vec<SourcePriceOverrideV1>> {
        PgControlRepository::source_price_overrides(self, workspace)
    }
    fn price_source_bindings(&self) -> PortResult<Vec<(ComputeSourceV1, SourceBindingV1)>> {
        let schema = self.schema().to_owned();
        let workspace = self.workspace().clone();
        self.run(move |pool| async move {
            let client = pool.get().await.map_err(|_|unavailable("prices.pg.acquire"))?;
            let rows = client.query(&format!("SELECT s.source_json,s.source_digest,b.binding_json,b.binding_digest,s.source_id,b.binding_id FROM \"{schema}\".compute_sources s JOIN \"{schema}\".source_bindings b ON b.workspace_id=s.workspace_id AND b.source_id=s.source_id WHERE s.workspace_id=$1 ORDER BY b.binding_id"), &[&workspace.as_str()]).await.map_err(database)?;
            rows.iter().map(|row| {
                let source: ComputeSourceV1 = decode(&field::<String>(row,0)?)?;
                let binding: SourceBindingV1 = decode(&field::<String>(row,2)?)?;
                source.validate_shape().map_err(|_|corrupt("prices.pg.source"))?;
                binding.validate_shape().map_err(|_|corrupt("prices.pg.binding"))?;
                if source.source_id != field::<String>(row,4)? || binding.binding_id != field::<String>(row,5)? || binding.source_id != source.source_id || binding.source_identity_digest != source.identity_digest || CanonicalDigest::of(&source).map_err(|_|corrupt("prices.pg.digest"))?.as_str() != field::<String>(row,1)? || CanonicalDigest::of(&binding).map_err(|_|corrupt("prices.pg.digest"))?.as_str() != field::<String>(row,3)? { return Err(corrupt("prices.pg.binding_identity")); }
                Ok((source,binding))
            }).collect()
        })
    }
}
