//! Converge a rolled-back Native source to the Secret store's forward generation.
use super::*;
use crate::repository::effects;
use deadpool_postgres::Transaction;
use serde_json::{Value, json};

pub(in crate::repository) async fn reconcile(
    db: &Transaction<'_>,
    schema: &str,
    operation: &OperationV1,
    references: &[CredentialRefV1],
    head: u64,
) -> PortResult<()> {
    if !matches!(
        operation.state,
        OperationState::RollingBack | OperationState::NeedsAttention
    ) {
        return Err(conflict("compute.pg.compensation_state"));
    }
    let control = operation.plan.control();
    let mutation: ComputeManagementMutation =
        serde_json::from_value(control["compute_management_mutation"].clone())
            .map_err(|_| invalid("compute.pg.compensation_mutation"))?;
    let before = mutation
        .expected()
        .filter(|source| source.provenance.is_native())
        .ok_or_else(|| invalid("compute.pg.compensation_before"))?;
    let desired = mutation
        .desired()
        .filter(|source| source.provenance.is_native())
        .ok_or_else(|| invalid("compute.pg.compensation_after"))?;
    let workspace = operation.workspace_id.as_str();
    let id = operation.operation_id.as_str();
    let source = mutation.source_id();
    let (staged, before_head) = compensation_basis(db, schema, operation, &mutation).await?;
    let next = before_head
        .checked_add(1)
        .ok_or_else(|| conflict("compute.pg.compensation_revision"))?;
    let (current, owner) = load(db, schema, workspace, source)
        .await?
        .ok_or_else(|| conflict("compute.pg.compensation_missing"))?;
    let mut repaired = before.clone();
    reconcile_credentials(db, schema, operation, desired, references, &mut repaired).await?;
    repaired.revision = before
        .revision
        .checked_add(2)
        .ok_or_else(|| conflict("compute.pg.compensation_revision"))?;
    let source_digest = repaired
        .digest()
        .map_err(|_| invalid("compute.pg.compensation_source"))?;

    // The existing Control rollback restored the captured configuration and its
    // budget bindings. Keep those rows intact while advancing the source reference.
    let mut original = current.clone();
    original.source = before.clone();
    if let Some(witness) = &staged {
        let captured: SourceState = decode(&field::<String>(witness, 0)?)?;
        let budgets = budget_stage(
            db,
            schema,
            &operation.workspace_id,
            &mutation,
            &original.bindings,
        )
        .await?;
        if captured != original || field::<String>(witness, 2)? != encode(&budgets)? {
            return Err(conflict("compute.pg.compensation_before_witness"));
        }
    }
    if mutation
        .preferences()
        .is_some_and(|(before, _)| before != &original.preferences)
        || mutation
            .network()
            .is_some_and(|change| change.before != original.network)
        || mutation
            .api_link_change()
            .is_some_and(|(before, _)| before.as_ref() != original.api_links.first())
        || mutation
            .key_budgets()
            .is_some_and(|budget| budget.bindings_before != original.bindings)
    {
        return Err(conflict("compute.pg.compensation_projection"));
    }
    original.validate()?;

    let receipt = json!({"compute_management_compensation": &repaired});
    let receipt_digest =
        CanonicalDigest::of(&receipt).map_err(|_| invalid("compute.pg.compensation_digest"))?;
    let receipt = encode(&receipt)?;
    if owner == id {
        if current.source != repaired || head != next {
            return Err(conflict("compute.pg.compensation_cas"));
        }
        let row = db
            .query_one(
                &format!(
                    "SELECT EXISTS(SELECT 1 FROM \"{schema}\".workspace_state
             WHERE workspace_id=$1 AND owner_operation_id=$2 AND target_revision=$3
             AND desired_json=$4 AND desired_digest=$5)"
                ),
                &[
                    &workspace,
                    &id,
                    &revision(next)?,
                    &receipt,
                    &receipt_digest.as_str(),
                ],
            )
            .await
            .map_err(database)?;
        return if field(&row, 0)? {
            Ok(())
        } else {
            Err(conflict("compute.pg.compensation_receipt"))
        };
    }
    if &current.source != before || head != before_head {
        return Err(conflict("compute.pg.compensation_cas"));
    }
    if let Some(witness) = staged {
        if field::<String>(&witness, 1)? != owner {
            return Err(conflict("compute.pg.compensation_owner"));
        }
        let row = db.query_one(&format!(
            "SELECT e.before_json IS NOT DISTINCT FROM s.desired_json
                AND e.before_digest IS NOT DISTINCT FROM s.desired_digest
                AND e.before_owner_operation_id IS NOT DISTINCT FROM s.owner_operation_id
             FROM \"{schema}\".control_effects e LEFT JOIN \"{schema}\".workspace_state s USING(workspace_id)
             WHERE e.workspace_id=$1 AND e.operation_id=$2"
        ), &[&workspace, &id]).await.map_err(database)?;
        if !field::<bool>(&row, 0)? {
            return Err(conflict("compute.pg.compensation_workspace"));
        }
    }
    let inconsistent = db
        .query_one(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM \"{schema}\".workspace_state WHERE workspace_id=$1
         AND (target_revision<>$2 OR owner_operation_id=$3))"
            ),
            &[&workspace, &revision(head)?, &id],
        )
        .await
        .map_err(database)?;
    if field::<bool>(&inconsistent, 0)? {
        return Err(conflict("compute.pg.compensation_workspace"));
    }

    let changed = db
        .execute(
            &format!(
                "UPDATE \"{schema}\".compute_management_sources
         SET revision=$4,source_json=$5,source_digest=$6,owner_operation_id=$7
         WHERE workspace_id=$1 AND source_id=$2 AND owner_operation_id=$3 AND revision=$8"
            ),
            &[
                &workspace,
                &source,
                &owner,
                &revision(repaired.revision)?,
                &encode(&repaired)?,
                &source_digest.as_str(),
                &id,
                &revision(before.revision)?,
            ],
        )
        .await
        .map_err(database)?;
    if changed != 1 {
        return Err(conflict("compute.pg.compensation_cas"));
    }
    let next = revision(next)?;
    let written = db.execute(&format!(
        "INSERT INTO \"{schema}\".workspace_state(workspace_id,desired_json,target_revision,desired_digest,owner_operation_id)
         VALUES($1,$2,$3,$4,$5) ON CONFLICT(workspace_id) DO UPDATE SET
         desired_json=excluded.desired_json,target_revision=excluded.target_revision,
         desired_digest=excluded.desired_digest,owner_operation_id=excluded.owner_operation_id,updated_at=clock_timestamp()"
    ), &[&workspace, &receipt, &next, &receipt_digest.as_str(), &id]).await.map_err(database)?;
    let advanced = db
        .execute(
            &format!(
                "UPDATE \"{schema}\".workspace_revision_heads SET revision=$2 WHERE workspace_id=$1"
            ),
            &[&workspace, &next],
        )
        .await
        .map_err(database)?;
    if written != 1 || advanced != 1 {
        return Err(conflict("compute.pg.compensation_workspace"));
    }
    Ok(())
}

/// Staging is atomic with its before witness. Before staging the admitted
/// workspace revision and exact saved source provide the compare-and-swap basis.
async fn compensation_basis(
    db: &Transaction<'_>,
    schema: &str,
    operation: &OperationV1,
    mutation: &ComputeManagementMutation,
) -> PortResult<(Option<tokio_postgres::Row>, u64)> {
    let workspace = &operation.workspace_id;
    let id = &operation.operation_id;
    let step = operation.step(OperationStepKind::MaterializeSources);
    let before = operation.expected_revisions.target;
    let Some((effect, activated, compensated, staged)) =
        effects::read_effect(db, schema, workspace, id).await?
    else {
        return if step.effects.is_empty() {
            Ok((None, before))
        } else {
            Err(conflict("compute.pg.compensation_control_missing"))
        };
    };
    let after = before
        .checked_add(1)
        .ok_or_else(|| conflict("compute.pg.compensation_revision"))?;
    if !compensated
        || step.effects.as_slice() != std::slice::from_ref(&effect)
        || effect
            .compensation
            .get("after_revision")
            .and_then(Value::as_u64)
            != Some(after)
        || &decode::<Value>(&staged)? != operation.plan.control()
    {
        return Err(conflict("compute.pg.compensation_control"));
    }
    let witness = db
        .query_opt(
            &format!(
                "SELECT before_json,before_owner_operation_id,budget_witness_json
         FROM \"{schema}\".compute_management_effects WHERE workspace_id=$1 AND operation_id=$2
         AND source_id=$3 AND mutation_json=$4"
            ),
            &[
                &workspace.as_str(),
                &id.as_str(),
                &mutation.source_id(),
                &encode(mutation)?,
            ],
        )
        .await
        .map_err(database)?;
    let witness = witness.ok_or_else(|| conflict("compute.pg.compensation_witness"))?;
    let head = if activated {
        after
            .checked_add(1)
            .ok_or_else(|| conflict("compute.pg.compensation_revision"))?
    } else {
        before
    };
    Ok((Some(witness), head))
}

async fn reconcile_credentials(
    db: &Transaction<'_>,
    schema: &str,
    operation: &OperationV1,
    desired: &ComputeManagementSourceV2,
    references: &[CredentialRefV1],
    repaired: &mut ComputeManagementSourceV2,
) -> PortResult<()> {
    let mut requested = BTreeMap::new();
    for reference in references {
        if requested
            .insert(reference.credential_id(), reference)
            .is_some()
        {
            return Err(invalid("compute.pg.compensation_duplicate"));
        }
    }
    let workspace = operation.workspace_id.as_str();
    let id = operation.operation_id.as_str();
    for key in &mut repaired.credentials {
        let Some(secret) = operation
            .plan
            .secrets()
            .iter()
            .find(|secret| secret.credential().credential_id() == key.key_id)
        else {
            continue;
        };
        let replacement = requested.remove(key.key_id.as_str());
        let reference = replacement.unwrap_or(&key.credential);
        if replacement.is_some() {
            let original = &key.credential;
            let expected = CredentialRefV1::new(
                original.credential_id(),
                original.owner_scope(),
                original.subject(),
                original.purpose(),
                original.allowed_destinations().clone(),
                original
                    .generation()
                    .checked_add(2)
                    .ok_or_else(|| conflict("compute.pg.compensation_generation"))?,
            )
            .map_err(|_| invalid("compute.pg.compensation_reference"))?;
            let after = desired
                .credentials
                .iter()
                .find(|after| after.key_id == key.key_id)
                .ok_or_else(|| conflict("compute.pg.compensation_after_key"))?;
            let mutation_digest = CanonicalDigest::of(secret)
                .map_err(|_| invalid("compute.pg.compensation_secret_digest"))?;
            let effect = OwnedEffectV1 {
                effect_id: format!("secret:{}", key.key_id),
                kind: OwnedEffectKind::Secret,
                target: key.key_id.clone(),
                before_fingerprint: Some(key.fingerprint.clone()),
                after_fingerprint: Some(after.fingerprint.clone()),
                compensation: json!({
                    "schema": "hiroute.management-provider-secret-effect/v1",
                    "operation_id": id,
                    "credential_id": key.key_id,
                    "mutation_digest": mutation_digest,
                })
                .into(),
            };
            if reference != &expected
                || !matches!(
                    secret.kind(),
                    SecretMutationKind::Upsert | SecretMutationKind::Rebind
                )
                || !operation
                    .step(OperationStepKind::ApplySecrets)
                    .effects
                    .contains(&effect)
            {
                return Err(conflict("compute.pg.compensation_authority"));
            }
            let restored = db.query_one(&format!(
                "SELECT EXISTS(SELECT 1 FROM \"{schema}\".provider_secret_effects e
                 JOIN \"{schema}\".gateway_protected_materials m ON m.workspace_id=e.workspace_id
                    AND m.material_id=e.credential_id AND m.kind='provider' AND m.generation=$4::text::numeric
                 WHERE e.workspace_id=$1 AND e.operation_id=$2 AND e.credential_id=$3
                 AND e.activated AND e.compensated AND e.mutation_json=$5
                 AND e.reference_json=$6 AND e.fingerprint=$7
                 AND m.reference_json=e.reference_json AND m.fingerprint=e.fingerprint AND m.revoked)"
            ), &[&workspace, &id, &key.key_id, &after.credential.generation().to_string(),
                &encode(secret)?, &encode(&after.credential)?, &after.fingerprint.as_str()])
                .await.map_err(database)?;
            if !field::<bool>(&restored, 0)? {
                return Err(conflict("compute.pg.compensation_secret_effect"));
            }
        }
        // The coordinator has decrypted and fingerprinted the plaintext. Recheck
        // immutable material and serving head together under their workspace lock.
        let owner = replacement.map(|_| id);
        let active = db.query_one(&format!(
            "SELECT EXISTS(SELECT 1 FROM \"{schema}\".provider_secret_heads h
             JOIN \"{schema}\".gateway_protected_materials m ON m.workspace_id=h.workspace_id
                AND m.material_id=h.credential_id AND m.kind='provider' AND m.generation=h.generation
             WHERE h.workspace_id=$1 AND h.credential_id=$2 AND h.generation=$3::text::numeric
             AND h.active AND h.reference_json=$4 AND ($5::text IS NULL OR h.owner_operation_id=$5)
             AND m.reference_json=$4 AND m.fingerprint=$6 AND NOT m.revoked AND m.valid_until_ms IS NULL)"
        ), &[&workspace, &key.key_id, &reference.generation().to_string(), &encode(reference)?,
            &owner, &key.fingerprint.as_str()]).await.map_err(database)?;
        if !field::<bool>(&active, 0)? {
            return Err(conflict("compute.pg.compensation_material"));
        }
        if let Some(reference) = replacement {
            key.credential = reference.clone();
        }
    }
    if !requested.is_empty() {
        return Err(invalid("compute.pg.compensation_key"));
    }
    Ok(())
}
