//! Immutable generations and current-head CAS share the admitted workspace transaction.
use super::*;
use deadpool_postgres::{GenericClient, Transaction};

pub(super) async fn lock_workspace(
    db: &Transaction<'_>,
    schema: &str,
    workspace: &str,
) -> PortResult<()> {
    // Use the same row mutex as journal admission, including idempotent replay
    // paths that only need Phase::Observe and would otherwise skip that lock.
    if db.query_opt(&format!("SELECT 1 FROM \"{schema}\".workspace_revision_heads WHERE workspace_id=$1 FOR UPDATE"), &[&workspace]).await.map_err(database)?.is_none() { return Err(conflict()); }
    Ok(())
}

pub(super) async fn before<C: GenericClient + Sync>(
    db: &C,
    schema: &str,
    workspace: &str,
    next: &CredentialRefV1,
    previous: Option<&ComputeManagedCredentialV2>,
    key: &SnapshotProtectionKey,
) -> PortResult<Option<ProtectedSecret>> {
    // Compensation must authenticate usable prior plaintext even for Upsert.
    before_mutation(
        db,
        schema,
        workspace,
        next,
        previous,
        SecretMutationKind::Rebind,
        key,
    )
    .await
}

pub(super) async fn before_mutation<C: GenericClient + Sync>(
    db: &C,
    schema: &str,
    workspace: &str,
    next: &CredentialRefV1,
    previous: Option<&ComputeManagedCredentialV2>,
    mutation_kind: SecretMutationKind,
    key: &SnapshotProtectionKey,
) -> PortResult<Option<ProtectedSecret>> {
    let head = read_head(db, schema, workspace, next.credential_id()).await?;
    let Some(previous) = previous else {
        if head.is_some() {
            return Err(conflict());
        }
        reject_unowned_material(db, schema, workspace, next.credential_id()).await?;
        return Ok(None);
    };
    let head = head.ok_or_else(conflict)?;
    if !head.active || head.reference != previous.credential {
        return Err(conflict());
    }
    let exists: bool = db.query_one(&format!("SELECT EXISTS(SELECT 1 FROM \"{schema}\".gateway_protected_materials WHERE workspace_id=$1 AND kind='provider' AND material_id=$2 AND generation>=$3::text::numeric)"), &[&workspace, &next.credential_id(), &next.generation().to_string()]).await.map_err(database)?.try_get(0).map_err(database)?;
    if exists {
        return Err(conflict());
    }
    match read_previous(db, schema, workspace, previous, key).await {
        Ok(value) => Ok(Some(value)),
        Err(error)
            if mutation_kind == SecretMutationKind::Upsert
                && error.code == PortErrorCode::Conflict =>
        {
            let row = db.query_opt(&format!("SELECT reference_json,fingerprint,valid_until_ms,revoked FROM \"{schema}\".gateway_protected_materials WHERE workspace_id=$1 AND kind='provider' AND material_id=$2 AND generation=$3::text::numeric"), &[&workspace, &previous.credential.credential_id(), &previous.credential.generation().to_string()]).await.map_err(database)?;
            let Some(row) = row else {
                return Err(error);
            };
            if !row.try_get::<_, bool>(3).map_err(database)? {
                return Err(error);
            }
            validate_revoked_replacement(
                previous,
                &row.try_get::<_, String>(0).map_err(database)?,
                &row.try_get::<_, String>(1).map_err(database)?,
                row.try_get::<_, Option<i64>>(2).map_err(database)?,
            )?;
            // Replacement supplies new bytes. A revoked generation remains an
            // ownership witness, but must never provide plaintext for reuse.
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn validate_revoked_replacement(
    previous: &ComputeManagedCredentialV2,
    reference_json: &str,
    fingerprint: &str,
    valid_until_ms: Option<i64>,
) -> PortResult<()> {
    if reference_json != encode(&previous.credential)?
        || fingerprint != previous.fingerprint.as_str()
        || valid_until_ms.is_some()
    {
        return Err(conflict());
    }
    Ok(())
}

pub(super) async fn read_previous<C: GenericClient + Sync>(
    db: &C,
    schema: &str,
    workspace: &str,
    previous: &ComputeManagedCredentialV2,
    key: &SnapshotProtectionKey,
) -> PortResult<ProtectedSecret> {
    let value = read_material(db, schema, workspace, &previous.credential, key).await?;
    if key.fingerprint(&value)? != previous.fingerprint {
        return Err(conflict());
    }
    Ok(value)
}

pub(super) fn seal(
    workspace: &str,
    reference: &CredentialRefV1,
    fingerprint: &CanonicalDigest,
    value: &ProtectedSecret,
    key: &SnapshotProtectionKey,
) -> PortResult<(Vec<u8>, Vec<u8>)> {
    if key.fingerprint(value)? != *fingerprint {
        return Err(conflict());
    }
    let aad = crate::snapshot::material_aad(
        workspace,
        reference.credential_id(),
        reference.generation(),
        "provider",
        &encode(reference)?,
        fingerprint.as_str(),
        None,
    )?;
    key.seal(&aad, value.expose())
}

pub(super) async fn insert(
    db: &Transaction<'_>,
    schema: &str,
    workspace: &str,
    reference: &CredentialRefV1,
    fingerprint: &CanonicalDigest,
    nonce: &[u8],
    ciphertext: &[u8],
) -> PortResult<()> {
    db.execute(&format!("INSERT INTO \"{schema}\".gateway_protected_materials(workspace_id,material_id,generation,kind,reference_json,fingerprint,nonce,ciphertext) VALUES($1,$2,$3::text::numeric,'provider',$4,$5,$6,$7)"), &[&workspace,&reference.credential_id(),&reference.generation().to_string(),&encode(reference)?,&fingerprint.as_str(),&nonce,&ciphertext]).await.map_err(database)?;
    Ok(())
}

pub(super) async fn revoke(db: &Transaction<'_>, schema: &str, record: &Record) -> PortResult<()> {
    let changed = db.execute(&format!("UPDATE \"{schema}\".gateway_protected_materials SET revoked=true WHERE workspace_id=$1 AND kind='provider' AND material_id=$2 AND generation=$3::text::numeric AND reference_json=$4 AND fingerprint=$5 AND NOT revoked"), &[&record.workspace,&record.reference.credential_id(),&record.reference.generation().to_string(),&encode(&record.reference)?,&record.fingerprint.as_str()]).await.map_err(database)?;
    if changed != 1 {
        return Err(conflict());
    }
    Ok(())
}

pub(super) async fn replace_head(
    db: &Transaction<'_>,
    schema: &str,
    record: &Record,
    before: &CredentialRefV1,
    after: &CredentialRefV1,
    active: bool,
) -> PortResult<()> {
    let changed = db.execute(&format!("UPDATE \"{schema}\".provider_secret_heads SET generation=$3::text::numeric,reference_json=$4,active=$5,owner_operation_id=$6 WHERE workspace_id=$1 AND credential_id=$2 AND generation=$7::text::numeric AND reference_json=$8 AND active"), &[&record.workspace,&after.credential_id(),&after.generation().to_string(),&encode(after)?,&active,&record.operation.as_str(),&before.generation().to_string(),&encode(before)?]).await.map_err(database)?;
    if changed != 1 {
        return Err(conflict());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revoked_replacement_requires_the_admitted_previous_metadata() {
        let reference = |generation| {
            CredentialRefV1::new(
                "key/p0",
                "source/source/p0",
                "hirouted",
                "provider-auth",
                ["destination/provider".into()],
                generation,
            )
            .unwrap()
        };
        let previous = ComputeManagedCredentialV2 {
            key_id: "key/p0".into(),
            credential: reference(1),
            fingerprint: CanonicalDigest::of_bytes(b"original"),
            ordinal: 0,
            enabled: true,
        };
        let encoded = encode(&previous.credential).unwrap();
        let fingerprint = previous.fingerprint.as_str();
        assert!(validate_revoked_replacement(&previous, &encoded, fingerprint, None).is_ok());
        for (reference, digest, expiry) in [
            (encode(&reference(2)).unwrap(), fingerprint, None),
            (encoded.clone(), "sha256:other", None),
            (encoded.clone(), fingerprint, Some(0)),
        ] {
            assert_eq!(
                validate_revoked_replacement(&previous, &reference, digest, expiry)
                    .unwrap_err()
                    .code,
                PortErrorCode::Conflict,
            );
        }
    }
}
