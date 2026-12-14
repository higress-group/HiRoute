//! Source-managed references become production PG references with their original
//! scope, event identity, deadline and visibility; the archive is not a consumer.
use super::rows::{integer, text};
use super::*;
use crate::observation_query::managed_text::{digest, scope_key};
use hiroute_observation::managed_text::{ManagedTextScope, RETENTION_MS};
use sha2::{Digest, Sha256};

impl OfflineImportTarget {
    pub(super) fn map_managed_text(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
    ) -> Result<(), ImportError> {
        self.table(tx,m,DatabaseRole::Observation,"managed_text_scopes",|row|{
            let (scope,key)=decode_scope(text(&row,"scope")?)?;let epoch=self.epoch(tx,scope.workspace_id.as_str())?;
            let generation=integer(&row,"generation")?;let cutoff=integer(&row,"deleted_through_ms")?;
            if generation<0||cutoff< -1{return Err(ImportError::Mapping)}
            self.runtime.block_on(tx.execute("INSERT INTO observation_managed_text_scope(workspace,control_epoch,scope,generation,deleted_through_ms) VALUES($1,$2,$3,$4,$5)",&[&scope.workspace_id.as_str(),&epoch,&key,&generation,&cutoff]))?;Ok(())
        })?;
        self.table(tx,m,DatabaseRole::Observation,"managed_text_refs",|row|{
            let (scope,key)=decode_scope(text(&row,"scope")?)?;let workspace=scope.workspace_id.as_str();let epoch=self.epoch(tx,workspace)?;
            let id=text(&row,"id")?;let created=integer(&row,"created_ms")?;let deadline=integer(&row,"deadline_ms")?;let count=integer(&row,"chunk_count")?;let state=text(&row,"state")?;
            if id.is_empty()||id.len()>256||id.chars().any(char::is_control)||created<0||created.checked_add(RETENTION_MS)!=Some(deadline)||count<0||!matches!(state,"pending"|"complete"|"deleted"){return Err(ImportError::Mapping)}
            let barrier=self.runtime.block_on(tx.query_one("SELECT deleted_through_ms FROM observation_managed_text_scope WHERE workspace=$1 AND control_epoch=$2 AND scope=$3",&[&workspace,&epoch,&key]))?.get::<_,i64>(0);
            if state!="deleted"&&created<=barrier{return Err(ImportError::Reconciliation)}
            self.runtime.block_on(tx.execute("INSERT INTO observation_managed_text_ref(workspace,control_epoch,id,scope,input_digest,created_ms,deadline_ms,state,chunk_count) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9)",&[&workspace,&epoch,&id,&key,&text(&row,"input_digest")?,&created,&deadline,&state,&count]))?;
            let visible=state!="deleted"&&deadline>m.cutoff_ms;
            let mut chunks=std::collections::BTreeMap::new();
            self.table(tx,m,DatabaseRole::Observation,"managed_text_chunks",|chunk|{if text(&chunk,"ref_id")?==id {let ordinal=integer(&chunk,"ordinal")?;if chunks.insert(ordinal,chunk).is_some(){return Err(ImportError::Reconciliation)}}Ok(())})?;
            let mut copied=0_i64;
            for (ordinal,chunk) in chunks {
                let size=integer(&chunk,"size")?;let ready=integer(&chunk,"ready")?;let expected=text(&chunk,"digest")?;
                if ordinal<0||size<=0||size>hiroute_observation::managed_text::CHUNK_BYTES as i64||expected.len()!=64||!expected.bytes().all(|b|b.is_ascii_hexdigit())||!matches!(ready,0|1){return Err(ImportError::Mapping)}
                let locator=format!("observation/conversation-content/blobs/managed-{:x}-{ordinal}",Sha256::digest(id.as_bytes()));
                if ready==1 {
                    if !visible {continue}
                    if ordinal!=copied{return Err(ImportError::Reconciliation)}
                    let bytes=self.asset_bytes(tx,m,&locator)?;
                    if i64::try_from(bytes.len()).map_err(|_|ImportError::Mapping)?!=size||digest(&bytes)!=expected{return Err(ImportError::Reconciliation)}
                    self.runtime.block_on(tx.execute("INSERT INTO observation_managed_text_chunk(workspace,control_epoch,ref_id,ordinal,digest,body) VALUES($1,$2,$3,$4,$5,$6)",&[&workspace,&epoch,&id,&ordinal,&expected,&&bytes[..]]))?;
                    copied+=1;
                } else {
                    if visible&&(ordinal!=count||state!="pending"){return Err(ImportError::Reconciliation)}
                    let asset=m.observation_assets.iter().find(|a|a.relative_path==locator).ok_or(ImportError::Reconciliation)?;
                    let provisional=if visible&&asset.availability==AssetAvailability::Present{Some(self.asset_bytes(tx,m,&locator)?)}else{None};
                    if provisional.as_ref().is_some_and(|bytes|bytes.len()>hiroute_observation::managed_text::CHUNK_BYTES){return Err(ImportError::Mapping)}
                    let bytes=provisional.as_ref().map(|b|b.as_slice());
                    self.runtime.block_on(tx.execute("INSERT INTO observation_managed_text_pending_chunk(workspace,control_epoch,ref_id,ordinal,digest,expected_size,provisional_body) VALUES($1,$2,$3,$4,$5,$6,$7)",&[&workspace,&epoch,&id,&ordinal,&expected,&size,&bytes]))?;
                }
            }
            if visible&&copied!=count{return Err(ImportError::Reconciliation)}
            Ok(())
        })?;
        self.table(tx,m,DatabaseRole::Observation,"managed_text_delete_jobs",|row|{
            let (scope,key)=decode_scope(text(&row,"scope")?)?;let epoch=self.epoch(tx,scope.workspace_id.as_str())?;
            let generation=integer(&row,"generation")?;let through=integer(&row,"through_ms")?;let count=integer(&row,"hidden_count")?;let pending=integer(&row,"native_gc_pending")?;
            if generation<=0||through<0||count<0||!matches!(pending,0|1){return Err(ImportError::Mapping)}
            self.runtime.block_on(tx.execute("INSERT INTO observation_managed_text_delete_job(workspace,control_epoch,scope,generation,through_ms,hidden_count,native_gc_pending) VALUES($1,$2,$3,$4,$5,$6,$7)",&[&scope.workspace_id.as_str(),&epoch,&key,&generation,&through,&count,&(pending==1)]))?;Ok(())
        })?;
        self.map_managed_progress(tx, m)?;
        Ok(())
    }
    pub(super) fn reconcile_managed_text(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
    ) -> Result<(), ImportError> {
        self.table(tx,m,DatabaseRole::Observation,"managed_text_scopes",|row|{
            let (scope,key)=decode_scope(text(&row,"scope")?)?;let epoch=self.epoch(tx,scope.workspace_id.as_str())?;
            let actual=self.runtime.block_on(tx.query_one("SELECT generation,deleted_through_ms FROM observation_managed_text_scope WHERE workspace=$1 AND control_epoch=$2 AND scope=$3",&[&scope.workspace_id.as_str(),&epoch,&key]))?;
            if actual.get::<_,i64>(0)!=integer(&row,"generation")?||actual.get::<_,i64>(1)!=integer(&row,"deleted_through_ms")?{return Err(ImportError::Reconciliation)}Ok(())
        })?;
        self.table(tx,m,DatabaseRole::Observation,"managed_text_refs",|row|{
            let (scope,key)=decode_scope(text(&row,"scope")?)?;let workspace=scope.workspace_id.as_str();let epoch=self.epoch(tx,workspace)?;let id=text(&row,"id")?;
            let actual=self.runtime.block_on(tx.query_one("SELECT scope,input_digest,created_ms,deadline_ms,state,chunk_count FROM observation_managed_text_ref WHERE workspace=$1 AND control_epoch=$2 AND id=$3",&[&workspace,&epoch,&id]))?;
            if actual.get::<_,String>(0)!=key||actual.get::<_,String>(1)!=text(&row,"input_digest")?||actual.get::<_,i64>(2)!=integer(&row,"created_ms")?||actual.get::<_,i64>(3)!=integer(&row,"deadline_ms")?||actual.get::<_,String>(4)!=text(&row,"state")?||actual.get::<_,i64>(5)!=integer(&row,"chunk_count")?{return Err(ImportError::Reconciliation)}
            let visible=text(&row,"state")?!="deleted"&&integer(&row,"deadline_ms")?>m.cutoff_ms;
            self.table(tx,m,DatabaseRole::Observation,"managed_text_chunks",|chunk|{
                if text(&chunk,"ref_id")?!=id{return Ok(())}
                let ordinal=integer(&chunk,"ordinal")?;let path=format!("observation/conversation-content/blobs/managed-{:x}-{ordinal}",Sha256::digest(id.as_bytes()));
                if integer(&chunk,"ready")?==1 {
                    if !visible{return Ok(())}
                    let actual=self.runtime.block_on(tx.query_one("SELECT digest,body FROM observation_managed_text_chunk WHERE workspace=$1 AND control_epoch=$2 AND ref_id=$3 AND ordinal=$4",&[&workspace,&epoch,&id,&ordinal]))?;
                    let bytes:Vec<u8>=actual.get(1);
                    if actual.get::<_,String>(0)!=text(&chunk,"digest")?||digest(&bytes)!=text(&chunk,"digest")?||i64::try_from(bytes.len()).map_err(|_|ImportError::Reconciliation)?!=integer(&chunk,"size")?||self.asset_bytes(tx,m,&path)?.as_slice()!=bytes{return Err(ImportError::Reconciliation)}
                } else {
                    let actual=self.runtime.block_on(tx.query_one("SELECT digest,expected_size,provisional_body FROM observation_managed_text_pending_chunk WHERE workspace=$1 AND control_epoch=$2 AND ref_id=$3 AND ordinal=$4",&[&workspace,&epoch,&id,&ordinal]))?;
                    if actual.get::<_,String>(0)!=text(&chunk,"digest")?||actual.get::<_,i64>(1)!=integer(&chunk,"size")?{return Err(ImportError::Reconciliation)}
                    let asset=m.observation_assets.iter().find(|a|a.relative_path==path).ok_or(ImportError::Reconciliation)?;
                    let expected=if visible&&asset.availability==AssetAvailability::Present{Some(self.asset_bytes(tx,m,&path)?.to_vec())}else{None};
                    if actual.get::<_,Option<Vec<u8>>>(2)!=expected{return Err(ImportError::Reconciliation)}
                }
                Ok(())
            })?;Ok(())
        })?;
        self.reconcile_managed_progress(tx, m)?;
        Ok(())
    }
}
pub(super) fn decode_scope(encoded: &str) -> Result<(ManagedTextScope, String), ImportError> {
    let scope: ManagedTextScope =
        serde_json::from_str(encoded).map_err(|_| ImportError::Mapping)?;
    let key = scope_key(&scope).map_err(|_| ImportError::Mapping)?;
    if key != encoded {
        return Err(ImportError::Mapping);
    }
    Ok((scope, key))
}
