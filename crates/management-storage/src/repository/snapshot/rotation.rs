//! Management-issued HMAC epochs. A process restart never rotates workspace identity.
use super::*;
use hiroute_domain::{CanonicalDigest, ProtectedSecret};

impl PgGatewaySnapshots {
    /// The same explicit root derives source fingerprints and protects their exact
    /// immutable generations. Input owners use this before committing metadata.
    pub fn credential_fingerprint(&self, secret: &ProtectedSecret) -> PortResult<CanonicalDigest> {
        self.protection.fingerprint(secret)
    }

    /// Trusted policy chooses the previous-read window. Two writers use an epoch
    /// CAS; unexpired prior generations cannot be silently displaced by a third.
    pub fn rotate_hmac(
        &self,
        expected_epoch: u64,
        now_ms: u64,
        previous_read_until_ms: u64,
    ) -> PortResult<u64> {
        if previous_read_until_ms <= now_ms {
            return Err(invalid("snapshot.hmac.rotation_window"));
        }
        let next = expected_epoch
            .checked_add(1)
            .ok_or_else(|| invalid("snapshot.hmac.epoch_overflow"))?;
        let schema = self.repository.schema().to_owned();
        let workspace = self.workspace().to_string();
        let key = self.protection.clone();
        self.repository.run(move|pool|async move{
            let mut client=pool.get().await.map_err(|_|unavailable("snapshot.pg.acquire"))?;let tx=client.transaction().await.map_err(database)?;
            super::super::records::lock_workspace(&tx,&schema,&workspace).await?;
            let state=state::read(&tx,&schema,&workspace,&key).await?.ok_or_else(||unavailable("snapshot.workspace.uninitialized"))?;
            if state.key_epoch!=expected_epoch{return Err(conflict("snapshot.hmac.epoch_cas"));}
            if state.previous_read_until.is_some_and(|until|until>now_ms){return Err(conflict("snapshot.hmac.previous_window_active"));}
            let mut material=zeroize::Zeroizing::new([0;32]);getrandom::fill(material.as_mut()).map_err(|_|unavailable("snapshot.hmac.entropy"))?;
            if material.iter().all(|byte|*byte==0){return Err(unavailable("snapshot.hmac.entropy"));}
            let reference=encode(&("workspace-hmac",next))?;let fingerprint=CanonicalDigest::of_bytes(material.as_ref());
            let aad=state::material_aad(&workspace,"workspace-hmac",next,"hmac",&reference,fingerprint.as_str(),None)?;let (nonce,ciphertext)=key.seal(&aad,material.as_ref())?;
            tx.execute(&format!("INSERT INTO \"{schema}\".gateway_protected_materials(workspace_id,material_id,generation,kind,reference_json,fingerprint,nonce,ciphertext) VALUES($1,'workspace-hmac',$2::text::numeric,'hmac',$3,$4,$5,$6)"),&[&workspace,&next.to_string(),&reference,&fingerprint.as_str(),&nonce,&ciphertext]).await.map_err(database)?;
            tx.execute(&format!("UPDATE \"{schema}\".gateway_sync_workspaces SET previous_key_epoch=current_key_epoch,previous_read_until_ms=$2,current_key_epoch=$3::text::numeric,material_revision=material_revision+1 WHERE workspace_id=$1"),&[&workspace,&revision(previous_read_until_ms)?,&next.to_string()]).await.map_err(database)?;
            tx.commit().await.map_err(database)?;Ok(next)
        })
    }
}
