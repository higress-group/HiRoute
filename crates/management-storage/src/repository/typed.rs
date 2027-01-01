//! Existing typed source/pool ports share the same sealed Control effect transaction.
use super::{PgControlRepository, effects, sql::*};
use deadpool_postgres::GenericClient;
use hiroute_domain::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
struct Projection {
    source: ComputeSourceV1,
    binding: Option<SourceBindingV1>,
    inventory: Option<ComputeInventorySnapshotV1>,
    pools: Vec<CredentialPoolV1>,
}

#[allow(clippy::too_many_arguments)] // Fixed SQL record identity and digest columns.
async fn read_record<C: GenericClient + Sync>(
    db: &C,
    schema: &str,
    table: &str,
    key_column: &str,
    workspace: &str,
    id: &str,
    json_column: &str,
    digest_column: &str,
) -> PortResult<Option<(String, String)>> {
    let row=db.query_opt(&format!("SELECT {json_column},{digest_column},owner_operation_id FROM \"{schema}\".{table} WHERE workspace_id=$1 AND {key_column}=$2"),&[&workspace,&id]).await.map_err(database)?;
    row.as_ref()
        .map(|row| {
            let encoded: String = field(row, 0)?;
            let value: Value = decode(&encoded)?;
            if CanonicalDigest::of(&value)
                .map_err(|_| corrupt("compute.pg.record_digest"))?
                .as_str()
                != field::<String>(row, 1)?
            {
                return Err(corrupt("compute.pg.record_digest"));
            }
            Ok((encoded, field(row, 2)?))
        })
        .transpose()
}

async fn projection(
    db: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    workspace: &str,
    source: &str,
    binding: Option<&str>,
) -> PortResult<Option<(Projection, Value)>> {
    let Some((source_json, owner)) = read_record(
        db,
        schema,
        "compute_sources",
        "source_id",
        workspace,
        source,
        "source_json",
        "source_digest",
    )
    .await?
    else {
        let collision=db.query_one(&format!("SELECT EXISTS(SELECT 1 FROM \"{schema}\".source_bindings WHERE workspace_id=$1 AND (source_id=$2 OR binding_id=$3)) OR EXISTS(SELECT 1 FROM \"{schema}\".source_inventory_snapshots WHERE workspace_id=$1 AND source_id=$2) OR EXISTS(SELECT 1 FROM \"{schema}\".credential_pools WHERE workspace_id=$1 AND source_id=$2)"),&[&workspace,&source,&binding]).await.map_err(database)?;
        if field::<bool>(&collision, 0)? {
            return Err(conflict("compute.pg.partial_or_foreign_projection"));
        }
        return Ok(None);
    };
    let source_value: ComputeSourceV1 = decode(&source_json)?;
    source_value
        .validate_shape()
        .map_err(|_| corrupt("compute.pg.source"))?;
    if source_value.source_id != source {
        return Err(corrupt("compute.pg.source_identity"));
    }

    let (binding_value, binding_owner) = if let Some(id) = binding {
        match read_record(
            db,
            schema,
            "source_bindings",
            "binding_id",
            workspace,
            id,
            "binding_json",
            "binding_digest",
        )
        .await?
        {
            Some((json, owner)) => (Some(decode(&json)?), Some(owner)),
            None => (None, None),
        }
    } else {
        (None, None)
    };
    let (inventory, inventory_owner) = match read_record(
        db,
        schema,
        "source_inventory_snapshots",
        "source_id",
        workspace,
        source,
        "inventory_json",
        "inventory_digest",
    )
    .await?
    {
        Some((json, owner)) => (Some(decode(&json)?), Some(owner)),
        None => (None, None),
    };
    let rows=db.query(&format!("SELECT pool_id FROM \"{schema}\".credential_pools WHERE workspace_id=$1 AND source_id=$2 ORDER BY pool_id"),&[&workspace,&source]).await.map_err(database)?;
    let mut pools = Vec::new();
    let mut pool_owners = std::collections::BTreeMap::new();
    for row in rows {
        let id: String = field(&row, 0)?;
        let (json, owner) = read_record(
            db,
            schema,
            "credential_pools",
            "pool_id",
            workspace,
            &id,
            "pool_json",
            "pool_digest",
        )
        .await?
        .ok_or_else(|| corrupt("compute.pg.pool"))?;
        let pool: CredentialPoolV1 = decode(&json)?;
        pool.validate().map_err(|_| corrupt("compute.pg.pool"))?;
        pools.push(pool);
        pool_owners.insert(id, owner);
    }
    if let Some(value) = &binding_value {
        let value: &SourceBindingV1 = value;
        value
            .validate_shape()
            .map_err(|_| corrupt("compute.pg.binding"))?;
        if value.source_id != source || binding != Some(value.binding_id.as_str()) {
            return Err(corrupt("compute.pg.binding_identity"));
        }
    }
    if let Some(value) = &inventory {
        let value: &ComputeInventorySnapshotV1 = value;
        value
            .validate()
            .map_err(|_| corrupt("compute.pg.inventory"))?;
        if value.source_id != source
            || value.endpoint_profile_id != source_value.identity.endpoint_profile_id
        {
            return Err(corrupt("compute.pg.inventory_identity"));
        }
    }
    if pools.iter().any(|pool| pool.source_id != source) {
        return Err(corrupt("compute.pg.pool_source"));
    }
    Ok(Some((
        Projection {
            source: source_value,
            binding: binding_value,
            inventory,
            pools,
        },
        serde_json::json!({"source":owner,"binding":binding_owner,"inventory":inventory_owner,"pools":pool_owners}),
    )))
}

pub(super) async fn stage(
    db: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    operation: &OperationV1,
) -> PortResult<()> {
    let workspace = operation.workspace_id.as_str();
    let id = operation.operation_id.as_str();
    if let Some(mutation) = operation.plan.compute_source() {
        let desired = mutation.desired();
        let before = projection(
            db,
            schema,
            workspace,
            mutation.source_id(),
            mutation
                .desired_projection()
                .map(|value| value.binding.binding_id.as_str()),
        )
        .await?;
        mutation
            .validate_against(before.as_ref().map(|(value, _)| &value.source))
            .map_err(|_| conflict("compute.pg.source_cas"))?;
        let mut after = Projection {
            source: desired.clone(),
            binding: before.as_ref().and_then(|(value, _)| value.binding.clone()),
            inventory: before
                .as_ref()
                .and_then(|(value, _)| value.inventory.clone()),
            pools: before
                .as_ref()
                .map(|(value, _)| value.pools.clone())
                .unwrap_or_default(),
        };
        if let Some(projection) = mutation.desired_projection() {
            projection
                .validate_shape()
                .map_err(|_| invalid("compute.pg.projection"))?;
            let expected = mutation
                .expected_projection()
                .ok_or_else(|| invalid("compute.pg.projection_expected"))?;
            if expected.source_revision
                != before
                    .as_ref()
                    .map_or(0, |(value, _)| value.source.revision)
                || expected.binding_revision
                    != after.binding.as_ref().map_or(0, |value| value.revision)
                || expected.inventory_revision
                    != after
                        .inventory
                        .as_ref()
                        .map_or(0, |value| value.inventory_revision)
                || expected.source_digest
                    != before
                        .as_ref()
                        .map(|(value, _)| CanonicalDigest::of(&value.source))
                        .transpose()
                        .map_err(|_| corrupt("compute.pg.source_digest"))?
                || expected.binding_digest
                    != after
                        .binding
                        .as_ref()
                        .map(CanonicalDigest::of)
                        .transpose()
                        .map_err(|_| corrupt("compute.pg.binding_digest"))?
                || expected.inventory_digest
                    != after
                        .inventory
                        .as_ref()
                        .map(CanonicalDigest::of)
                        .transpose()
                        .map_err(|_| corrupt("compute.pg.inventory_digest"))?
            {
                return Err(conflict("compute.pg.projection_cas"));
            }
            after.binding = Some(projection.binding.clone());
            after.inventory = Some(projection.inventory.clone());
            after.pools = projection
                .credential_pool_identity
                .as_ref()
                .and_then(|identity| {
                    after
                        .pools
                        .iter()
                        .find(|pool| pool.pool_id == identity.pool_id)
                        .map(|pool| (pool, identity))
                })
                .map(|(pool, identity)| {
                    let rebound = pool
                        .rebind_registered_identity(identity)
                        .map_err(|_| conflict("compute.pg.pool_rebind"))?;
                    rebound
                        .validate_against_binding(&projection.binding)
                        .map_err(|_| conflict("compute.pg.pool_binding"))?;
                    Ok::<_, PortError>(rebound)
                })
                .transpose()?
                .into_iter()
                .collect();
        }
        let before_json = before
            .as_ref()
            .map(|(value, _)| encode(value))
            .transpose()?;
        let after_json = encode(&after)?;
        let owners = encode(
            &before
                .as_ref()
                .map(|(_, owners)| owners.clone())
                .unwrap_or(Value::Null),
        )?;
        db.execute(&format!("INSERT INTO \"{schema}\".typed_compute_effects(workspace_id,operation_id,kind,identity,before_json,after_json,before_owners_json) VALUES($1,$2,'source',$3,$4,$5,$6)"),&[&workspace,&id,&mutation.source_id(),&before_json,&after_json,&owners]).await.map_err(database)?;
    } else if let Some(mutation) = operation.plan.credential_pool() {
        let desired = mutation.desired();
        let before = read_record(
            db,
            schema,
            "credential_pools",
            "pool_id",
            workspace,
            &desired.pool_id,
            "pool_json",
            "pool_digest",
        )
        .await?;
        let current: Option<CredentialPoolV1> =
            before.as_ref().map(|(json, _)| decode(json)).transpose()?;
        mutation
            .validate_against(current.as_ref())
            .map_err(|_| conflict("compute.pg.pool_cas"))?;
        let rows=db.query(&format!("SELECT binding_json FROM \"{schema}\".source_bindings WHERE workspace_id=$1 AND source_id=$2"),&[&workspace,&desired.source_id]).await.map_err(database)?;
        let mut found = false;
        for row in rows {
            let binding: SourceBindingV1 = decode(&field::<String>(&row, 0)?)?;
            if binding.credential_pool_id.as_deref() == Some(&desired.pool_id) {
                desired
                    .validate_against_binding(&binding)
                    .map_err(|_| conflict("compute.pg.pool_binding"))?;
                found = true;
            }
        }
        if !found {
            return Err(conflict("compute.pg.pool_binding_missing"));
        }
        let before_json = before.as_ref().map(|(json, _)| json);
        let after_json = encode(desired)?;
        let owners = encode(&before.as_ref().map(|(_, owner)| owner.clone()))?;
        db.execute(&format!("INSERT INTO \"{schema}\".typed_compute_effects(workspace_id,operation_id,kind,identity,before_json,after_json,before_owners_json) VALUES($1,$2,'pool',$3,$4,$5,$6)"),&[&workspace,&id,&desired.pool_id,&before_json,&after_json,&owners]).await.map_err(database)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)] // One explicit transaction and fully scoped typed record.
async fn store<T: Serialize>(
    db: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    table: &str,
    id_column: &str,
    json_column: &str,
    digest_column: &str,
    workspace: &str,
    id: &str,
    value: &T,
    owner: &str,
    source: Option<&str>,
) -> PortResult<()> {
    let value = encode(value)?;
    let parsed: Value = decode(&value)?;
    let digest = CanonicalDigest::of(&parsed).map_err(|_| invalid("compute.pg.digest"))?;
    let extra = if source.is_some() { ",source_id" } else { "" };
    let parameter = if source.is_some() { ",$6" } else { "" };
    let sql = format!(
        "INSERT INTO \"{schema}\".{table}(workspace_id,{id_column},{json_column},{digest_column},owner_operation_id{extra}) VALUES($1,$2,$3,$4,$5{parameter}) ON CONFLICT(workspace_id,{id_column}) DO UPDATE SET {json_column}=excluded.{json_column},{digest_column}=excluded.{digest_column},owner_operation_id=excluded.owner_operation_id"
    );
    let digest_value = digest.as_str();
    let mut args: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> =
        vec![&workspace, &id, &value, &digest_value, &owner];
    let source_value = source.unwrap_or("");
    if source.is_some() {
        args.push(&source_value);
    }
    db.execute(&sql, &args).await.map_err(database)?;
    Ok(())
}

async fn write_projection(
    db: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    workspace: &str,
    id: &str,
    value: Option<&Projection>,
    owners: &Value,
    fallback_owner: &str,
) -> PortResult<()> {
    let Some(value) = value else {
        for table in [
            "source_bindings",
            "source_inventory_snapshots",
            "credential_pools",
            "compute_sources",
        ] {
            db.execute(
                &format!("DELETE FROM \"{schema}\".{table} WHERE workspace_id=$1 AND source_id=$2"),
                &[&workspace, &id],
            )
            .await
            .map_err(database)?;
        }
        return Ok(());
    };
    for table in [
        "source_bindings",
        "source_inventory_snapshots",
        "credential_pools",
    ] {
        db.execute(
            &format!("DELETE FROM \"{schema}\".{table} WHERE workspace_id=$1 AND source_id=$2"),
            &[&workspace, &id],
        )
        .await
        .map_err(database)?;
    }
    let owner = |key: &str| {
        owners
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or(fallback_owner)
    };
    store(
        db,
        schema,
        "compute_sources",
        "source_id",
        "source_json",
        "source_digest",
        workspace,
        id,
        &value.source,
        owner("source"),
        None,
    )
    .await?;
    if let Some(binding) = &value.binding {
        store(
            db,
            schema,
            "source_bindings",
            "binding_id",
            "binding_json",
            "binding_digest",
            workspace,
            &binding.binding_id,
            binding,
            owner("binding"),
            Some(id),
        )
        .await?;
    }
    if let Some(inventory) = &value.inventory {
        store(
            db,
            schema,
            "source_inventory_snapshots",
            "source_id",
            "inventory_json",
            "inventory_digest",
            workspace,
            id,
            inventory,
            owner("inventory"),
            None,
        )
        .await?;
    }
    for pool in &value.pools {
        let owner = owners
            .get("pools")
            .and_then(|values| values.get(&pool.pool_id))
            .and_then(Value::as_str)
            .unwrap_or(fallback_owner);
        store(
            db,
            schema,
            "credential_pools",
            "pool_id",
            "pool_json",
            "pool_digest",
            workspace,
            &pool.pool_id,
            pool,
            owner,
            Some(id),
        )
        .await?;
    }
    Ok(())
}

pub(super) async fn activate(
    db: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    operation: &OperationV1,
) -> PortResult<()> {
    let workspace = operation.workspace_id.as_str();
    let id = operation.operation_id.as_str();
    let Some(row)=db.query_opt(&format!("SELECT kind,identity,before_json,after_json FROM \"{schema}\".typed_compute_effects WHERE workspace_id=$1 AND operation_id=$2"),&[&workspace,&id]).await.map_err(database)?else{return Ok(());};
    let kind: String = field(&row, 0)?;
    let identity: String = field(&row, 1)?;
    let before: Option<String> = field(&row, 2)?;
    let after: String = field(&row, 3)?;
    if kind == "source" {
        let after: Projection = decode(&after)?;
        let current = projection(
            db,
            schema,
            workspace,
            &identity,
            after
                .binding
                .as_ref()
                .map(|value| value.binding_id.as_str()),
        )
        .await?
        .map(|(value, _)| encode(&value))
        .transpose()?;
        if current != before {
            return Err(conflict("compute.pg.source_activation_cas"));
        }
        write_projection(
            db,
            schema,
            workspace,
            &identity,
            Some(&after),
            &Value::Null,
            id,
        )
        .await?;
    } else if kind == "pool" {
        let current = read_record(
            db,
            schema,
            "credential_pools",
            "pool_id",
            workspace,
            &identity,
            "pool_json",
            "pool_digest",
        )
        .await?
        .map(|(json, _)| json);
        if current != before {
            return Err(conflict("compute.pg.pool_activation_cas"));
        }
        let pool: CredentialPoolV1 = decode(&after)?;
        store(
            db,
            schema,
            "credential_pools",
            "pool_id",
            "pool_json",
            "pool_digest",
            workspace,
            &identity,
            &pool,
            id,
            Some(&pool.source_id),
        )
        .await?;
    } else {
        return Err(corrupt("compute.pg.effect_kind"));
    }
    Ok(())
}

pub(super) async fn matches(
    db: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    operation: &OperationV1,
) -> PortResult<bool> {
    let workspace = operation.workspace_id.as_str();
    let id = operation.operation_id.as_str();
    let Some(row)=db.query_opt(&format!("SELECT kind,identity,after_json FROM \"{schema}\".typed_compute_effects WHERE workspace_id=$1 AND operation_id=$2"),&[&workspace,&id]).await.map_err(database)?else{return Ok(true);};
    let kind: String = field(&row, 0)?;
    let identity: String = field(&row, 1)?;
    let after: String = field(&row, 2)?;
    if kind == "source" {
        let expected: Projection = decode(&after)?;
        let current = projection(
            db,
            schema,
            workspace,
            &identity,
            expected
                .binding
                .as_ref()
                .map(|value| value.binding_id.as_str()),
        )
        .await?;
        Ok(current.as_ref().is_some_and(|(value, owners)| {
            encode(value).ok().as_deref() == Some(after.as_str())
                && owners.get("source").and_then(Value::as_str) == Some(id)
        }))
    } else if kind == "pool" {
        Ok(read_record(
            db,
            schema,
            "credential_pools",
            "pool_id",
            workspace,
            &identity,
            "pool_json",
            "pool_digest",
        )
        .await?
        .is_some_and(|(value, owner)| value == after && owner == id))
    } else {
        Err(corrupt("compute.pg.effect_kind"))
    }
}

pub(super) async fn compensate(
    db: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    operation: &OperationV1,
) -> PortResult<bool> {
    if !matches(db, schema, operation).await? {
        return Ok(false);
    }
    let workspace = operation.workspace_id.as_str();
    let id = operation.operation_id.as_str();
    let Some(row)=db.query_opt(&format!("SELECT kind,identity,before_json,before_owners_json FROM \"{schema}\".typed_compute_effects WHERE workspace_id=$1 AND operation_id=$2"),&[&workspace,&id]).await.map_err(database)?else{return Ok(true);};
    let kind: String = field(&row, 0)?;
    let identity: String = field(&row, 1)?;
    let before: Option<String> = field(&row, 2)?;
    let owners: Value = decode(&field::<String>(&row, 3)?)?;
    if kind == "source" {
        let value: Option<Projection> = before.as_deref().map(decode).transpose()?;
        write_projection(
            db,
            schema,
            workspace,
            &identity,
            value.as_ref(),
            &owners,
            id,
        )
        .await?;
    } else if kind == "pool" {
        if let Some(json) = before {
            let pool: CredentialPoolV1 = decode(&json)?;
            let owner = owners
                .as_str()
                .ok_or_else(|| corrupt("compute.pg.pool_before_owner"))?;
            store(
                db,
                schema,
                "credential_pools",
                "pool_id",
                "pool_json",
                "pool_digest",
                workspace,
                &identity,
                &pool,
                owner,
                Some(&pool.source_id),
            )
            .await?;
        } else {
            db.execute(
                &format!(
                    "DELETE FROM \"{schema}\".credential_pools WHERE workspace_id=$1 AND pool_id=$2"
                ),
                &[&workspace, &identity],
            )
            .await
            .map_err(database)?;
        }
    } else {
        return Err(corrupt("compute.pg.effect_kind"));
    }
    Ok(true)
}

impl ComputeSourceControlPort for PgControlRepository {
    fn apply_compute_source(
        &self,
        id: &OperationId,
        workspace: &WorkspaceId,
        expected: u64,
        mutation: &ComputeSourceMutationV1,
    ) -> PortResult<OwnedEffectV1> {
        let operation = self
            .load_operation(id)?
            .ok_or_else(|| error(PortErrorCode::NotFound, "compute.pg.operation"))?;
        if operation.plan.compute_source().as_ref() != Some(mutation) {
            return Err(error(
                PortErrorCode::PermissionDenied,
                "compute.pg.source_sealed_input",
            ));
        }
        effects::stage(self, id, workspace, expected, operation.plan.control())
    }
}
impl CredentialPoolControlPort for PgControlRepository {
    fn apply_credential_pool(
        &self,
        id: &OperationId,
        workspace: &WorkspaceId,
        expected: u64,
        mutation: &CredentialPoolMutationV1,
    ) -> PortResult<OwnedEffectV1> {
        let operation = self
            .load_operation(id)?
            .ok_or_else(|| error(PortErrorCode::NotFound, "compute.pg.operation"))?;
        if operation.plan.credential_pool() != Some(mutation) {
            return Err(error(
                PortErrorCode::PermissionDenied,
                "compute.pg.pool_sealed_input",
            ));
        }
        effects::stage(self, id, workspace, expected, operation.plan.control())
    }
}
