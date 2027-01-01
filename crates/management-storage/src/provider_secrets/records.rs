use super::*;
use deadpool_postgres::GenericClient;
use serde_json::json;

pub(super) struct Head {
    pub generation: u64,
    pub reference: CredentialRefV1,
    pub active: bool,
    pub owner: String,
}
pub(super) struct Record {
    pub workspace: String,
    pub operation: OperationId,
    pub mutation: SecretMutationV1,
    // Recovered from the admitted operation, never supplied by the effect row.
    pub previous: Option<ComputeManagedCredentialV2>,
    pub reference: CredentialRefV1,
    pub fingerprint: CanonicalDigest,
    pub nonce: Vec<u8>,
    pub ciphertext: Vec<u8>,
    pub activated: bool,
    pub compensated: bool,
}
impl Record {
    pub fn effect(&self) -> PortResult<OwnedEffectV1> {
        Ok(OwnedEffectV1 {
            effect_id: format!("secret:{}", self.reference.credential_id()),
            kind: OwnedEffectKind::Secret,
            target: self.reference.credential_id().into(),
            before_fingerprint: self.previous.as_ref().map(|key| key.fingerprint.clone()),
            after_fingerprint: Some(self.fingerprint.clone()),
            compensation: json!({
                "schema": "hiroute.management-provider-secret-effect/v1",
                "operation_id": self.operation.as_str(),
                "credential_id": self.reference.credential_id(),
                "mutation_digest": CanonicalDigest::of(&self.mutation).map_err(|_| invalid())?
            })
            .into(),
        })
    }
    pub fn authenticate(&self, key: &SnapshotProtectionKey) -> PortResult<ProtectedSecret> {
        let reference = staged_reference(&self.mutation, &self.workspace)?;
        if self.reference != reference || self.mutation.fingerprint() != Some(&self.fingerprint) {
            return Err(conflict());
        }
        let aad = crate::snapshot::material_aad(
            &self.workspace,
            self.reference.credential_id(),
            self.reference.generation(),
            "provider",
            &encode(&self.reference)?,
            self.fingerprint.as_str(),
            None,
        )?;
        let value = key.open(&aad, &self.nonce, &self.ciphertext)?;
        if key.fingerprint(&value)? != self.fingerprint {
            return Err(conflict());
        }
        Ok(value)
    }
}
pub(super) fn after_reference(
    reference: &CredentialRefV1,
    generation: u64,
) -> PortResult<CredentialRefV1> {
    CredentialRefV1::new(
        reference.credential_id(),
        reference.owner_scope(),
        reference.subject(),
        reference.purpose(),
        reference.allowed_destinations().clone(),
        generation,
    )
    .map_err(|_| invalid())
}
pub(super) fn same_authority(a: &CredentialRefV1, b: &CredentialRefV1) -> bool {
    a.credential_id() == b.credential_id()
        && a.owner_scope() == b.owner_scope()
        && a.subject() == b.subject()
        && a.purpose() == b.purpose()
        && a.allowed_destinations() == b.allowed_destinations()
}
pub(super) async fn read_head<C: GenericClient + Sync>(
    db: &C,
    schema: &str,
    workspace: &str,
    id: &str,
) -> PortResult<Option<Head>> {
    let row=db.query_opt(&format!("SELECT generation::text,reference_json,active,owner_operation_id FROM \"{schema}\".provider_secret_heads WHERE workspace_id=$1 AND credential_id=$2"),&[&workspace,&id]).await.map_err(database)?;
    row.map(|row| {
        let generation = row
            .try_get::<_, String>(0)
            .map_err(database)?
            .parse()
            .map_err(|_| invalid())?;
        let reference: CredentialRefV1 = decode(&row.try_get::<_, String>(1).map_err(database)?)?;
        if reference.generation() != generation || reference.credential_id() != id {
            return Err(conflict());
        }
        Ok(Head {
            generation,
            reference,
            active: row.try_get(2).map_err(database)?,
            owner: row.try_get(3).map_err(database)?,
        })
    })
    .transpose()
}
pub(super) async fn read_record(
    db: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    journal: &OperationV1,
    id: &str,
) -> PortResult<Option<Record>> {
    let workspace = journal.workspace_id.as_str();
    let operation = &journal.operation_id;
    let row=db.query_opt(&format!("SELECT mutation_json,reference_json,fingerprint,nonce,ciphertext,activated,compensated FROM \"{schema}\".provider_secret_effects WHERE workspace_id=$1 AND operation_id=$2 AND credential_id=$3"),&[&workspace,&operation.as_str(),&id]).await.map_err(database)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let mutation = mutation_from_journal(
        &row.try_get::<_, String>(0).map_err(database)?,
        journal.plan.secrets(),
        id,
    )?;
    let previous = authorize_mutation(journal, &mutation, workspace, Phase::Observe)?;
    let value = Record {
        workspace: workspace.into(),
        operation: operation.clone(),
        mutation,
        previous,
        reference: decode(&row.try_get::<_, String>(1).map_err(database)?)?,
        fingerprint: CanonicalDigest::parse(row.try_get::<_, String>(2).map_err(database)?)
            .map_err(|_| invalid())?,
        nonce: row.try_get(3).map_err(database)?,
        ciphertext: row.try_get(4).map_err(database)?,
        activated: row.try_get(5).map_err(database)?,
        compensated: row.try_get(6).map_err(database)?,
    };
    if value.reference.credential_id() != id {
        return Err(conflict());
    }
    Ok(Some(value))
}

/// The writer persists exactly encode(&record.mutation). Execution mutations
/// are constructed only by the domain's admitted Operation-input codec, not a
/// standalone serde decoder. Recover that same registered mutation and require
/// the persisted representation to match; never grant authority to row JSON.
pub(super) fn mutation_from_journal(
    encoded: &str,
    mutations: &[SecretMutationV1],
    credential: &str,
) -> PortResult<SecretMutationV1> {
    let mut registered = mutations
        .iter()
        .filter(|m| m.credential().credential_id() == credential);
    let mutation = registered.next().ok_or_else(conflict)?;
    if registered.next().is_some() || encode(mutation)? != encoded {
        return Err(conflict());
    }
    validate_mutation(mutation)?;
    Ok(mutation.clone())
}
pub(super) async fn reject_unowned_material<C: GenericClient + Sync>(
    db: &C,
    schema: &str,
    workspace: &str,
    id: &str,
) -> PortResult<()> {
    let exists:bool=db.query_one(&format!("SELECT EXISTS(SELECT 1 FROM \"{schema}\".gateway_protected_materials WHERE workspace_id=$1 AND kind='provider' AND material_id=$2)"),&[&workspace,&id]).await.map_err(database)?.try_get(0).map_err(database)?;
    if exists {
        return Err(conflict());
    }
    Ok(())
}
pub(super) async fn read_material<C: GenericClient + Sync>(
    db: &C,
    schema: &str,
    workspace: &str,
    reference: &CredentialRefV1,
    key: &SnapshotProtectionKey,
) -> PortResult<ProtectedSecret> {
    let row=db.query_opt(&format!("SELECT reference_json,fingerprint,nonce,ciphertext,valid_until_ms,revoked FROM \"{schema}\".gateway_protected_materials WHERE workspace_id=$1 AND kind='provider' AND material_id=$2 AND generation=$3::text::numeric"),&[&workspace,&reference.credential_id(),&reference.generation().to_string()]).await.map_err(database)?.ok_or_else(missing)?;
    let encoded = row.try_get::<_, String>(0).map_err(database)?;
    let fingerprint = CanonicalDigest::parse(row.try_get::<_, String>(1).map_err(database)?)
        .map_err(|_| invalid())?;
    if encoded != encode(reference)?
        || row
            .try_get::<_, Option<i64>>(4)
            .map_err(database)?
            .is_some()
        || row.try_get::<_, bool>(5).map_err(database)?
    {
        return Err(conflict());
    }
    let aad = crate::snapshot::material_aad(
        workspace,
        reference.credential_id(),
        reference.generation(),
        "provider",
        &encoded,
        fingerprint.as_str(),
        None,
    )?;
    let value = key.open(
        &aad,
        &row.try_get::<_, Vec<u8>>(2).map_err(database)?,
        &row.try_get::<_, Vec<u8>>(3).map_err(database)?,
    )?;
    if key.fingerprint(&value)? != fingerprint {
        return Err(conflict());
    }
    Ok(value)
}
pub(super) async fn owned_after<C: GenericClient + Sync>(
    db: &C,
    schema: &str,
    record: &Record,
) -> PortResult<bool> {
    Ok(read_head(
        db,
        schema,
        &record.workspace,
        record.reference.credential_id(),
    )
    .await?
    .is_some_and(|h| {
        h.active
            && h.generation == record.reference.generation()
            && h.reference == record.reference
            && h.owner == record.operation.as_str()
    }))
}
pub(super) fn effect_identity(effect: &OwnedEffectV1) -> PortResult<(OperationId, String)> {
    let meta = &effect.compensation;
    if effect.kind != OwnedEffectKind::Secret
        || meta["schema"] != "hiroute.management-provider-secret-effect/v1"
    {
        return Err(invalid());
    }
    let id = meta["credential_id"]
        .as_str()
        .ok_or_else(invalid)?
        .to_owned();
    let operation = OperationId::parse(meta["operation_id"].as_str().ok_or_else(invalid)?)
        .map_err(|_| invalid())?;
    if effect.effect_id != format!("secret:{id}") || effect.target != id {
        return Err(invalid());
    }
    Ok((operation, id))
}
