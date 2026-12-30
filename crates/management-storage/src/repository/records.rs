use super::sql::*;
use deadpool_postgres::GenericClient;
use hiroute_domain::*;
use std::collections::BTreeMap;

pub(super) const OPERATION_COLUMNS: &str = "schema_version,operation_id,workspace_id,principal,operation_kind,idempotency_key,request_digest,accepted_change_digest,expected_revisions_json,plan_json,state,generation,steps_json,safe_error_code";

pub(super) fn operation(row: &tokio_postgres::Row) -> PortResult<OperationV1> {
    let version: i32 = field(row, 0)?;
    if version != i32::from(OPERATION_SCHEMA_VERSION) {
        return Err(corrupt("control.pg.operation_schema"));
    }
    let id = OperationId::parse(field::<String>(row, 1)?)
        .map_err(|_| corrupt("control.pg.operation_id"))?;
    let workspace = WorkspaceId::parse(field::<String>(row, 2)?)
        .map_err(|_| corrupt("control.pg.workspace_id"))?;
    let scope = IdempotencyScopeV1::new(
        field::<String>(row, 3)?,
        field::<String>(row, 4)?,
        field::<String>(row, 5)?,
    )
    .map_err(|_| corrupt("control.pg.idempotency"))?;
    let request = digest(&field::<String>(row, 6)?)?;
    if OperationId::derive(&workspace, &scope, &request) != id {
        return Err(corrupt("control.pg.operation_identity"));
    }
    let accepted = digest(&field::<String>(row, 7)?)?;
    let revisions: RevisionSetV1 = decode(&field::<String>(row, 8)?)?;
    let stored: StoredOperationInputV1 = decode(&field::<String>(row, 9)?)?;
    let plan = stored
        .build()
        .map_err(|_| corrupt("control.pg.operation_input"))?;
    let mut value = OperationV1::new(id, workspace, scope, request, accepted, revisions, plan)
        .map_err(|_| corrupt("control.pg.operation_input"))?;
    let state: OperationState = decode(
        &serde_json::to_string(&field::<String>(row, 10)?)
            .map_err(|_| corrupt("control.pg.operation_state"))?,
    )?;
    value
        .restore_durable_state(
            state,
            unsigned(field(row, 11)?)?,
            decode(&field::<String>(row, 12)?)?,
            field(row, 13)?,
        )
        .map_err(|_| corrupt("control.pg.operation_journal"))?;
    Ok(value)
}

pub(super) async fn load<C: GenericClient + Sync>(
    db: &C,
    schema: &str,
    workspace: &str,
    id: &str,
) -> PortResult<Option<OperationV1>> {
    db.query_opt(&format!("SELECT {OPERATION_COLUMNS} FROM \"{schema}\".operations WHERE workspace_id=$1 AND operation_id=$2"),&[&workspace,&id]).await.map_err(database)?
        .as_ref().map(operation).transpose()
}

pub(super) async fn revisions<C: GenericClient + Sync>(
    db: &C,
    schema: &str,
    workspace: &str,
) -> PortResult<RevisionSetV1> {
    let target = db
        .query_opt(
            &format!(
                "SELECT revision FROM \"{schema}\".workspace_revision_heads WHERE workspace_id=$1"
            ),
            &[&workspace],
        )
        .await
        .map_err(database)?
        .map(|row| unsigned(field(&row, 0)?))
        .transpose()?
        .unwrap_or(0);
    Ok(RevisionSetV1 {
        target,
        dependencies: BTreeMap::new(),
    })
}

pub(super) async fn lock_workspace(
    db: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    workspace: &str,
) -> PortResult<u64> {
    db.execute(&format!("INSERT INTO \"{schema}\".workspace_revision_heads(workspace_id) VALUES($1) ON CONFLICT DO NOTHING"),&[&workspace]).await.map_err(database)?;
    let row=db.query_one(&format!("SELECT revision FROM \"{schema}\".workspace_revision_heads WHERE workspace_id=$1 FOR UPDATE"),&[&workspace]).await.map_err(database)?;
    unsigned(field(&row, 0)?)
}

/// Shared reader fence. SyncConfig may update its own instance session while
/// configuration publishers and epoch transitions retain exclusive workspace locks.
/// An initialized workspace already has its head, so readers must not insert it.
pub(super) async fn share_workspace(
    db: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    workspace: &str,
) -> PortResult<u64> {
    let stmt = db
        .prepare_cached(&format!(
            r#"SELECT revision FROM "{schema}".workspace_revision_heads WHERE workspace_id=$1 FOR SHARE"#
        ))
        .await
        .map_err(database)?;
    let row = db
        .query_opt(&stmt, &[&workspace])
        .await
        .map_err(database)?
        .ok_or_else(|| unavailable("snapshot.workspace.uninitialized"))?;
    unsigned(field(&row, 0)?)
}

pub(super) async fn writer(
    db: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    workspace: &str,
    id: &str,
) -> PortResult<()> {
    let row = db
        .query_opt(
            &format!("SELECT operation_id FROM \"{schema}\".writer_claim WHERE workspace_id=$1"),
            &[&workspace],
        )
        .await
        .map_err(database)?;
    if row
        .as_ref()
        .map(|r| field::<String>(r, 0))
        .transpose()?
        .as_deref()
        != Some(id)
    {
        return Err(conflict("control.pg.writer"));
    }
    Ok(())
}

pub(super) async fn current<C: GenericClient + Sync>(
    db: &C,
    schema: &str,
    value: &OperationV1,
) -> PortResult<bool> {
    if !value
        .journal_is_committed()
        .map_err(|_| invalid("control.pg.journal_checkpoint"))?
    {
        return Ok(false);
    }
    let update = value
        .journal_update()
        .map_err(|_| invalid("control.pg.journal_inputs"))?;
    let generation = revision(value.generation)?;
    let steps = encode(&value.steps)?;
    let revisions = encode(&value.expected_revisions)?;
    let row=db.query_one(&format!("SELECT EXISTS(SELECT 1 FROM \"{schema}\".operations WHERE workspace_id=$1 AND operation_id=$2 AND generation=$3 AND plan_json=$4 AND request_digest=$5 AND accepted_change_digest=$6 AND expected_revisions_json=$7 AND state=$8 AND steps_json=$9 AND safe_error_code IS NOT DISTINCT FROM $10 AND principal=$11 AND operation_kind=$12 AND idempotency_key=$13)"),
        &[&value.workspace_id.as_str(),&value.operation_id.as_str(),&generation,&update.plan_json,&value.request_digest.as_str(),&value.accepted_digest.as_str(),&revisions,&value.state.as_str(),&steps,&value.safe_error_code,&value.idempotency.principal,&value.idempotency.operation_kind,&value.idempotency.key]).await.map_err(database)?;
    field(&row, 0)
}

pub(super) async fn save(
    db: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    value: &OperationV1,
) -> PortResult<u64> {
    let update = value
        .journal_update()
        .map_err(|_| invalid("control.pg.journal_inputs"))?;
    let next = revision(update.next_generation)?;
    let previous = revision(update.expected_generation)?;
    let steps = encode(&value.steps)?;
    let revisions = encode(&value.expected_revisions)?;
    let changed=db.execute(&format!("UPDATE \"{schema}\".operations SET state=$1,generation=$2,steps_json=$3,safe_error_code=$4,updated_at=clock_timestamp() WHERE workspace_id=$5 AND operation_id=$6 AND generation=$7 AND plan_json=$8 AND request_digest=$9 AND accepted_change_digest=$10 AND expected_revisions_json=$11 AND principal=$12 AND operation_kind=$13 AND idempotency_key=$14"),
        &[&value.state.as_str(),&next,&steps,&value.safe_error_code,&value.workspace_id.as_str(),&value.operation_id.as_str(),&previous,&update.plan_json,&value.request_digest.as_str(),&value.accepted_digest.as_str(),&revisions,&value.idempotency.principal,&value.idempotency.operation_kind,&value.idempotency.key]).await.map_err(database)?;
    if changed != 1 {
        return Err(conflict("control.pg.journal_generation"));
    }
    Ok(update.next_generation)
}
