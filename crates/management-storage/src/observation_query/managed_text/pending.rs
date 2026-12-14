//! Resume only the original unpublished chunk intent. Missing or partial source
//! bytes are not a completed write; the original payload may be replayed later.
use super::*;
impl PgObservationStore {
    /// Complete an imported write only when the retained file's full bytes prove
    /// the original digest and size. False means the producer must replay its
    /// original payload; the journal remains unpublished and finish stays closed.
    pub fn managed_text_recover_pending_chunk(
        &self,
        scope: &ManagedTextScope,
        reference: &ManagedTextRef,
        ordinal: u64,
        now_ms: i64,
    ) -> Result<bool> {
        let ordinal = signed(ordinal)?;
        let key = scope_key(scope)?;
        let scope = scope.clone();
        let reference = reference.clone();
        let epoch = self.epoch.clone();
        self.text_run(move|pool|async move{
            let mut db=pool.get().await.map_err(failed)?;let tx=db.transaction().await.map_err(failed)?;
            lock(&tx,&scope,&epoch,&key).await?;let current=checked(&tx,&scope,&epoch,&reference,now_ms).await?;
            let pending=tx.query_opt("SELECT digest,expected_size,provisional_body FROM observation_managed_text_pending_chunk WHERE workspace=$1 AND control_epoch=$2 AND ref_id=$3 AND ordinal=$4",&[&scope.workspace_id.as_str(),&epoch,&current.opaque_id,&ordinal]).await.map_err(failed)?;
            let Some(pending)=pending else{
                let ready=tx.query_opt("SELECT digest,body FROM observation_managed_text_chunk WHERE workspace=$1 AND control_epoch=$2 AND ref_id=$3 AND ordinal=$4",&[&scope.workspace_id.as_str(),&epoch,&current.opaque_id,&ordinal]).await.map_err(failed)?;
                let result=ready.is_some_and(|r|digest(&r.get::<_,Vec<u8>>(1))==r.get::<_,String>(0));
                tx.commit().await.map_err(failed)?;return Ok(result)
            };
            let expected:String=pending.get(0);let size:i64=pending.get(1);let bytes:Option<Vec<u8>>=pending.get(2);
            let Some(bytes)=bytes.filter(|bytes|payload_matches(&expected,size,bytes)) else{tx.commit().await.map_err(failed)?;return Ok(false)};
            let count:i64=tx.query_one("SELECT chunk_count FROM observation_managed_text_ref WHERE workspace=$1 AND control_epoch=$2 AND id=$3",&[&scope.workspace_id.as_str(),&epoch,&current.opaque_id]).await.map_err(failed)?.get(0);
            if current.state!=ManagedTextState::Pending||count!=ordinal{return Err(ManagedTextError::Conflict)}
            tx.execute("INSERT INTO observation_managed_text_chunk(workspace,control_epoch,ref_id,ordinal,digest,body) VALUES($1,$2,$3,$4,$5,$6)",&[&scope.workspace_id.as_str(),&epoch,&current.opaque_id,&ordinal,&expected,&bytes]).await.map_err(failed)?;
            tx.execute("DELETE FROM observation_managed_text_pending_chunk WHERE workspace=$1 AND control_epoch=$2 AND ref_id=$3 AND ordinal=$4",&[&scope.workspace_id.as_str(),&epoch,&current.opaque_id,&ordinal]).await.map_err(failed)?;
            tx.execute("UPDATE observation_managed_text_ref SET chunk_count=chunk_count+1 WHERE workspace=$1 AND control_epoch=$2 AND id=$3",&[&scope.workspace_id.as_str(),&epoch,&current.opaque_id]).await.map_err(failed)?;
            tx.commit().await.map_err(failed)?;Ok(true)
        })
    }
}
pub(super) fn payload_matches(expected: &str, size: i64, bytes: &[u8]) -> bool {
    size > 0
        && size <= CHUNK_BYTES as i64
        && bytes.len() as i64 == size
        && digest(bytes) == expected
}
pub(super) async fn admit_append(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    id: &str,
    ordinal: i64,
    bytes: &[u8],
) -> Result<bool> {
    let row=tx.query_opt("SELECT digest,expected_size FROM observation_managed_text_pending_chunk WHERE workspace=$1 AND control_epoch=$2 AND ref_id=$3 AND ordinal=$4",&[&workspace,&epoch,&id,&ordinal]).await.map_err(failed)?;
    if let Some(row) = row {
        if !payload_matches(&row.get::<_, String>(0), row.get(1), bytes) {
            return Err(ManagedTextError::Conflict);
        }
        return Ok(true);
    }
    Ok(false)
}
impl PgObservationStore {
    /// Bounded startup/maintenance recovery of source writes whose full payload
    /// was durable before capture. Missing/partial bytes remain replayable intent.
    pub fn managed_text_recover_pending_chunks(&self, now_ms: i64, limit: usize) -> Result<usize> {
        if now_ms < 0 || limit == 0 || limit > 200 {
            return Err(ManagedTextError::Invalid);
        }
        let epoch = self.epoch.clone();
        let candidates:Vec<(ManagedTextRef,u64)>=self.text_run(move|pool|async move{
            let db=pool.get().await.map_err(failed)?;
            let rows=db.query("SELECT r.id,r.scope,r.deadline_ms,s.generation,c.ordinal FROM observation_managed_text_pending_chunk c JOIN observation_managed_text_ref r ON r.workspace=c.workspace AND r.control_epoch=c.control_epoch AND r.id=c.ref_id JOIN observation_managed_text_scope s ON s.workspace=r.workspace AND s.control_epoch=r.control_epoch AND s.scope=r.scope WHERE c.control_epoch=$1 AND r.state='pending' AND r.deadline_ms>$2 AND r.created_ms>s.deleted_through_ms AND c.ordinal=r.chunk_count AND c.provisional_body IS NOT NULL AND octet_length(c.provisional_body)=c.expected_size ORDER BY c.ref_id,c.ordinal LIMIT $3",&[&epoch,&now_ms,&(limit as i64)]).await.map_err(failed)?;
            rows.iter().map(|row|Ok((ManagedTextRef{opaque_id:row.get(0),scope:serde_json::from_str(&row.get::<_,String>(1)).map_err(failed)?,original_retention_deadline_ms:row.get(2),visibility_generation:unsigned(row.get(3))?,state:ManagedTextState::Pending},unsigned(row.get(4))?))).collect()
        })?;
        let mut recovered = 0;
        for (reference, ordinal) in candidates {
            match self.managed_text_recover_pending_chunk(
                &reference.scope,
                &reference,
                ordinal,
                now_ms,
            ) {
                Ok(true) => recovered += 1,
                Ok(false) | Err(ManagedTextError::Stale | ManagedTextError::Unavailable) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(recovered)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn partial_or_different_payload_cannot_complete_the_journaled_write() {
        let expected = digest(b"original payload");
        assert!(!payload_matches(&expected, 16, b"original"));
        assert!(!payload_matches(&expected, 16, b"different bytes!"));
        assert!(payload_matches(&expected, 16, b"original payload"));
    }
}
