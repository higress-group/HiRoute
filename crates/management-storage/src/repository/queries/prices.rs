use super::*;
use deadpool_postgres::GenericClient;

async fn read<C: GenericClient + Sync>(
    db: &C,
    schema: &str,
    target: &PriceTargetV1,
) -> PortResult<Option<(SourcePriceOverrideV1, String)>> {
    let key = target.digest().map_err(|_| invalid("prices.pg.target"))?;
    let row = db.query_opt(&format!("SELECT override_json,override_digest,revision,source_id,owner_operation_id FROM \"{schema}\".source_price_overrides WHERE workspace_id=$1 AND target_digest=$2"), &[&target.workspace_id.as_str(), &key.as_str()]).await.map_err(database)?;
    row.map(|row| {
        let value: SourcePriceOverrideV1 = decode(&field::<String>(&row, 0)?)?;
        value
            .validate()
            .map_err(|_| corrupt("prices.pg.override"))?;
        if value.target != *target
            || value.revision != unsigned(field(&row, 2)?)?
            || value.target.source_id != field::<String>(&row, 3)?
            || CanonicalDigest::of(&value)
                .map_err(|_| corrupt("prices.pg.digest"))?
                .as_str()
                != field::<String>(&row, 1)?
        {
            return Err(corrupt("prices.pg.identity"));
        }
        Ok((value, field(&row, 4)?))
    })
    .transpose()
}
async fn write(
    db: &Transaction<'_>,
    schema: &str,
    value: &SourcePriceOverrideV1,
    owner: &str,
) -> PortResult<()> {
    value
        .validate()
        .map_err(|_| invalid("prices.pg.override"))?;
    let key = value
        .target
        .digest()
        .map_err(|_| invalid("prices.pg.target"))?;
    let digest = CanonicalDigest::of(value).map_err(|_| invalid("prices.pg.digest"))?;
    db.execute(&format!("INSERT INTO \"{schema}\".source_price_overrides(workspace_id,target_digest,source_id,revision,override_json,override_digest,owner_operation_id) VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT(workspace_id,target_digest) DO UPDATE SET source_id=excluded.source_id,revision=excluded.revision,override_json=excluded.override_json,override_digest=excluded.override_digest,owner_operation_id=excluded.owner_operation_id"), &[&value.target.workspace_id.as_str(), &key.as_str(), &value.target.source_id, &revision(value.revision)?, &encode(value)?, &digest.as_str(), &owner]).await.map_err(database)?;
    Ok(())
}
async fn validate_source(
    db: &Transaction<'_>,
    schema: &str,
    change: &SourcePriceChangeV2,
) -> PortResult<()> {
    let workspace = change.target.workspace_id.as_str();
    let model = match &change.target.model_identity {
        PriceModelIdentityV1::CatalogModel(id) | PriceModelIdentityV1::LocalModel(id) => id,
    };
    let current = db.query_opt(&format!("SELECT source_json,source_digest FROM \"{schema}\".compute_management_sources WHERE workspace_id=$1 AND source_id=$2"), &[&workspace, &change.target.source_id]).await.map_err(database)?;
    if let Some(row) = &current {
        let source: ComputeManagementSourceV2 = decode(&field::<String>(row, 0)?)?;
        source.validate().map_err(|_| corrupt("prices.pg.source"))?;
        if source.source_id != change.target.source_id
            || CanonicalDigest::of(&source)
                .map_err(|_| corrupt("prices.pg.source_digest"))?
                .as_str()
                != field::<String>(row, 1)?
        {
            return Err(corrupt("prices.pg.source_digest"));
        }
        if source.revision == change.expected_source_revision
            && source.lineage_digest == change.target.source_identity_digest
            && source.models.iter().any(|binding| {
                binding.binding_id == change.binding_id
                    && binding.revision == change.expected_binding_revision
                    && binding
                        .catalog_configuration_id
                        .as_ref()
                        .unwrap_or(&binding.model_ref)
                        == model
            })
        {
            return Ok(());
        }
    }
    let legacy = db.query_opt(&format!("SELECT s.source_json,s.source_digest,b.binding_json,b.binding_digest FROM \"{schema}\".compute_sources s JOIN \"{schema}\".source_bindings b ON b.workspace_id=s.workspace_id AND b.source_id=s.source_id WHERE s.workspace_id=$1 AND s.source_id=$2 AND b.binding_id=$3"), &[&workspace,&change.target.source_id,&change.binding_id]).await.map_err(database)?;
    if let Some(row) = legacy {
        let source: ComputeSourceV1 = decode(&field::<String>(&row, 0)?)?;
        let binding: SourceBindingV1 = decode(&field::<String>(&row, 2)?)?;
        source
            .validate_shape()
            .map_err(|_| corrupt("prices.pg.source"))?;
        binding
            .validate_shape()
            .map_err(|_| corrupt("prices.pg.binding"))?;
        if CanonicalDigest::of(&source)
            .map_err(|_| corrupt("prices.pg.digest"))?
            .as_str()
            != field::<String>(&row, 1)?
            || CanonicalDigest::of(&binding)
                .map_err(|_| corrupt("prices.pg.digest"))?
                .as_str()
                != field::<String>(&row, 3)?
        {
            return Err(corrupt("prices.pg.digest"));
        }
        if source.source_id == change.target.source_id
            && source.revision == change.expected_source_revision
            && source.identity_digest == change.target.source_identity_digest
            && binding.binding_id == change.binding_id
            && binding.source_id == source.source_id
            && binding.source_identity_digest == source.identity_digest
            && binding.revision == change.expected_binding_revision
            && binding.model_configuration_id == *model
        {
            return Ok(());
        }
    }
    if current.is_none() {
        let row = db.query_one(&format!("SELECT EXISTS(SELECT 1 FROM \"{schema}\".compute_sources WHERE workspace_id=$1 AND source_id=$2)"), &[&workspace,&change.target.source_id]).await.map_err(database)?;
        if !field::<bool>(&row, 0)? {
            return Err(error(PortErrorCode::NotFound, "prices.pg.source"));
        }
    }
    Err(conflict("prices.pg.identity_cas"))
}
pub(super) async fn stage(
    db: &Transaction<'_>,
    schema: &str,
    operation: &OperationV1,
) -> PortResult<()> {
    let Some(change) = operation.plan.source_price_change() else {
        return Ok(());
    };
    change.validate().map_err(|_| invalid("prices.pg.change"))?;
    if change.target.workspace_id != operation.workspace_id {
        return Err(invalid("prices.pg.workspace"));
    }
    let before = read(db, schema, &change.target).await?;
    if before.as_ref().map(|(value, _)| value) != change.before.as_ref() {
        return Err(conflict("prices.pg.override_cas"));
    }
    validate_source(db, schema, &change).await?;
    let owner = before.map(|(_, owner)| owner);
    db.execute(&format!("INSERT INTO \"{schema}\".source_price_effects(operation_id,workspace_id,before_owner_operation_id) VALUES($1,$2,$3)"), &[&operation.operation_id.as_str(), &operation.workspace_id.as_str(), &owner]).await.map_err(database)?;
    Ok(())
}
pub(super) async fn activate(
    db: &Transaction<'_>,
    schema: &str,
    operation: &OperationV1,
) -> PortResult<()> {
    let Some(change) = operation.plan.source_price_change() else {
        return Ok(());
    };
    if read(db, schema, &change.target)
        .await?
        .map(|(value, _)| value)
        != change.before
    {
        return Err(conflict("prices.pg.override_cas"));
    }
    validate_source(db, schema, &change).await?;
    write(db, schema, &change.after, operation.operation_id.as_str()).await
}
pub(super) async fn matches(
    db: &Transaction<'_>,
    schema: &str,
    operation: &OperationV1,
) -> PortResult<bool> {
    let Some(change) = operation.plan.source_price_change() else {
        return Ok(true);
    };
    Ok(read(db, schema, &change.target)
        .await?
        .is_some_and(|(value, owner)| {
            value == change.after && owner == operation.operation_id.as_str()
        }))
}
pub(super) async fn compensate(
    db: &Transaction<'_>,
    schema: &str,
    operation: &OperationV1,
) -> PortResult<bool> {
    let Some(change) = operation.plan.source_price_change() else {
        return Ok(true);
    };
    if !matches(db, schema, operation).await? {
        return Ok(false);
    }
    let row = db.query_one(&format!("SELECT before_owner_operation_id FROM \"{schema}\".source_price_effects WHERE workspace_id=$1 AND operation_id=$2"), &[&operation.workspace_id.as_str(), &operation.operation_id.as_str()]).await.map_err(database)?;
    match change.before {
        Some(before) => {
            write(
                db,
                schema,
                &before,
                &field::<Option<String>>(&row, 0)?
                    .ok_or_else(|| corrupt("prices.pg.before_owner"))?,
            )
            .await?
        }
        None => {
            db.execute(&format!("DELETE FROM \"{schema}\".source_price_overrides WHERE workspace_id=$1 AND target_digest=$2"), &[&operation.workspace_id.as_str(), &change.target.digest().map_err(|_|invalid("prices.pg.target"))?.as_str()]).await.map_err(database)?;
        }
    }
    Ok(true)
}
impl PgControlRepository {
    /// Only the actual committed price writer may build its post-commit
    /// generation while ordinary readers remain fenced by that same writer.
    pub fn require_price_install_owner(&self, operation: &OperationV1) -> PortResult<()> {
        self.check_workspace(&operation.workspace_id)?;
        let schema = self.schema().to_owned();
        let operation = operation.clone();
        self.run(move |pool| async move {
            let mut db = pool
                .get()
                .await
                .map_err(|_| unavailable("prices.pg.acquire"))?;
            let tx = db.transaction().await.map_err(database)?;
            super::super::records::lock_workspace(&tx, &schema, operation.workspace_id.as_str())
                .await?;
            if operation.state != OperationState::Activating
                || operation.step(OperationStepKind::Activate).status
                    != OperationStepStatus::Applied
                || !super::super::records::current(&tx, &schema, &operation).await?
            {
                return Err(conflict("prices.pg.install_stage"));
            }
            super::super::records::writer(
                &tx,
                &schema,
                operation.workspace_id.as_str(),
                operation.operation_id.as_str(),
            )
            .await?;
            let change = operation
                .plan
                .source_price_change()
                .ok_or_else(|| invalid("prices.pg.install_plan"))?;
            let Some((value, owner)) = read(&tx, &schema, &change.target).await? else {
                return Err(conflict("prices.pg.install_missing"));
            };
            if value != change.after || owner != operation.operation_id.as_str() {
                return Err(conflict("prices.pg.install_owner"));
            }
            tx.commit().await.map_err(database)
        })
    }
    pub fn source_price_override(
        &self,
        target: &PriceTargetV1,
    ) -> PortResult<Option<SourcePriceOverrideV1>> {
        self.check_workspace(&target.workspace_id)?;
        let schema = self.schema().to_owned();
        let target = target.clone();
        self.run(move |pool| async move {
            let client = pool
                .get()
                .await
                .map_err(|_| unavailable("prices.pg.acquire"))?;
            Ok(read(&client, &schema, &target)
                .await?
                .map(|(value, _)| value))
        })
    }
    pub fn source_price_overrides(
        &self,
        workspace: &WorkspaceId,
    ) -> PortResult<Vec<SourcePriceOverrideV1>> {
        self.check_workspace(workspace)?;
        let schema = self.schema().to_owned();
        let workspace = workspace.clone();
        self.run(move |pool| async move {
            let mut client = pool.get().await.map_err(|_|unavailable("prices.pg.acquire"))?;
            let tx = client.build_transaction().isolation_level(tokio_postgres::IsolationLevel::RepeatableRead).read_only(true).start().await.map_err(database)?;
            let rows = tx.query(&format!("SELECT override_json,target_digest FROM \"{schema}\".source_price_overrides WHERE workspace_id=$1 ORDER BY target_digest"), &[&workspace.as_str()]).await.map_err(database)?;
            let mut result = Vec::with_capacity(rows.len());
            for row in rows { let value: SourcePriceOverrideV1 = decode(&field::<String>(&row,0)?)?; if value.target.workspace_id != workspace || value.target.digest().map_err(|_|corrupt("prices.pg.target"))?.as_str() != field::<String>(&row,1)? { return Err(corrupt("prices.pg.workspace_target")); } result.push(read(&tx,&schema,&value.target).await?.ok_or_else(||corrupt("prices.pg.missing"))?.0); }
            tx.commit().await.map_err(database)?; Ok(result)
        })
    }
}
