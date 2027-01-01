//! Authoritative Plan protection shared by removal preview and transactional writers.
use super::*;

pub(in crate::repository) async fn reference_blockers_in(
    db: &Transaction<'_>,
    schema: &str,
    workspace: &WorkspaceId,
    matches: impl Fn(&Value) -> bool,
) -> PortResult<Vec<PlanReferenceBlockerV1>> {
    let recovery = db
        .query_one(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM \"{schema}\".plan_versions WHERE workspace_id=$1),
                (SELECT ready FROM \"{schema}\".plan_version_recovery WHERE workspace_id=$1)"
            ),
            &[&workspace.as_str()],
        )
        .await
        .map_err(database)?;
    let ready: Option<bool> = field(&recovery, 1)?;
    if ready == Some(false) || (field::<bool>(&recovery, 0)? && ready.is_none()) {
        return Err(conflict("plans.pg.recovery_required"));
    }
    let mut protected = Vec::new();
    let heads = db
        .query(
            &format!(
                "SELECT plan_id FROM \"{schema}\".plan_heads WHERE workspace_id=$1 ORDER BY plan_id"
            ),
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
            protected.push((
                version(db, schema, &h.reference, true).await?,
                PlanReferenceProtectionV1::CurrentHead,
            ));
        }
    }
    // Holds, including expired/unconfirmed holds, protect content until reconciliation.
    // Read referenced identity first, so dangling/mismatched holds fail closed.
    let rows=db.query(&format!(
        "SELECT plan_id,content_revision,content_digest,'prepared' AS protection FROM \"{schema}\".plan_versions WHERE workspace_id=$1 AND state='prepared'
         UNION ALL SELECT plan_id,content_revision,content_digest,'held' FROM \"{schema}\".plan_version_holds WHERE workspace_id=$1
         ORDER BY plan_id,content_revision,protection"
    ),&[&workspace.as_str()]).await.map_err(database)?;
    for row in rows {
        let reference = PlanExecutionRef {
            workspace_id: workspace.clone(),
            plan_id: AgentPlanId::parse(field::<String>(&row, 0)?)
                .map_err(|_| corrupt("plans.pg.reference"))?,
            content_revision: unsigned(field(&row, 1)?)?,
            content_digest: digest(&field::<String>(&row, 2)?)?,
        };
        let reason = match field::<String>(&row, 3)?.as_str() {
            "prepared" => PlanReferenceProtectionV1::PreparedVersion,
            "held" => PlanReferenceProtectionV1::UnresolvedHold,
            _ => return Err(corrupt("plans.pg.protection")),
        };
        protected.push((version(db, schema, &reference, false).await?, reason));
    }
    let mut result = Vec::new();
    for (value, protection) in protected {
        if matches(&serde_json::to_value(&value).map_err(|_| corrupt("plans.pg.json"))?) {
            result.push(PlanReferenceBlockerV1 {
                plan_id: Some(value.reference.plan_id.as_str().to_owned()),
                draft_id: None,
                revision: value.reference.content_revision,
                protection,
            });
        }
    }
    let rows=db.query(&format!("SELECT draft_id FROM \"{schema}\".plan_drafts WHERE workspace_id=$1 ORDER BY draft_id"),&[&workspace.as_str()]).await.map_err(database)?;
    for row in rows {
        let id: String = field(&row, 0)?;
        let value = draft(db, schema, workspace, &id)
            .await?
            .ok_or_else(|| corrupt("plans.pg.draft"))?;
        if matches(&serde_json::to_value(&value).map_err(|_| corrupt("plans.pg.json"))?) {
            result.push(PlanReferenceBlockerV1 {
                plan_id: value.plan_id.map(|id| id.as_str().to_owned()),
                draft_id: Some(value.draft_id),
                revision: value.revision,
                protection: PlanReferenceProtectionV1::Draft,
            });
        }
    }
    let heads=db.query_opt(&format!("SELECT active_revision::text,prepared_revision::text,lkg_revision::text FROM \"{schema}\".publication_heads WHERE workspace_id=$1"),&[&workspace.as_str()]).await.map_err(database)?;
    if let Some(heads) = heads {
        for (index, protection) in [
            PlanReferenceProtectionV1::ActivePublication,
            PlanReferenceProtectionV1::PreparedPublication,
            PlanReferenceProtectionV1::LkgPublication,
        ]
        .into_iter()
        .enumerate()
        {
            let Some(revision) = field::<Option<String>>(&heads, index)? else {
                continue;
            };
            let revision = revision
                .parse()
                .map_err(|_| corrupt("plans.pg.publication_revision"))?;
            let revision = GatewayPublicationRevision::new(revision)
                .map_err(|_| corrupt("plans.pg.publication_revision"))?;
            let (record, _) =
                crate::repository::publication::exact_record(db, schema, workspace, revision)
                    .await?
                    .ok_or_else(|| corrupt("plans.pg.publication_missing"))?;
            let publication = record
                .verify()
                .map_err(|_| corrupt("plans.pg.publication"))?;
            for plan in &publication.plans {
                if matches(&serde_json::to_value(plan).map_err(|_| corrupt("plans.pg.json"))?) {
                    result.push(PlanReferenceBlockerV1 {
                        plan_id: Some(plan.agent_plan_id().as_str().to_owned()),
                        draft_id: None,
                        revision: plan.body.agent_plan_revision,
                        protection,
                    });
                }
            }
        }
    }
    Ok(result)
}
