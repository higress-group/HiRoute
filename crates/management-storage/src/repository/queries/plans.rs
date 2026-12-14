use super::*;
use deadpool_postgres::GenericClient;
use serde_json::Value;
use std::collections::BTreeSet;

async fn head<C: GenericClient + Sync>(
    db: &C,
    schema: &str,
    workspace: &WorkspaceId,
    id: &AgentPlanId,
) -> PortResult<Option<PlanHeadV1>> {
    let row = db.query_opt(&format!("SELECT head_json,head_revision FROM \"{schema}\".plan_heads WHERE workspace_id=$1 AND plan_id=$2"), &[&workspace.as_str(), &id.as_str()]).await.map_err(database)?;
    row.map(|row| {
        let value: PlanHeadV1 = decode(&field::<String>(&row, 0)?)?;
        value.validate().map_err(|_| corrupt("plans.pg.head"))?;
        if value.reference.workspace_id != *workspace
            || value.reference.plan_id != *id
            || value.head_revision != unsigned(field(&row, 1)?)?
        {
            return Err(corrupt("plans.pg.head_identity"));
        }
        Ok(value)
    })
    .transpose()
}
pub(super) async fn version<C: GenericClient + Sync>(
    db: &C,
    schema: &str,
    reference: &PlanExecutionRef,
    published: bool,
) -> PortResult<PlanVersionV1> {
    reference
        .validate()
        .map_err(|_| invalid("plans.pg.reference"))?;
    let row = db.query_opt(&format!("SELECT version_json,content_digest,state FROM \"{schema}\".plan_versions WHERE workspace_id=$1 AND plan_id=$2 AND content_revision=$3"), &[&reference.workspace_id.as_str(), &reference.plan_id.as_str(), &revision(reference.content_revision)?]).await.map_err(database)?.ok_or_else(||error(PortErrorCode::NotFound,"plans.pg.version"))?;
    if field::<String>(&row, 1)? != reference.content_digest.as_str() {
        return Err(conflict("plans.pg.version_digest"));
    }
    if published && field::<String>(&row, 2)? != "published" {
        return Err(error(PortErrorCode::NotFound, "plans.pg.prepared"));
    }
    let value: PlanVersionV1 = decode(&field::<String>(&row, 0)?)?;
    value.validate().map_err(|_| corrupt("plans.pg.version"))?;
    if value.reference != *reference {
        return Err(corrupt("plans.pg.version_identity"));
    }
    Ok(value)
}
async fn draft<C: GenericClient + Sync>(
    db: &C,
    schema: &str,
    workspace: &WorkspaceId,
    id: &str,
) -> PortResult<Option<PlanDraftV1>> {
    let row = db.query_opt(&format!("SELECT draft_json,revision FROM \"{schema}\".plan_drafts WHERE workspace_id=$1 AND draft_id=$2"), &[&workspace.as_str(), &id]).await.map_err(database)?;
    row.map(|row| {
        let value: PlanDraftV1 = decode(&field::<String>(&row, 0)?)?;
        value.validate().map_err(|_| corrupt("plans.pg.draft"))?;
        if value.workspace_id != *workspace
            || value.draft_id != id
            || value.revision != unsigned(field(&row, 1)?)?
        {
            return Err(corrupt("plans.pg.draft_identity"));
        }
        Ok(value)
    })
    .transpose()
}
pub(super) async fn stage(
    db: &Transaction<'_>,
    schema: &str,
    operation: &OperationV1,
) -> PortResult<()> {
    let content = operation
        .plan
        .plan_content_control()
        .map_err(|_| invalid("plans.pg.content"))?;
    if operation
        .plan
        .draft_legacy_source()
        .map_err(|_| invalid("plans.pg.legacy"))?
        .is_some()
        || content
            .as_ref()
            .is_some_and(|value| value.legacy_source.is_some())
    {
        // Adoption requires the active publication authority owned by the publication repository.
        return Err(unavailable("plans.pg.legacy_publication_required"));
    }
    let Some(content) = content else {
        return Ok(());
    };
    let value = content.plan_version;
    value.validate().map_err(|_| invalid("plans.pg.version"))?;
    let r = &value.reference;
    if r.workspace_id != operation.workspace_id {
        return Err(invalid("plans.pg.workspace"));
    }
    if head(db, schema, &r.workspace_id, &r.plan_id).await? != content.before_head {
        return Err(conflict("plans.pg.head_cas"));
    }
    let row = db.query_opt(&format!("SELECT version_json,owner_operation_id FROM \"{schema}\".plan_versions WHERE workspace_id=$1 AND plan_id=$2 AND content_revision=$3"), &[&r.workspace_id.as_str(), &r.plan_id.as_str(), &revision(r.content_revision)?]).await.map_err(database)?;
    if let Some(row) = row {
        if version(db, schema, r, false).await? != value {
            return Err(conflict("plans.pg.version_cas"));
        }
        // A lifecycle operation uses the immutable version's original owner.
        if !content
            .before_head
            .as_ref()
            .is_some_and(|h| h.reference == *r)
            && field::<String>(&row, 1)? != operation.operation_id.as_str()
        {
            return Err(conflict("plans.pg.version_owner"));
        }
    } else {
        db.execute(&format!("INSERT INTO \"{schema}\".plan_versions(workspace_id,plan_id,content_revision,content_digest,version_json,state,owner_operation_id) VALUES($1,$2,$3,$4,$5,'prepared',$6)"), &[&r.workspace_id.as_str(), &r.plan_id.as_str(), &revision(r.content_revision)?, &r.content_digest.as_str(), &encode(&value)?, &operation.operation_id.as_str()]).await.map_err(database)?;
    }
    Ok(())
}
pub(super) async fn finish(
    db: &Transaction<'_>,
    schema: &str,
    operation: &OperationV1,
) -> PortResult<()> {
    if let Some(content) = operation
        .plan
        .plan_content_control()
        .map_err(|_| invalid("plans.pg.content"))?
    {
        if operation.state == OperationState::RolledBack {
            db.execute(&format!("DELETE FROM \"{schema}\".plan_versions WHERE workspace_id=$1 AND owner_operation_id=$2 AND state='prepared'"), &[&operation.workspace_id.as_str(), &operation.operation_id.as_str()]).await.map_err(database)?;
        } else if operation.state == OperationState::Succeeded {
            let desired = &content.plan_head;
            let r = &desired.reference;
            let old = head(db, schema, &r.workspace_id, &r.plan_id).await?;
            if r.workspace_id != operation.workspace_id
                || old != content.before_head
                || old.as_ref().map_or(0, |h| h.head_revision).checked_add(1)
                    != Some(desired.head_revision)
            {
                return Err(conflict("plans.pg.head_cas"));
            }
            if let Some(old) = &old {
                if old.status == PlanLifecycleV1::Deleted
                    || old.model_alias != desired.model_alias
                    || (old.reference != *r
                        && old.reference.content_revision.checked_add(1)
                            != Some(r.content_revision))
                {
                    return Err(conflict("plans.pg.head_transition"));
                }
            } else if r.content_revision != 1 || desired.status != PlanLifecycleV1::Enabled {
                return Err(conflict("plans.pg.initial_head"));
            }
            db.execute(&format!("UPDATE \"{schema}\".plan_versions SET state='published' WHERE workspace_id=$1 AND plan_id=$2 AND content_revision=$3 AND content_digest=$4 AND owner_operation_id=$5"), &[&r.workspace_id.as_str(), &r.plan_id.as_str(), &revision(r.content_revision)?, &r.content_digest.as_str(), &operation.operation_id.as_str()]).await.map_err(database)?;
            let stored = version(db, schema, r, true).await?;
            if stored != content.plan_version
                || stored.compiled.model_alias() != &desired.model_alias
            {
                return Err(conflict("plans.pg.head_version"));
            }
            db.execute(&format!("INSERT INTO \"{schema}\".plan_heads(workspace_id,plan_id,head_revision,head_json) VALUES($1,$2,$3,$4) ON CONFLICT(workspace_id,plan_id) DO UPDATE SET head_revision=excluded.head_revision,head_json=excluded.head_json"), &[&r.workspace_id.as_str(),&r.plan_id.as_str(),&revision(desired.head_revision)?,&encode(desired)?]).await.map_err(database)?;
            if let Some(consumed) = content.consumed_draft {
                db.execute(&format!("DELETE FROM \"{schema}\".plan_drafts WHERE workspace_id=$1 AND draft_id=$2 AND revision=$3"), &[&operation.workspace_id.as_str(),&consumed.draft_id,&revision(consumed.revision)?]).await.map_err(database)?;
            }
        }
    }
    let Some(change) = operation
        .plan
        .plan_draft_change()
        .map_err(|_| invalid("plans.pg.draft_change"))?
    else {
        return Ok(());
    };
    if operation.state != OperationState::Succeeded {
        return Ok(());
    }
    if change.workspace_id != operation.workspace_id
        || draft(db, schema, &change.workspace_id, &change.draft_id)
            .await?
            .map(|v| v.revision)
            != change.expected_revision
    {
        return Err(conflict("plans.pg.draft_cas"));
    }
    if operation
        .plan
        .draft_legacy_source()
        .map_err(|_| invalid("plans.pg.legacy"))?
        .is_some()
    {
        return Err(unavailable("plans.pg.legacy_publication_required"));
    }
    match change.action {
        PlanDraftActionV1::Save { draft } => {
            db.execute(&format!("INSERT INTO \"{schema}\".plan_drafts(workspace_id,draft_id,revision,draft_json) VALUES($1,$2,$3,$4) ON CONFLICT(workspace_id,draft_id) DO UPDATE SET revision=excluded.revision,draft_json=excluded.draft_json"), &[&draft.workspace_id.as_str(),&draft.draft_id,&revision(draft.revision)?,&encode(&draft)?]).await.map_err(database)?;
        }
        PlanDraftActionV1::Discard => {
            db.execute(
                &format!(
                    "DELETE FROM \"{schema}\".plan_drafts WHERE workspace_id=$1 AND draft_id=$2"
                ),
                &[&change.workspace_id.as_str(), &change.draft_id],
            )
            .await
            .map_err(database)?;
        }
    }
    Ok(())
}
fn references(value: &Value, bindings: &BTreeSet<&str>) -> bool {
    match value {
        Value::Object(map) => {
            ["binding_id", "quality_anchor_binding_id"]
                .iter()
                .any(|key| {
                    map.get(*key)
                        .and_then(Value::as_str)
                        .is_some_and(|v| bindings.contains(v))
                })
                || map
                    .get("automatic_reasoning")
                    .and_then(Value::as_object)
                    .is_some_and(|map| map.keys().any(|v| bindings.contains(v.as_str())))
                || map.values().any(|v| references(v, bindings))
        }
        Value::Array(values) => values.iter().any(|v| references(v, bindings)),
        _ => false,
    }
}
pub(in super::super) async fn binding_references_in(
    db: &Transaction<'_>,
    schema: &str,
    workspace: &WorkspaceId,
    bindings: &[String],
) -> PortResult<Vec<String>> {
    if bindings.is_empty() {
        return Ok(Vec::new());
    }
    let bindings = bindings.iter().map(String::as_str).collect::<BTreeSet<_>>();
    let mut result = BTreeSet::new();
    let recovery = db
        .query_opt(
            &format!("SELECT ready FROM \"{schema}\".plan_version_recovery WHERE workspace_id=$1"),
            &[&workspace.as_str()],
        )
        .await
        .map_err(database)?;
    let has_versions = db
        .query_one(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM \"{schema}\".plan_versions WHERE workspace_id=$1)"
            ),
            &[&workspace.as_str()],
        )
        .await
        .map_err(database)?;
    if recovery
        .as_ref()
        .map(|row| field::<bool>(row, 0))
        .transpose()?
        == Some(false)
        || (field::<bool>(&has_versions, 0)? && recovery.is_none())
    {
        return Err(conflict("plans.pg.recovery_required"));
    }
    let heads = db
        .query(
            &format!("SELECT plan_id FROM \"{schema}\".plan_heads WHERE workspace_id=$1"),
            &[&workspace.as_str()],
        )
        .await
        .map_err(database)?;
    for row in heads {
        let id = AgentPlanId::parse(field::<String>(&row, 0)?)
            .map_err(|_| corrupt("plans.pg.head_identity"))?;
        let h = head(db, schema, workspace, &id)
            .await?
            .ok_or_else(|| corrupt("plans.pg.head"))?;
        if h.status != PlanLifecycleV1::Deleted {
            version(db, schema, &h.reference, true)
                .await
                .map_err(|_| corrupt("plans.pg.head_version"))?;
        }
    }
    // Fetch only protected bytes; immutable unheld history does not add decode work.
    let rows = db.query(&format!("WITH protected AS (SELECT plan_id,content_revision FROM \"{schema}\".plan_versions WHERE workspace_id=$1 AND state='prepared' UNION SELECT plan_id,content_revision FROM \"{schema}\".plan_version_holds WHERE workspace_id=$1 UNION SELECT plan_id,(head_json::jsonb#>>'{{reference,content_revision}}')::bigint FROM \"{schema}\".plan_heads WHERE workspace_id=$1 AND head_json::jsonb->>'status'<>'deleted') SELECT v.plan_id,v.content_revision,v.content_digest,v.state,v.version_json FROM protected p JOIN \"{schema}\".plan_versions v ON v.workspace_id=$1 AND v.plan_id=p.plan_id AND v.content_revision=p.content_revision ORDER BY v.plan_id,v.content_revision"), &[&workspace.as_str()]).await.map_err(database)?;
    for row in rows {
        let value: PlanVersionV1 = decode(&field::<String>(&row, 4)?)?;
        value.validate().map_err(|_| corrupt("plans.pg.version"))?;
        let r = &value.reference;
        if r.workspace_id != *workspace
            || r.plan_id.as_str() != field::<String>(&row, 0)?
            || r.content_revision != unsigned(field(&row, 1)?)?
            || r.content_digest.as_str() != field::<String>(&row, 2)?
        {
            return Err(corrupt("plans.pg.version_identity"));
        }
        if references(
            &serde_json::to_value(&value).map_err(|_| corrupt("plans.pg.json"))?,
            &bindings,
        ) {
            result.insert(r.plan_id.as_str().to_owned());
        }
    }
    let rows = db.query(&format!("SELECT draft_id FROM \"{schema}\".plan_drafts WHERE workspace_id=$1 ORDER BY draft_id"), &[&workspace.as_str()]).await.map_err(database)?;
    for row in rows {
        let id: String = field(&row, 0)?;
        let value = draft(db, schema, workspace, &id)
            .await?
            .ok_or_else(|| corrupt("plans.pg.draft"))?;
        if references(
            &serde_json::to_value(value).map_err(|_| corrupt("plans.pg.json"))?,
            &bindings,
        ) {
            result.insert(id);
        }
    }
    Ok(result.into_iter().collect())
}
impl PgControlRepository {
    pub fn plan_head(
        &self,
        workspace: &WorkspaceId,
        id: &AgentPlanId,
    ) -> PortResult<Option<PlanHeadV1>> {
        self.check_workspace(workspace)?;
        let schema = self.schema().to_owned();
        let workspace = workspace.clone();
        let id = id.clone();
        self.run(move |pool| async move {
            let client = pool
                .get()
                .await
                .map_err(|_| unavailable("plans.pg.acquire"))?;
            head(&client, &schema, &workspace, &id).await
        })
    }
    pub fn lookup_exact_plan_version(
        &self,
        reference: &PlanExecutionRef,
    ) -> PortResult<PlanVersionV1> {
        self.check_workspace(&reference.workspace_id)?;
        let schema = self.schema().to_owned();
        let reference = reference.clone();
        self.run(move |pool| async move {
            let client = pool
                .get()
                .await
                .map_err(|_| unavailable("plans.pg.acquire"))?;
            version(&client, &schema, &reference, true).await
        })
    }
    pub fn plan_draft(&self, workspace: &WorkspaceId, id: &str) -> PortResult<Option<PlanDraftV1>> {
        self.check_workspace(workspace)?;
        let schema = self.schema().to_owned();
        let workspace = workspace.clone();
        let id = id.to_owned();
        self.run(move |pool| async move {
            let client = pool
                .get()
                .await
                .map_err(|_| unavailable("plans.pg.acquire"))?;
            draft(&client, &schema, &workspace, &id).await
        })
    }
}

/// Read-back of an original draft completion for recovery; the live finish
/// transaction remains the sole writer/CAS owner.
#[cfg(feature = "offline-import")]
pub(super) async fn validate_finished_draft(
    db: &Transaction<'_>,
    schema: &str,
    operation: &OperationV1,
) -> PortResult<()> {
    let Some(change) = operation
        .plan
        .plan_draft_change()
        .map_err(|_| invalid("plans.pg.recovery.draft"))?
    else {
        return Ok(());
    };
    let current = draft(db, schema, &change.workspace_id, &change.draft_id).await?;
    let matches = match change.action {
        PlanDraftActionV1::Save { draft } => current.as_ref() == Some(draft.as_ref()),
        PlanDraftActionV1::Discard => current.is_none(),
    };
    if !matches {
        return Err(conflict("plans.pg.recovery.result"));
    }
    Ok(())
}

/// Draft mutation is committed only by the successful terminal transaction.
/// A compensated original operation must still observe its accepted CAS input.
#[cfg(feature = "offline-import")]
pub(super) async fn validate_unfinished_draft(
    db: &Transaction<'_>,
    schema: &str,
    operation: &OperationV1,
) -> PortResult<()> {
    let change = operation
        .plan
        .plan_draft_change()
        .map_err(|_| invalid("plans.pg.recovery.draft"))?
        .ok_or_else(|| invalid("plans.pg.recovery.draft_missing"))?;
    if change.workspace_id != operation.workspace_id
        || draft(db, schema, &change.workspace_id, &change.draft_id)
            .await?
            .map(|value| value.revision)
            != change.expected_revision
    {
        return Err(conflict("plans.pg.recovery.before_draft"));
    }
    Ok(())
}
