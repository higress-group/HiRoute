//! Rebind rollback keeps authenticated generations forward-moving under the writer.
use super::*;

pub(in crate::repository) async fn reconcile(
    db: &Transaction<'_>,
    schema: &str,
    operation: &OperationV1,
    references: &[CredentialRefV1],
) -> PortResult<()> {
    if references.is_empty() {
        return Ok(());
    }
    if !matches!(
        operation.state,
        OperationState::RollingBack | OperationState::NeedsAttention
    ) {
        return Err(conflict("decision.pg.compensation_state"));
    }
    let decision = parse(operation.plan.control())?
        .ok_or_else(|| invalid("decision.pg.compensation_operation"))?;
    let mut seen = BTreeSet::new();
    let mut repaired = Vec::new();
    for mutation in &decision.sources {
        let row=db.query_one(&format!("SELECT d.before_json,d.before_owner_operation_id FROM \"{schema}\".decision_source_effects d JOIN \"{schema}\".control_effects e USING(operation_id,workspace_id) WHERE d.workspace_id=$1 AND d.operation_id=$2 AND d.source_id=$3 AND e.compensated"),&[&operation.workspace_id.as_str(),&operation.operation_id.as_str(),&mutation.before.source_id]).await.map_err(database)?;
        let before: compute::SourceState = decode(&field::<String>(&row, 0)?)?;
        let old_owner: String = field(&row, 1)?;
        if before.source != mutation.before {
            return Err(conflict("decision.pg.compensation_source"));
        }
        let mut after = before.clone();
        let mut changed = false;
        for key in &mut after.source.credentials {
            let Some(reference) = references.iter().find(|r| r.credential_id() == key.key_id)
            else {
                continue;
            };
            if !seen.insert(key.key_id.clone()) {
                return Err(invalid("decision.pg.compensation_duplicate"));
            }
            let old = &key.credential;
            let generation = old
                .generation()
                .checked_add(2)
                .ok_or_else(|| invalid("decision.pg.compensation_generation"))?;
            let expected = CredentialRefV1::new(
                old.credential_id(),
                old.owner_scope(),
                old.subject(),
                old.purpose(),
                old.allowed_destinations().clone(),
                generation,
            )
            .map_err(|_| invalid("decision.pg.compensation_reference"))?;
            if reference != &expected
                || !operation
                    .plan
                    .secrets()
                    .iter()
                    .any(|s| s.kind() == SecretMutationKind::Rebind && s.credential() == old)
            {
                return Err(conflict("decision.pg.compensation_authority"));
            }
            let authenticated:bool=db.query_one(&format!("SELECT EXISTS(SELECT 1 FROM \"{schema}\".provider_secret_heads h JOIN \"{schema}\".gateway_protected_materials m ON m.workspace_id=h.workspace_id AND m.material_id=h.credential_id AND m.generation=h.generation AND m.kind='provider' WHERE h.workspace_id=$1 AND h.credential_id=$2 AND h.generation=$3::text::numeric AND h.active AND h.owner_operation_id=$4 AND h.reference_json=$5 AND m.reference_json=$5 AND m.fingerprint=$6 AND NOT m.revoked)"),&[&operation.workspace_id.as_str(),&key.key_id,&generation.to_string(),&operation.operation_id.as_str(),&encode(reference)?,&key.fingerprint.as_str()]).await.map_err(database)?.get(0);
            if !authenticated {
                return Err(conflict("decision.pg.compensation_material"));
            }
            key.credential = reference.clone();
            changed = true;
        }
        if changed {
            after.source.revision = after
                .source
                .revision
                .checked_add(2)
                .ok_or_else(|| invalid("decision.pg.compensation_revision"))?;
            after
                .source
                .validate()
                .map_err(|_| invalid("decision.pg.compensation_source"))?;
            repaired.push((mutation.before.source_id.clone(), before, after, old_owner));
        }
    }
    if seen.len() != references.len() || repaired.is_empty() {
        return Err(invalid("decision.pg.compensation_reference"));
    }
    let desired = serde_json::json!({"decision_source_compensation":repaired.iter().map(|(_,_,after,_)|&after.source).collect::<Vec<_>>()});
    let digest =
        CanonicalDigest::of(&desired).map_err(|_| invalid("decision.pg.compensation_digest"))?;
    let mut already = 0;
    for (id, before, after, owner) in &repaired {
        let current = compute::load(db, schema, operation.workspace_id.as_str(), id).await?;
        if current == Some((after.clone(), operation.operation_id.to_string())) {
            already += 1;
        } else if current != Some((before.clone(), owner.clone())) {
            return Err(conflict("decision.pg.compensation_cas"));
        }
    }
    if already > 0 {
        if already != repaired.len() {
            return Err(conflict("decision.pg.compensation_partial"));
        }
        let valid:bool=db.query_one(&format!("SELECT EXISTS(SELECT 1 FROM \"{schema}\".workspace_state s JOIN \"{schema}\".workspace_revision_heads h USING(workspace_id) WHERE s.workspace_id=$1 AND s.owner_operation_id=$2 AND s.desired_digest=$3 AND s.target_revision=h.revision)"),&[&operation.workspace_id.as_str(),&operation.operation_id.as_str(),&digest.as_str()]).await.map_err(database)?.get(0);
        return if valid {
            Ok(())
        } else {
            Err(conflict("decision.pg.compensation_receipt"))
        };
    }
    let next = super::super::records::lock_workspace(db, schema, operation.workspace_id.as_str())
        .await?
        .checked_add(1)
        .ok_or_else(|| invalid("decision.pg.compensation_revision"))?;
    for (id, _, after, _) in &repaired {
        compute::write(
            db,
            schema,
            operation.workspace_id.as_str(),
            id,
            Some(after),
            Some(operation.operation_id.as_str()),
        )
        .await?;
    }
    let changed=db.execute(&format!("UPDATE \"{schema}\".workspace_state SET desired_json=$2,target_revision=$3,desired_digest=$4,owner_operation_id=$5,updated_at=clock_timestamp() WHERE workspace_id=$1"),&[&operation.workspace_id.as_str(),&encode(&desired)?,&revision(next)?,&digest.as_str(),&operation.operation_id.as_str()]).await.map_err(database)?;
    if changed != 1 {
        return Err(conflict("decision.pg.compensation_workspace"));
    }
    db.execute(
        &format!(
            "UPDATE \"{schema}\".workspace_revision_heads SET revision=$2 WHERE workspace_id=$1"
        ),
        &[&operation.workspace_id.as_str(), &revision(next)?],
    )
    .await
    .map_err(database)?;
    Ok(())
}
