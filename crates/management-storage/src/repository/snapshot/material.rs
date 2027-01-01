use super::*;
use hiroute_domain::{CanonicalDigest, CredentialRefV1, ProtectedSecret};

impl PgGatewaySnapshots {
    /// The same explicit root derives source fingerprints and protects their exact
    /// immutable generations. Input owners use this before committing metadata.
    pub fn credential_fingerprint(&self, secret: &ProtectedSecret) -> PortResult<CanonicalDigest> {
        self.protection.fingerprint(secret)
    }

    pub fn credential_material(
        &self,
        reference: &CredentialRefV1,
    ) -> PortResult<ProtectedCredentialMaterial> {
        let schema = self.repository.schema().to_owned();
        let workspace = self.workspace().to_string();
        let reference = reference.clone();
        let key = self.protection.clone();
        self.repository.run(move|pool|async move{
            let client=pool.get().await.map_err(acquire_error)?;
            let row=client.query_opt(&format!("SELECT reference_json,fingerprint,nonce,ciphertext,valid_until_ms,revoked FROM \"{schema}\".gateway_protected_materials WHERE workspace_id=$1 AND kind='provider' AND material_id=$2 AND generation=$3::text::numeric"),&[&workspace,&reference.credential_id(),&reference.generation().to_string()]).await.map_err(database)?.ok_or_else(||unavailable("snapshot.credential.missing"))?;
            let value=decode_credential(&row,&workspace,&key)?;
            if value.reference!=reference{return Err(conflict("snapshot.credential.scope"));} Ok(value)
        })
    }

    /// Historical header references carry an opaque ID; choose its one current
    /// generation at publication time, then freeze that generation in the bundle.
    pub fn header_material(&self, id: &str) -> PortResult<ProtectedCredentialMaterial> {
        let schema = self.repository.schema().to_owned();
        let workspace = self.workspace().to_string();
        let id = id.to_owned();
        let key = self.protection.clone();
        self.repository.run(move|pool|async move{
            let client=pool.get().await.map_err(acquire_error)?;
            let row=client.query_opt(&format!("SELECT reference_json,fingerprint,nonce,ciphertext,valid_until_ms,revoked FROM \"{schema}\".gateway_protected_materials WHERE workspace_id=$1 AND kind='provider' AND material_id=$2 ORDER BY generation DESC LIMIT 1"),&[&workspace,&id]).await.map_err(database)?.ok_or_else(||unavailable("snapshot.header.missing"))?;
            let value=decode_credential(&row,&workspace,&key)?;
            if value.reference.credential_id()!=id || value.reference.owner_scope()!=workspace || value.reference.subject()!="hirouted" || value.reference.purpose()!="http-header" || !value.reference.allowed_destinations().is_empty(){return Err(invalid("snapshot.header.scope"));} Ok(value)
        })
    }

    pub fn hmac_material(&self, epoch: u64) -> PortResult<ProtectedSecret> {
        let schema = self.repository.schema().to_owned();
        let workspace = self.workspace().to_string();
        let key = self.protection.clone();
        self.repository.run(move|pool|async move{
            let client=pool.get().await.map_err(acquire_error)?;
            let row=client.query_opt(&format!("SELECT reference_json,fingerprint,nonce,ciphertext,valid_until_ms,revoked FROM \"{schema}\".gateway_protected_materials WHERE workspace_id=$1 AND kind='hmac' AND material_id='workspace-hmac' AND generation=$2::text::numeric"),&[&workspace,&epoch.to_string()]).await.map_err(database)?.ok_or_else(||unavailable("snapshot.hmac.missing"))?;
            let reference:String=field(&row,0)?;let fingerprint:String=field(&row,1)?;
            if reference!=encode(&("workspace-hmac",epoch))? || field::<bool>(&row,5)?{return Err(corrupt("snapshot.hmac.identity"));}
            let expiry=field::<Option<i64>>(&row,4)?.map(unsigned).transpose()?;
            let bytes=key.open(&state::material_aad(&workspace,"workspace-hmac",epoch,"hmac",&reference,&fingerprint,expiry)?,&field::<Vec<u8>>(&row,2)?,&field::<Vec<u8>>(&row,3)?)?;
            if bytes.expose().len()!=32 || bytes.expose().iter().all(|b|*b==0) || CanonicalDigest::of_bytes(bytes.expose()).as_str()!=fingerprint {return Err(corrupt("snapshot.hmac.integrity"));} Ok(bytes)
        })
    }
    /// This trusted management input stores no execution authority by itself.
    /// Publication must still match the exact configured source/reference/destination.
    pub fn put_credential(
        &self,
        reference: &CredentialRefV1,
        secret: &ProtectedSecret,
        expected_current_generation: Option<u64>,
        valid_until_ms: Option<u64>,
    ) -> PortResult<()> {
        if reference.generation() == 0 || self.protection.fingerprint(secret).is_err() {
            return Err(invalid("snapshot.credential.input"));
        }
        let schema = self.repository.schema().to_owned();
        let workspace = self.workspace().to_string();
        let key = self.protection.clone();
        let reference = reference.clone();
        let fingerprint = key.fingerprint(secret)?;
        let reference_json = encode(&reference)?;
        let aad = state::material_aad(
            &workspace,
            reference.credential_id(),
            reference.generation(),
            "provider",
            &reference_json,
            fingerprint.as_str(),
            valid_until_ms,
        )?;
        let (nonce, ciphertext) = key.seal(&aad, secret.expose())?;
        self.repository.run(move|pool|async move{
            let mut client=pool.get().await.map_err(acquire_error)?;let tx=client.transaction().await.map_err(database)?;
            super::super::records::lock_workspace(&tx,&schema,&workspace).await?;
            state::read(&tx,&schema,&workspace,&key).await?.ok_or_else(||unavailable("snapshot.workspace.uninitialized"))?;
            let existing=tx.query_opt(&format!("SELECT reference_json,fingerprint,valid_until_ms,revoked,nonce,ciphertext FROM \"{schema}\".gateway_protected_materials WHERE workspace_id=$1 AND kind='provider' AND material_id=$2 AND generation=$3::text::numeric"),&[&workspace,&reference.credential_id(),&reference.generation().to_string()]).await.map_err(database)?;
            if let Some(row)=existing{
                if field::<String>(&row,0)?!=reference_json || field::<String>(&row,1)?!=fingerprint.as_str() || field::<Option<i64>>(&row,2)?.map(unsigned).transpose()?!=valid_until_ms || field::<bool>(&row,3)?{return Err(conflict("snapshot.credential.generation_identity"));}
                let old=key.open(&aad,&field::<Vec<u8>>(&row,4)?,&field::<Vec<u8>>(&row,5)?)?;if key.fingerprint(&old)?!=fingerprint{return Err(corrupt("snapshot.credential.integrity"));} tx.commit().await.map_err(database)?;return Ok(());
            }
            let current=tx.query_one(&format!("SELECT max(generation)::text FROM \"{schema}\".gateway_protected_materials WHERE workspace_id=$1 AND material_id=$2 AND kind='provider'"),&[&workspace,&reference.credential_id()]).await.map_err(database)?;
            let current=field::<Option<String>>(&current,0)?.map(number).transpose()?;
            if current!=expected_current_generation || current.is_some_and(|value|value.checked_add(1)!=Some(reference.generation())){return Err(conflict("snapshot.credential.generation_cas"));}
            tx.execute(&format!("INSERT INTO \"{schema}\".gateway_protected_materials(workspace_id,material_id,generation,kind,reference_json,fingerprint,nonce,ciphertext,valid_until_ms) VALUES($1,$2,$3::text::numeric,'provider',$4,$5,$6,$7,$8)"),&[&workspace,&reference.credential_id(),&reference.generation().to_string(),&reference_json,&fingerprint.as_str(),&nonce,&ciphertext,&valid_until_ms.map(revision).transpose()?]).await.map_err(database)?;
            tx.execute(&format!("UPDATE \"{schema}\".gateway_sync_workspaces SET material_revision=material_revision+1 WHERE workspace_id=$1"),&[&workspace]).await.map_err(database)?;
            tx.commit().await.map_err(database)
        })
    }

    pub fn revoke_credential(&self, key_id: &str, generation: u64) -> PortResult<()> {
        let schema = self.repository.schema().to_owned();
        let workspace = self.workspace().to_string();
        let key_id = key_id.to_owned();
        self.repository.run(move|pool|async move{
            let mut client=pool.get().await.map_err(acquire_error)?;let tx=client.transaction().await.map_err(database)?;
            super::super::records::lock_workspace(&tx,&schema,&workspace).await?;
            let changed=tx.execute(&format!("UPDATE \"{schema}\".gateway_protected_materials SET revoked=true WHERE workspace_id=$1 AND material_id=$2 AND generation=$3::text::numeric AND kind='provider' AND NOT revoked"),&[&workspace,&key_id,&generation.to_string()]).await.map_err(database)?;
            if changed>0{tx.execute(&format!("UPDATE \"{schema}\".gateway_sync_workspaces SET material_revision=material_revision+1 WHERE workspace_id=$1"),&[&workspace]).await.map_err(database)?;}
            tx.commit().await.map_err(database)
        })
    }
}

fn decode_credential(
    row: &tokio_postgres::Row,
    workspace: &str,
    key: &SnapshotProtectionKey,
) -> PortResult<ProtectedCredentialMaterial> {
    if field::<bool>(row, 5)? {
        return Err(unavailable("snapshot.credential.revoked"));
    }
    let reference_json: String = field(row, 0)?;
    let reference: CredentialRefV1 = decode(&reference_json)?;
    let fingerprint: CanonicalDigest = digest(&field::<String>(row, 1)?)?;
    let valid_until_ms = field::<Option<i64>>(row, 4)?.map(unsigned).transpose()?;
    let secret = key.open(
        &state::material_aad(
            workspace,
            reference.credential_id(),
            reference.generation(),
            "provider",
            &reference_json,
            fingerprint.as_str(),
            valid_until_ms,
        )?,
        &field::<Vec<u8>>(row, 2)?,
        &field::<Vec<u8>>(row, 3)?,
    )?;
    if key.fingerprint(&secret)? != fingerprint {
        return Err(corrupt("snapshot.credential.fingerprint"));
    }
    Ok(ProtectedCredentialMaterial {
        reference,
        fingerprint,
        valid_until_ms,
        secret,
    })
}

pub struct ProtectedCredentialMaterial {
    pub reference: CredentialRefV1,
    pub fingerprint: CanonicalDigest,
    pub valid_until_ms: Option<u64>,
    pub secret: ProtectedSecret,
}

impl PgGatewaySnapshots {
    /// Resolve a request-pinned configured credential with its exact fingerprint.
    pub fn configured_credential_material(
        &self,
        reference: &CredentialRefV1,
        configured: &CanonicalDigest,
    ) -> PortResult<ProtectedCredentialMaterial> {
        let schema = self.repository.schema().to_owned();
        let workspace = self.workspace().to_string();
        let reference = reference.clone();
        let configured = configured.clone();
        let key = self.protection.clone();
        self.repository.run(move|pool|async move{
            let mut db=pool.get().await.map_err(acquire_error)?;
            let tx=db.build_transaction().isolation_level(tokio_postgres::IsolationLevel::RepeatableRead).read_only(true).start().await.map_err(database)?;
            let row=tx.query_one(&format!("SELECT reference_json,fingerprint,nonce,ciphertext,valid_until_ms,revoked FROM \"{schema}\".gateway_protected_materials WHERE workspace_id=$1 AND kind='provider' AND material_id=$2 AND generation=$3::text::numeric"),&[&workspace,&reference.credential_id(),&reference.generation().to_string()]).await.map_err(database)?;
            let material=decode_credential(&row,&workspace,&key)?;
            if material.reference!=reference{return Err(conflict("snapshot.credential.scope"))}
            if material.fingerprint!=configured {
                return Err(unavailable("snapshot.credential.configured_fingerprint"));
            }
            tx.commit().await.map_err(database)?;Ok(material)
        })
    }
}
