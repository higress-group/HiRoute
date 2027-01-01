//! Saved decision revisions share the admitted Control journal and workspace lock.
use super::{PgControlRepository, compute, sql::*};
use deadpool_postgres::{GenericClient, Transaction};
use hiroute_domain::*;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub(super) mod compensation;
mod headers;
mod legacy;
mod sources;
#[cfg(test)]
mod tests;

fn parse(value: &Value) -> PortResult<Option<DecisionServiceOperationState>> {
    let current = DecisionServiceOperationState::from_control(value)
        .map_err(|_| invalid("decision.pg.operation"))?;
    if current.is_some() {
        if value.get("decision_service_change").is_some() {
            return Err(invalid("decision.pg.mixed_operation"));
        }
        return Ok(current);
    }
    let Some(value) = value.get("decision_service_change") else {
        return Ok(None);
    };
    let change: DecisionServiceChangeV1 = decode(&encode(value)?)?;
    change
        .validate()
        .map_err(|_| invalid("decision.pg.change"))?;
    Ok(Some(DecisionServiceOperationState {
        input: DecisionServiceInputState {
            change: DecisionServiceMutationState {
                id: change.id,
                expected_revision: change.expected_revision,
                service: change.service.map(DecisionServiceRecord::V1),
                expected_source_revisions: vec![],
            },
            input_slot: change.input_slot,
        },
        sources: vec![],
    }))
}

fn decode_record(
    id: &str,
    version: u64,
    json: &str,
    digest_value: &str,
) -> PortResult<DecisionServiceRecord> {
    let record: DecisionServiceRecord = decode(json)?;
    if !record.validate()
        || record.id() != id
        || record.revision() != version
        || CanonicalDigest::of(&record)
            .map_err(|_| corrupt("decision.pg.digest"))?
            .as_str()
            != digest_value
    {
        return Err(corrupt("decision.pg.record"));
    }
    Ok(record)
}

pub(super) async fn versions<C: GenericClient + Sync>(
    db: &C,
    schema: &str,
    workspace: &str,
    id: &str,
) -> PortResult<Vec<DecisionServiceRecord>> {
    let rows = db.query(&format!("SELECT revision,service_json,service_digest FROM \"{schema}\".decision_services WHERE workspace_id=$1 AND service_id=$2 ORDER BY revision"), &[&workspace,&id]).await.map_err(database)?;
    rows.iter()
        .map(|row| {
            decode_record(
                id,
                unsigned(field(row, 0)?)?,
                &field::<String>(row, 1)?,
                &field::<String>(row, 2)?,
            )
        })
        .collect()
}

impl PgControlRepository {
    pub fn saved_decision_service(
        &self,
        id: &str,
        revision_value: u64,
    ) -> PortResult<Option<DecisionServiceRecord>> {
        let version = revision(revision_value)?;
        if id.is_empty() || id.len() > 128 || version <= 0 {
            return Err(invalid("decision.pg.identity"));
        }
        let schema = self.schema().to_owned();
        let workspace = self.workspace().to_string();
        let id = id.to_owned();
        self.run(move|pool|async move{
            let client=pool.get().await.map_err(|_|unavailable("decision.pg.acquire"))?;
            let row=client.query_opt(&format!("SELECT d.service_json,d.service_digest FROM \"{schema}\".decision_services d JOIN \"{schema}\".decision_service_heads h USING(workspace_id,service_id) WHERE d.workspace_id=$1 AND d.service_id=$2 AND d.revision=$3 AND NOT h.deleted"),&[&workspace,&id,&version]).await.map_err(database)?;
            row.map(|row|decode_record(&id,revision_value,&field::<String>(&row,0)?,&field::<String>(&row,1)?)).transpose()
        })
    }
    /// Use the same workspace-fenced protection set as stage, activation and finish.
    pub fn decision_removal_preview(
        &self,
        workspace: &WorkspaceId,
        id: &str,
        expected_revision: u64,
    ) -> PortResult<(CanonicalDigest, Vec<PlanReferenceBlockerV1>)> {
        self.check_workspace(workspace)?;
        if id.is_empty() || id.len() > 256 || expected_revision == 0 {
            return Err(invalid("decision.pg.identity"));
        }
        let schema = self.schema().to_owned();
        let workspace = workspace.clone();
        let id = id.to_owned();
        self.run(move |pool| async move {
            let mut db = pool.get().await.map_err(|_| unavailable("decision.pg.acquire"))?;
            let tx = db.transaction().await.map_err(database)?;
            super::records::share_workspace(&tx, &schema, workspace.as_str()).await?;
            let row = tx.query_opt(&format!("SELECT d.service_json,d.service_digest FROM \"{schema}\".decision_service_heads h JOIN \"{schema}\".decision_services d USING(workspace_id,service_id,revision) WHERE h.workspace_id=$1 AND h.service_id=$2 AND h.revision=$3 AND NOT h.deleted"), &[&workspace.as_str(),&id,&revision(expected_revision)?]).await.map_err(database)?.ok_or_else(||conflict("decision.pg.revision"))?;
            let current = decode_record(&id, expected_revision, &field::<String>(&row,0)?, &field::<String>(&row,1)?)?;
            let digest = CanonicalDigest::of(&current).map_err(|_|corrupt("decision.pg.digest"))?;
            let blockers = super::queries::reference_blockers_in(&tx, &schema, &workspace, |value| contains_service(value, &id)).await?;
            tx.commit().await.map_err(database)?;
            Ok((digest, blockers))
        })
    }

    pub fn saved_decision_services(&self) -> PortResult<Vec<DecisionServiceRecord>> {
        let schema = self.schema().to_owned();
        let workspace = self.workspace().to_string();
        self.run(move|pool|async move{
            let client=pool.get().await.map_err(|_|unavailable("decision.pg.acquire"))?;
            let rows=client.query(&format!("SELECT h.service_id,h.revision,d.service_json,d.service_digest FROM \"{schema}\".decision_service_heads h JOIN \"{schema}\".decision_services d USING(workspace_id,service_id,revision) WHERE h.workspace_id=$1 AND NOT h.deleted ORDER BY h.service_id"),&[&workspace]).await.map_err(database)?;
            rows.iter().map(|row|decode_record(&field::<String>(row,0)?,unsigned(field(row,1)?)?,&field::<String>(row,2)?,&field::<String>(row,3)?)).collect()
        })
    }
}

/// One-time trusted upgrade projection. A known saved/deleted identity is never
/// reauthorized merely because an old active publication still contains bytes.
pub(super) async fn seed_legacy(db: &Transaction<'_>, schema: &str) -> PortResult<()> {
    let rows = db
        .query(
            &format!(
                "SELECT workspace_id FROM \"{schema}\".publication_heads ORDER BY workspace_id"
            ),
            &[],
        )
        .await
        .map_err(database)?;
    for row in rows {
        let workspace = WorkspaceId::parse(field::<String>(&row, 0)?)
            .map_err(|_| corrupt("decision.pg.workspace"))?;
        let known:BTreeSet<String>=db.query(&format!("SELECT service_id FROM \"{schema}\".decision_service_heads WHERE workspace_id=$1"),&[&workspace.as_str()]).await.map_err(database)?.iter().map(|row|field(row,0)).collect::<PortResult<_>>()?;
        for service in legacy::records(db, schema, &workspace).await? {
            if !known.contains(service.id()) {
                store(db, schema, workspace.as_str(), &service, None).await?;
            }
        }
    }
    Ok(())
}

async fn store(
    db: &Transaction<'_>,
    schema: &str,
    workspace: &str,
    record: &DecisionServiceRecord,
    owner: Option<&str>,
) -> PortResult<()> {
    let json = encode(record)?;
    let digest = CanonicalDigest::of(record).map_err(|_| invalid("decision.pg.record"))?;
    let version = revision(record.revision())?;
    let existing=db.query_opt(&format!("SELECT service_json,service_digest FROM \"{schema}\".decision_services WHERE workspace_id=$1 AND service_id=$2 AND revision=$3"),&[&workspace,&record.id(),&version]).await.map_err(database)?;
    if let Some(row) = existing {
        if decode_record(
            record.id(),
            record.revision(),
            &field::<String>(&row, 0)?,
            &field::<String>(&row, 1)?,
        )? != *record
        {
            return Err(conflict("decision.pg.immutable_version"));
        }
    } else {
        db.execute(&format!("INSERT INTO \"{schema}\".decision_services(workspace_id,service_id,revision,service_json,service_digest,owner_operation_id) VALUES($1,$2,$3,$4,$5,$6)"),&[&workspace,&record.id(),&version,&json,&digest.as_str(),&owner]).await.map_err(database)?;
    }
    db.execute(&format!("INSERT INTO \"{schema}\".decision_service_heads(workspace_id,service_id,revision,deleted,owner_operation_id) VALUES($1,$2,$3,false,$4) ON CONFLICT(workspace_id,service_id) DO UPDATE SET revision=excluded.revision,deleted=false,owner_operation_id=excluded.owner_operation_id"),&[&workspace,&record.id(),&version,&owner]).await.map_err(database)?;
    Ok(())
}

async fn check(
    db: &Transaction<'_>,
    schema: &str,
    operation: &OperationV1,
    decision: &DecisionServiceOperationState,
) -> PortResult<()> {
    let change = &decision.input.change;
    let workspace = operation.workspace_id.as_str();
    let retained = versions(db, schema, workspace, &change.id).await?;
    if retained.last().map_or(0, DecisionServiceRecord::revision) != change.expected_revision {
        return Err(conflict("decision.pg.revision"));
    }
    if matches!(change.service, Some(DecisionServiceRecord::V1(_)))
        && retained
            .iter()
            .any(|s| !matches!(s, DecisionServiceRecord::V1(_)))
    {
        return Err(conflict("decision.pg.client_version"));
    }
    if decision.input.input_slot.is_some() {
        let header = change
            .service
            .as_ref()
            .and_then(DecisionServiceRecord::auth_header)
            .ok_or_else(|| invalid("decision.pg.header"))?;
        let rows=db.query(&format!("SELECT service_id,revision,service_json,service_digest FROM \"{schema}\".decision_services WHERE workspace_id=$1"),&[&workspace]).await.map_err(database)?;
        for row in rows {
            let old = decode_record(
                &field::<String>(&row, 0)?,
                unsigned(field(&row, 1)?)?,
                &field::<String>(&row, 2)?,
                &field::<String>(&row, 3)?,
            )?;
            if old
                .auth_header()
                .is_some_and(|h| h.value_secret_ref == header.value_secret_ref)
            {
                return Err(conflict("decision.pg.header_reuse"));
            }
        }
    }
    if change.service.is_none() && referenced(db, schema, workspace, &change.id).await? {
        return Err(conflict("decision.pg.in_use"));
    }
    sources::check(db, schema, operation, decision, &retained).await
}

fn contains_service(value: &Value, id: &str) -> bool {
    match value {
        Value::Object(o) => {
            (o.get("kind").and_then(Value::as_str).is_some_and(|k| {
                matches!(
                    k,
                    "decision_service" | "decision_service_v2" | "decision_service_v3"
                )
            }) && o
                .get("service")
                .and_then(|s| s.get("id"))
                .and_then(Value::as_str)
                == Some(id))
                || o.values().any(|v| contains_service(v, id))
        }
        Value::Array(v) => v.iter().any(|v| contains_service(v, id)),
        _ => false,
    }
}
async fn referenced(
    db: &Transaction<'_>,
    schema: &str,
    workspace: &str,
    id: &str,
) -> PortResult<bool> {
    let workspace = WorkspaceId::parse(workspace).map_err(|_| invalid("decision.pg.workspace"))?;
    Ok(
        !super::queries::reference_blockers_in(db, schema, &workspace, |value| {
            contains_service(value, id)
        })
        .await?
        .is_empty(),
    )
}

pub(super) async fn stage(
    db: &Transaction<'_>,
    schema: &str,
    operation: &OperationV1,
) -> PortResult<()> {
    let Some(decision) = parse(operation.plan.control())? else {
        return Ok(());
    };
    check(db, schema, operation, &decision).await?;
    sources::stage(db, schema, operation, &decision).await
}
pub(super) async fn activate(
    db: &Transaction<'_>,
    schema: &str,
    operation: &OperationV1,
) -> PortResult<()> {
    let Some(decision) = parse(operation.plan.control())? else {
        return Ok(());
    };
    check(db, schema, operation, &decision).await?;
    sources::activate(db, schema, operation, &decision).await
}
pub(super) async fn matches(
    db: &Transaction<'_>,
    schema: &str,
    operation: &OperationV1,
) -> PortResult<bool> {
    let Some(decision) = parse(operation.plan.control())? else {
        return Ok(true);
    };
    sources::matches(db, schema, operation, &decision).await
}
pub(super) async fn compensate(
    db: &Transaction<'_>,
    schema: &str,
    operation: &OperationV1,
) -> PortResult<bool> {
    let Some(decision) = parse(operation.plan.control())? else {
        return Ok(true);
    };
    sources::compensate(db, schema, operation, &decision).await
}
pub(super) async fn finish(
    db: &Transaction<'_>,
    schema: &str,
    operation: &OperationV1,
) -> PortResult<()> {
    if operation.state != OperationState::Succeeded {
        return Ok(());
    }
    let Some(decision) = parse(operation.plan.control())? else {
        return Ok(());
    };
    let existing=db.query_one(&format!("SELECT EXISTS(SELECT 1 FROM \"{schema}\".decision_service_heads WHERE workspace_id=$1 AND service_id=$2 AND owner_operation_id=$3)"),&[&operation.workspace_id.as_str(),&decision.input.change.id,&operation.operation_id.as_str()]).await.map_err(database)?.get::<_,bool>(0);
    if existing {
        return Ok(());
    }
    let (effect, activated, compensated, staged) =
        super::effects::read_effect(db, schema, &operation.workspace_id, &operation.operation_id)
            .await?
            .ok_or_else(|| conflict("decision.pg.finish_effect"))?;
    if !activated
        || compensated
        || staged != encode(operation.plan.control())?
        || !super::effects::current(
            db,
            schema,
            &operation.workspace_id,
            &operation.operation_id,
            &effect,
        )
        .await?
    {
        return Err(conflict("decision.pg.finish_effect"));
    }
    if decision.input.change.service.is_none()
        && referenced(
            db,
            schema,
            operation.workspace_id.as_str(),
            &decision.input.change.id,
        )
        .await?
    {
        return Err(conflict("decision.pg.in_use"));
    }
    // The head is still the prior immutable version until this terminal transaction.
    let current = versions(
        db,
        schema,
        operation.workspace_id.as_str(),
        &decision.input.change.id,
    )
    .await?;
    if current.last().map_or(0, DecisionServiceRecord::revision)
        != decision.input.change.expected_revision
        || !sources::matches(db, schema, operation, &decision).await?
    {
        return Err(conflict("decision.pg.finish_ownership"));
    }
    if let Some(service) = &decision.input.change.service {
        store(
            db,
            schema,
            operation.workspace_id.as_str(),
            service,
            Some(operation.operation_id.as_str()),
        )
        .await?;
    } else {
        db.execute(
            &format!(
                "DELETE FROM \"{schema}\".decision_services WHERE workspace_id=$1 AND service_id=$2"
            ),
            &[&operation.workspace_id.as_str(), &decision.input.change.id],
        )
        .await
        .map_err(database)?;
        db.execute(&format!("INSERT INTO \"{schema}\".decision_service_heads(workspace_id,service_id,revision,deleted,owner_operation_id) VALUES($1,$2,$3,true,$4) ON CONFLICT(workspace_id,service_id) DO UPDATE SET deleted=true,owner_operation_id=excluded.owner_operation_id"),&[&operation.workspace_id.as_str(),&decision.input.change.id,&revision(decision.input.change.expected_revision)?,&operation.operation_id.as_str()]).await.map_err(database)?;
    }
    Ok(())
}
