//! Import retained progress as the exact production window, not as a new append.
use super::managed_text::decode_scope;
use super::rows::{integer, text};
use super::*;
use crate::observation_query::managed_text::digest;

impl OfflineImportTarget {
    pub(super) fn map_managed_progress(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
    ) -> Result<(), ImportError> {
        self.table(tx,m,DatabaseRole::Observation,"managed_text_progress",|row|{
            let (scope,key)=decode_scope(text(&row,"scope")?)?;let epoch=self.epoch(tx,scope.workspace_id.as_str())?;
            let created=integer(&row,"created_ms")?;let segment=integer(&row,"segment")?;let head=integer(&row,"head")?;let tail=integer(&row,"end")?;
            if created<0||segment<0||head<0||tail<head{return Err(ImportError::Reconciliation)}
            self.runtime.block_on(tx.execute("INSERT INTO observation_managed_text_progress(workspace,control_epoch,scope,created_ms,segment,head,tail) VALUES($1,$2,$3,$4,$5,$6,$7)",&[&scope.workspace_id.as_str(),&epoch,&key,&created,&segment,&head,&tail]))?;Ok(())
        })?;
        self.table(tx,m,DatabaseRole::Observation,"managed_text_progress_blocks",|row|{
            let (scope,key)=decode_scope(text(&row,"scope")?)?;let epoch=self.epoch(tx,scope.workspace_id.as_str())?;
            let segment=integer(&row,"segment")?;let start=integer(&row,"start")?;let end=integer(&row,"end")?;let order=integer(&row,"order_seq")?;let bytes=blob(text(&row,"bytes")?)?;
            if start<0||order<0||segment<0||end.checked_sub(start)!=Some(bytes.len() as i64)||bytes.is_empty()||bytes.len()>hiroute_observation::managed_text::PROGRESS_BATCH_BYTES||std::str::from_utf8(&bytes).is_err()||digest(&bytes)!=text(&row,"digest")?{return Err(ImportError::Reconciliation)}
            self.runtime.block_on(tx.execute("INSERT INTO observation_managed_text_progress_block(workspace,control_epoch,scope,segment,start_byte,end_byte,body,digest,order_seq) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9)",&[&scope.workspace_id.as_str(),&epoch,&key,&segment,&start,&end,&bytes,&text(&row,"digest")?,&order]))?;Ok(())
        })?;
        let mut next = None;
        self.table(
            tx,
            m,
            DatabaseRole::Observation,
            "managed_text_progress_meta",
            |row| {
                if integer(&row, "singleton")? != 1 || next.is_some() {
                    return Err(ImportError::Reconciliation);
                }
                next = Some(integer(&row, "next_order_seq")?);
                Ok(())
            },
        )?;
        let next = next.ok_or(ImportError::Reconciliation)?;
        let max: Option<i64> = self
            .runtime
            .block_on(tx.query_one(
                "SELECT max(order_seq) FROM observation_managed_text_progress_block",
                &[],
            ))?
            .get(0);
        if next < 0 || max.is_some_and(|value| next <= value) {
            return Err(ImportError::Reconciliation);
        }
        self.runtime.block_on(tx.execute(
            "UPDATE observation_managed_text_progress_clock SET next_order_seq=$1 WHERE singleton",
            &[&next],
        ))?;
        self.reconcile_managed_progress(tx, m)
    }
    pub(super) fn reconcile_managed_progress(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
    ) -> Result<(), ImportError> {
        let headers=self.table(tx,m,DatabaseRole::Observation,"managed_text_progress",|row|{
            let (scope,key)=decode_scope(text(&row,"scope")?)?;let epoch=self.epoch(tx,scope.workspace_id.as_str())?;
            let actual=self.runtime.block_on(tx.query_one("SELECT created_ms,segment,head,tail FROM observation_managed_text_progress WHERE workspace=$1 AND control_epoch=$2 AND scope=$3",&[&scope.workspace_id.as_str(),&epoch,&key]))?;
            for (index,column) in ["created_ms","segment","head","end"].into_iter().enumerate(){if actual.get::<_,i64>(index)!=integer(&row,column)?{return Err(ImportError::Reconciliation)}}
            let mut position=integer(&row,"head")?;let tail=integer(&row,"end")?;
            let blocks=self.runtime.block_on(tx.query("SELECT segment,start_byte,end_byte FROM observation_managed_text_progress_block WHERE workspace=$1 AND control_epoch=$2 AND scope=$3 ORDER BY start_byte",&[&scope.workspace_id.as_str(),&epoch,&key]))?;
            for block in blocks {if block.get::<_,i64>(0)!=integer(&row,"segment")?||block.get::<_,i64>(1)!=position||block.get::<_,i64>(2)<=position{return Err(ImportError::Reconciliation)}position=block.get(2);}
            if position!=tail{return Err(ImportError::Reconciliation)}Ok(())
        })?;
        let blocks=self.table(tx,m,DatabaseRole::Observation,"managed_text_progress_blocks",|row|{
            let (scope,key)=decode_scope(text(&row,"scope")?)?;let epoch=self.epoch(tx,scope.workspace_id.as_str())?;
            let actual=self.runtime.block_on(tx.query_one("SELECT end_byte,body,digest,order_seq FROM observation_managed_text_progress_block WHERE workspace=$1 AND control_epoch=$2 AND scope=$3 AND segment=$4 AND start_byte=$5",&[&scope.workspace_id.as_str(),&epoch,&key,&integer(&row,"segment")?,&integer(&row,"start")?]))?;
            if actual.get::<_,i64>(0)!=integer(&row,"end")?||actual.get::<_,Vec<u8>>(1)!=blob(text(&row,"bytes")?)?||actual.get::<_,String>(2)!=text(&row,"digest")?||actual.get::<_,i64>(3)!=integer(&row,"order_seq")?{return Err(ImportError::Reconciliation)}Ok(())
        })?;
        for (table, expected) in [
            ("observation_managed_text_progress", headers),
            ("observation_managed_text_progress_block", blocks),
        ] {
            let count: i64 = self
                .runtime
                .block_on(tx.query_one(&format!("SELECT count(*) FROM {table}"), &[]))?
                .get(0);
            if count != i64::try_from(expected).map_err(|_| ImportError::Reconciliation)? {
                return Err(ImportError::Reconciliation);
            }
        }
        self.table(tx,m,DatabaseRole::Observation,"managed_text_progress_meta",|row|{
            let actual:i64=self.runtime.block_on(tx.query_one("SELECT next_order_seq FROM observation_managed_text_progress_clock WHERE singleton",&[]))?.get(0);
            if actual!=integer(&row,"next_order_seq")?{return Err(ImportError::Reconciliation)}Ok(())
        })?;
        Ok(())
    }
    /// A missing ready=0 managed object is a recoverable unpublished journal,
    /// not proof of a missing committed body or permission to fabricate it.
    pub(super) fn managed_pending_asset_retained(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
        path: &str,
    ) -> Result<bool, ImportError> {
        let mut retained = false;
        self.table(tx,m,DatabaseRole::Observation,"managed_text_chunks",|row|{
            if integer(&row,"ready")?!=0{return Ok(())}
            let id=text(&row,"ref_id")?;let ordinal=integer(&row,"ordinal")?;
            let locator=format!("observation/conversation-content/blobs/managed-{:x}-{ordinal}",sha2::Sha256::digest(id.as_bytes()));
            if locator!=path{return Ok(())}
            let actual=self.runtime.block_on(tx.query_opt("SELECT digest,expected_size,provisional_body FROM observation_managed_text_pending_chunk WHERE ref_id=$1 AND ordinal=$2",&[&id,&ordinal]))?.ok_or(ImportError::Reconciliation)?;
            if actual.get::<_,String>(0)!=text(&row,"digest")?||actual.get::<_,i64>(1)!=integer(&row,"size")?||actual.get::<_,Option<Vec<u8>>>(2).is_some(){return Err(ImportError::Reconciliation)}
            retained=true;Ok(())
        })?;
        Ok(retained)
    }
}
fn blob(value: &str) -> Result<Vec<u8>, ImportError> {
    let value = value.strip_prefix("\\x").ok_or(ImportError::Mapping)?;
    if value.len() % 2 != 0 {
        return Err(ImportError::Mapping);
    }
    value
        .as_bytes()
        .chunks_exact(2)
        .map(|pair| {
            let text = std::str::from_utf8(pair).map_err(|_| ImportError::Mapping)?;
            u8::from_str_radix(text, 16).map_err(|_| ImportError::Mapping)
        })
        .collect()
}
use sha2::Digest;
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn progress_blob_decode_preserves_utf8_bytes_without_normalization() {
        assert_eq!(blob("\\x61e6ada3").unwrap(), "a正".as_bytes());
        assert!(blob("\\x0").is_err());
        assert!(blob("\\xgg").is_err());
    }
}
