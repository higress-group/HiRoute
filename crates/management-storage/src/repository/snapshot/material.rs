use super::*;
use hiroute_domain::{CanonicalDigest, CredentialRefV1, ProtectedSecret};

impl PgGatewaySnapshots {
    pub fn credential_material(
        &self,
        reference: &CredentialRefV1,
    ) -> PortResult<ProtectedCredentialMaterial> {
        let schema = self.repository.schema().to_owned();
        let workspace = self.workspace().to_string();
        let reference = reference.clone();
        let key = self.protection.clone();
        self.repository.run(move|pool|async move{
            let client=pool.get().await.map_err(|_|unavailable("snapshot.pg.acquire"))?;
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
            let client=pool.get().await.map_err(|_|unavailable("snapshot.pg.acquire"))?;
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
            let client=pool.get().await.map_err(|_|unavailable("snapshot.pg.acquire"))?;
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
            let mut client=pool.get().await.map_err(|_|unavailable("snapshot.pg.acquire"))?;let tx=client.transaction().await.map_err(database)?;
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
            let mut client=pool.get().await.map_err(|_|unavailable("snapshot.pg.acquire"))?;let tx=client.transaction().await.map_err(database)?;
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

#[cfg(feature = "offline-import")]
pub(crate) async fn read_agent_grant_in(
    tx: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    workspace: &str,
    key: &SnapshotProtectionKey,
    reference: &hiroute_domain::AgentAccessGrantRefV1,
) -> PortResult<hiroute_domain::AgentAccessGrantMaterial> {
    reference
        .validate()
        .map_err(|_| invalid("snapshot.grant.reference"))?;
    if reference.owner_scope() != workspace {
        return Err(invalid("snapshot.grant.scope"));
    }
    let row=tx.query_one(&format!("SELECT reference_json,fingerprint,nonce,ciphertext,valid_until_ms,revoked FROM \"{schema}\".gateway_protected_materials WHERE workspace_id=$1 AND kind='agent-grant' AND material_id=$2 AND generation=$3::text::numeric"),&[&workspace,&reference.grant_id(),&reference.generation().to_string()]).await.map_err(database)?;
    let stored: String = field(&row, 0)?;
    let fingerprint: String = field(&row, 1)?;
    if field::<bool>(&row, 5)?
        || field::<Option<i64>>(&row, 4)?.is_some()
        || stored != encode(reference)?
        || fingerprint != reference.material_sha256().as_str()
    {
        return Err(conflict("snapshot.grant.material_identity"));
    }
    let raw = key.open(
        &state::material_aad(
            workspace,
            reference.grant_id(),
            reference.generation(),
            "agent-grant",
            &stored,
            &fingerprint,
            None,
        )?,
        &field::<Vec<u8>>(&row, 2)?,
        &field::<Vec<u8>>(&row, 3)?,
    )?;
    if CanonicalDigest::of_bytes(raw.expose()).as_str() != fingerprint {
        return Err(corrupt("snapshot.grant.material_digest"));
    }
    hiroute_domain::AgentAccessGrantMaterial::from_authenticated_storage(raw.expose().to_vec())
        .map_err(|_| corrupt("snapshot.grant.material"))
}

impl PgGatewaySnapshots {
    /// Resolve a request-pinned configured credential, preserving a verified
    /// imported source fingerprint while authenticating target material under
    /// the destination key. This grants no broader scope or lease lifetime.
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
            let mut db=pool.get().await.map_err(|_|unavailable("snapshot.pg.acquire"))?;
            let tx=db.build_transaction().isolation_level(tokio_postgres::IsolationLevel::RepeatableRead).read_only(true).start().await.map_err(database)?;
            let row=tx.query_one(&format!("SELECT reference_json,fingerprint,nonce,ciphertext,valid_until_ms,revoked FROM \"{schema}\".gateway_protected_materials WHERE workspace_id=$1 AND kind='provider' AND material_id=$2 AND generation=$3::text::numeric"),&[&workspace,&reference.credential_id(),&reference.generation().to_string()]).await.map_err(database)?;
            let material=decode_credential(&row,&workspace,&key)?;
            if material.reference!=reference{return Err(conflict("snapshot.credential.scope"))}
            if material.fingerprint!=configured {
                let exists:bool=tx.query_one("SELECT to_regclass($1) IS NOT NULL",&[&format!("{schema}.offline_import_credential_binding")]).await.map_err(database)?.get(0);
                if !exists{return Err(unavailable("snapshot.credential.configured_fingerprint"))}
                let state=state::read(&tx,&schema,&workspace,&key).await?.ok_or_else(||unavailable("snapshot.credential.workspace"))?;
                let binding=tx.query_opt(&format!("SELECT b.control_epoch,b.reference_json,b.source_fingerprint,b.target_fingerprint FROM \"{schema}\".offline_import_credential_binding b JOIN \"{schema}\".offline_import_job j ON j.source_id=b.source_id AND j.state='ready' WHERE b.workspace_id=$1 AND b.credential_id=$2 AND b.generation=$3::text::numeric"),&[&workspace,&reference.credential_id(),&reference.generation().to_string()]).await.map_err(database)?.ok_or_else(||unavailable("snapshot.credential.import_binding"))?;
                let origin:String=field(&binding,0)?;
                // An authorized T18 restore preserves material and frozen source
                // identities while creating a descendant serving epoch. Only
                // the existing recovery lineage can carry this binding forward.
                let lineage:bool=tx.query_one(&format!("WITH RECURSIVE lineage AS (SELECT control_epoch,previous_control_epoch,recovery_id FROM \"{schema}\".gateway_control_epochs WHERE workspace_id=$1 AND control_epoch=$2 AND recovery_ready UNION SELECT e.control_epoch,e.previous_control_epoch,e.recovery_id FROM \"{schema}\".gateway_control_epochs e JOIN lineage child ON e.control_epoch=child.previous_control_epoch WHERE e.workspace_id=$1 AND child.recovery_id IS NOT NULL) SELECT EXISTS(SELECT 1 FROM lineage WHERE control_epoch=$3)"),&[&workspace,&state.epoch,&origin]).await.map_err(database)?.get(0);
                if !lineage||field::<String>(&binding,1)?!=encode(&reference)?||field::<String>(&binding,2)?!=configured.as_str()||field::<String>(&binding,3)?!=material.fingerprint.as_str(){return Err(conflict("snapshot.credential.import_binding"))}
            }
            tx.commit().await.map_err(database)?;Ok(material)
        })
    }
}
