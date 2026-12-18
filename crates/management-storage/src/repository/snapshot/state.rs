use super::*;
use deadpool_postgres::GenericClient;
use hiroute_domain::CanonicalDigest;

pub(super) struct State {
    pub epoch: String,
    pub material_revision: u64,
    pub content_capture_enabled: bool,
    pub upstream_capture_enabled: bool,
    pub upstream_capture_limits: hiroute_control_protocol::upstream_capture::UpstreamCaptureLimits,
    pub active: Option<u64>,
    pub key_epoch: u64,
    pub previous_key_epoch: Option<u64>,
    pub previous_read_until: Option<u64>,
    pub deletion_head: u64,
    pub deletion_floor: u64,
}

pub(super) async fn read<C: GenericClient + Sync>(
    db: &C,
    schema: &str,
    workspace: &str,
    key: &SnapshotProtectionKey,
) -> PortResult<Option<State>> {
    super::schema::require(db, schema)
        .await
        .map_err(|_| unavailable("snapshot.pg.schema"))?;
    let row=db.query_opt(&format!("SELECT control_epoch,protection_key_id,material_revision,active_bundle_revision::text,current_key_epoch::text,previous_key_epoch::text,previous_read_until_ms,deletion_head::text,deletion_floor::text,COALESCE(content_capture_epoch = control_epoch, false),COALESCE(upstream_capture_epoch = control_epoch, false),upstream_capture_request_kib,upstream_capture_response_kib FROM \"{schema}\".gateway_sync_workspaces WHERE workspace_id=$1"),&[&workspace]).await.map_err(database)?;
    row.map(|row| {
        if field::<String>(&row, 1)? != key.identity().as_str() {
            return Err(error(
                hiroute_domain::PortErrorCode::Crypto,
                "snapshot.protection_key",
            ));
        }
        Ok(State {
            epoch: field(&row, 0)?,
            material_revision: unsigned(field(&row, 2)?)?,
            active: field::<Option<String>>(&row, 3)?.map(number).transpose()?,
            key_epoch: number(field(&row, 4)?)?,
            previous_key_epoch: field::<Option<String>>(&row, 5)?.map(number).transpose()?,
            previous_read_until: field::<Option<i64>>(&row, 6)?.map(unsigned).transpose()?,
            deletion_head: number(field(&row, 7)?)?,
            deletion_floor: number(field(&row, 8)?)?,
            content_capture_enabled: field(&row, 9)?,
            upstream_capture_enabled: field(&row, 10)?,
            upstream_capture_limits: super::super::upstream_capture::limits(&row, 11, 12)?,
        })
    })
    .transpose()
}

pub(crate) fn material_aad(
    workspace: &str,
    id: &str,
    generation: u64,
    kind: &str,
    reference: &str,
    fingerprint: &str,
    valid_until: Option<u64>,
) -> PortResult<Vec<u8>> {
    aad(&(
        "hiroute.management-protected-material/v1",
        workspace,
        id,
        generation,
        kind,
        reference,
        fingerprint,
        valid_until,
    ))
}

impl PgGatewaySnapshots {
    /// The first committed workspace epoch/HMAC survives all process restarts.
    pub fn initialize_workspace(&self) -> PortResult<String> {
        let repo = &self.repository;
        let schema = repo.schema().to_owned();
        let workspace = repo.workspace().to_string();
        let key = self.protection.clone();
        repo.run(move|pool|async move{
            let mut client=pool.get().await.map_err(|_|unavailable("snapshot.pg.acquire"))?;
            let tx=client.transaction().await.map_err(database)?;
            super::super::records::lock_workspace(&tx,&schema,&workspace).await?;
            if let Some(state)=read(&tx,&schema,&workspace,&key).await?{tx.commit().await.map_err(database)?;return Ok(state.epoch);}
            let mut entropy=[0;16];getrandom::fill(&mut entropy).map_err(|_|unavailable("snapshot.epoch.entropy"))?;
            let epoch=entropy.iter().map(|b|format!("{b:02x}")).collect::<String>();
            let mut material=zeroize::Zeroizing::new([0;32]);getrandom::fill(material.as_mut()).map_err(|_|unavailable("snapshot.hmac.entropy"))?;
            if material.iter().all(|b|*b==0){return Err(unavailable("snapshot.hmac.entropy"));}
            tx.execute(&format!("INSERT INTO \"{schema}\".gateway_control_epochs(workspace_id,control_epoch,recovery_ready) VALUES($1,$2,true)"),&[&workspace,&epoch]).await.map_err(database)?;
            tx.execute(&format!("INSERT INTO \"{schema}\".gateway_sync_workspaces(workspace_id,control_epoch,protection_key_id) VALUES($1,$2,$3)"),&[&workspace,&epoch,&key.identity().as_str()]).await.map_err(database)?;
            let reference=encode(&("workspace-hmac",1_u64))?;
            let fingerprint=CanonicalDigest::of_bytes(material.as_ref());
            let aad=material_aad(&workspace,"workspace-hmac",1,"hmac",&reference,fingerprint.as_str(),None)?;
            let (nonce,ciphertext)=key.seal(&aad,material.as_ref())?;
            tx.execute(&format!("INSERT INTO \"{schema}\".gateway_protected_materials(workspace_id,material_id,generation,kind,reference_json,fingerprint,nonce,ciphertext) VALUES($1,'workspace-hmac',1,'hmac',$2,$3,$4,$5)"),&[&workspace,&reference,&fingerprint.as_str(),&nonce,&ciphertext]).await.map_err(database)?;
            tx.commit().await.map_err(database)?;Ok(epoch)
        })
    }
}
