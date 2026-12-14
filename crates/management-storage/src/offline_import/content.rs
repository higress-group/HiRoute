//! Body locators are resolved through the verified manifest. Derived lookup grams
//! are rebuilt from admitted UTF-8 chunks, never copied from SQLite FTS shadows.
use super::rows::{integer, text};
use super::*;
use hiroute_domain::*;
use serde_json::Value;

impl OfflineImportTarget {
    /// Uses the retained local observation HMAC authority supplied through its
    /// protected deployment input. It is distinct from the new enterprise HMAC.
    pub fn map_content(
        &self,
        source: &OfflineImportSource,
        authority_bytes: &[u8],
    ) -> Result<ImportStatus, ImportError> {
        self.begin(source.manifest())?;
        let m = source.manifest();
        if authority_bytes.len() != 32
            || CanonicalDigest::of_bytes(authority_bytes).as_str() != m.observation_key_fingerprint
        {
            return Err(ImportError::Protection);
        }
        let authority = hiroute_observation::DigestAuthority::new(
            authority_bytes
                .try_into()
                .map_err(|_| ImportError::Protection)?,
        );
        let mut db = self.runtime.block_on(self.pool.get())?;
        let tx = self.runtime.block_on(db.transaction())?;
        self.runtime
            .block_on(tx.batch_execute("SET LOCAL synchronous_commit=on"))?;
        let workspaces=self.runtime.block_on(tx.query(&format!("SELECT workspace_id,control_epoch FROM {}.gateway_sync_workspaces ORDER BY workspace_id",self.quoted_schema()),&[]))?;
        for row in workspaces {
            let workspace: String = row.get(0);
            let epoch: String = row.get(1);
            let binding =
                serde_json::to_string(&(&workspace, &epoch)).map_err(|_| ImportError::Mapping)?;
            let fingerprint = authority
                .worker_cursor_signature("postgres-observation-authority/v1", binding.as_bytes());
            self.runtime.block_on(tx.execute("INSERT INTO observation_query_authority(workspace,control_epoch,fingerprint) VALUES($1,$2,$3) ON CONFLICT DO NOTHING",&[&workspace,&epoch,&fingerprint]))?;
            let stored:String=self.runtime.block_on(tx.query_one("SELECT fingerprint FROM observation_query_authority WHERE workspace=$1 AND control_epoch=$2",&[&workspace,&epoch]))?.get(0);
            if stored != fingerprint {
                return Err(ImportError::Protection);
            }
        }
        let unit = "projection:content";
        if self
            .runtime
            .block_on(tx.query_opt(
                &format!(
                    "SELECT 1 FROM {}.offline_import_mapping WHERE source_id=$1 AND unit=$2",
                    self.quoted_schema()
                ),
                &[&m.source_id, &unit],
            ))?
            .is_some()
        {
            return self.status()?.ok_or(ImportError::Identity);
        }
        if self.status()?.ok_or(ImportError::Identity)?.state != "mapped" {
            return Err(ImportError::Reconciliation);
        }
        let mut count = 0_i64;
        self.table(&tx,m,DatabaseRole::Observation,"content_instances_v2",|row|{
            let workspace=text(&row,"workspace_id")?;let request=text(&row,"request_id")?;let content=text(&row,"content_id")?;let epoch=self.epoch(&tx,workspace)?;
            let deleted:bool=self.runtime.block_on(tx.query_one("SELECT EXISTS(SELECT 1 FROM observation_query_tombstone WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3)",&[&workspace,&epoch,&request]))?.get(0);
            if deleted{return Ok(())}
            let started:i64=self.runtime.block_on(tx.query_one("SELECT started_at_ms FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",&[&workspace,&epoch,&request]))?.get(0);
            let expiry=started.checked_add(hiroute_observation::managed_text::RETENTION_MS).ok_or(ImportError::Mapping)?;
            if expiry<=m.cutoff_ms{return Ok(())}
            let mut message=None;
            self.table(&tx,m,DatabaseRole::Observation,"content_message_instances_v2",|candidate|{if text(&candidate,"workspace_id")?==workspace&&text(&candidate,"message_instance_id")?==text(&row,"message_instance_id")?{message=Some(candidate)}Ok(())})?;
            let message=message.ok_or(ImportError::Mapping)?;
            let state=text(&row,"state")?;
            let media=text(&row,"canonical_media_type")?;
            let mut body=Zeroizing::new(Vec::new());
            if state=="complete" {
                let mut locator=None;
                self.table(&tx,m,DatabaseRole::Observation,"content_blobs_v2",|blob|{if text(&blob,"workspace_id")?==workspace&&text(&blob,"blob_digest")?==text(&row,"content_blob_digest")?{locator=Some(text(&blob,"object_path")?.to_owned())}Ok(())})?;
                body=self.asset_bytes(&tx,m,&portable_locator(m,&locator.ok_or(ImportError::Mapping)?)?)?;
                if authority.content_blob_digest(media,&body).as_str()!=text(&row,"content_blob_digest")? {return Err(ImportError::Reconciliation)}
                if integer(&row,"accumulated_byte_count")?!=i64::try_from(body.len()).map_err(|_|ImportError::Mapping)?{return Err(ImportError::Reconciliation)}
            }
            let delivery=row.get("downstream_delivery").and_then(Value::as_str).map(str::to_owned);
            let catalog=ObservationCatalogEntryV2{
                request_id:LogicalRequestId::parse(request).map_err(|_|ImportError::Mapping)?,content_id:content.into(),message_occurrence_id:text(&row,"message_instance_id")?.into(),message_ordinal:u64::try_from(integer(&message,"message_ordinal")?).map_err(|_|ImportError::Mapping)?,part_ordinal:u64::try_from(integer(&row,"part_ordinal")?).map_err(|_|ImportError::Mapping)?,role:text(&message,"message_role")?.into(),kind:text(&row,"content_kind")?.into(),direction:text(&row,"direction")?.into(),fork_id:text(&row,"fork_id")?.into(),media_type:media.into(),byte_count:if state=="complete"{body.len() as u64}else{u64::try_from(integer(&row,"accumulated_byte_count")?).map_err(|_|ImportError::Mapping)?},state:state.into(),downstream_delivery:delivery.clone(),attempt_id:row.get("attempt_id").and_then(Value::as_str).map(str::to_owned),capture:None,
            };
            let page=ObservationContentPageV2{request_id:catalog.request_id.clone(),content_id:content.into(),message_occurrence_id:catalog.message_occurrence_id.clone(),media_type:media.into(),original_digest:text(&row,"content_blob_digest")?.into(),original_byte_count:catalog.byte_count,direction:catalog.direction.clone(),downstream_delivery:delivery,state:state.into(),chunks:vec![],next_cursor:None};
            let mut metadata=serde_json::json!({"request_id":request,"fork_id":catalog.fork_id,"message_instance_id":catalog.message_occurrence_id,"content_id":content,"blob_digest":page.original_digest,"direction":catalog.direction,"message_ordinal":catalog.message_ordinal,"part_ordinal":catalog.part_ordinal,"kind":catalog.kind,"role":catalog.role,"media_type":media,"occurred_at_unix_nanos":integer(&message,"occurred_at_unix_nanos")?,"bytes":[]});
            for key in ["attempt_id","transport_frame_id","downstream_delivery"] {if let Some(value)=row.get(key).filter(|v|!v.is_null()){metadata[key]=value.clone();}}
            self.runtime.block_on(tx.execute("INSERT INTO observation_query_content(workspace,control_epoch,request_id,content_id,page,catalog,legacy_message,expires_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7,$8)",&[&workspace,&epoch,&request,&content,&serde_json::to_string(&page).map_err(|_|ImportError::Mapping)?,&serde_json::to_string(&catalog).map_err(|_|ImportError::Mapping)?,&serde_json::to_string(&metadata).map_err(|_|ImportError::Mapping)?,&expiry]))?;
            if state=="complete"&&crate::observation_query::tier2::textual(media) {
                let body=std::str::from_utf8(&body).map_err(|_|ImportError::Mapping)?;
                let mut start=0usize;let mut ordinal=0i64;
                while start<body.len(){
                    let mut end=(start+64*1024).min(body.len());while !body.is_char_boundary(end){end-=1}
                    let mut search=start.saturating_sub(1024);while !body.is_char_boundary(search){search+=1}
                    let (folded,offsets)=hiroute_observation::text_index::fold(&body[search..end]);
                    let grams=hiroute_observation::text_index::literal_search_grams(&folded,1..=3).into_iter().map(str::to_owned).collect::<Vec<_>>();
                    self.runtime.block_on(tx.execute("INSERT INTO observation_query_content_chunk(workspace,control_epoch,request_id,content_id,ordinal,start_byte,body,search_start,folded,offsets,grams) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)",&[&workspace,&epoch,&request,&content,&ordinal,&(start as i64),&&body[start..end],&(search as i64),&folded,&offsets,&grams]))?;
                    ordinal+=1;start=end;
                }
            }
            count+=1;Ok(())
        })?;
        self.runtime.block_on(tx.execute(&format!("INSERT INTO {}.offline_import_mapping(source_id,unit,target_table,mapped_count) VALUES($1,$2,'observation_query_content',$3)",self.quoted_schema()),&[&m.source_id,&unit,&count]))?;
        self.seal_observations(&tx, m)?;
        self.runtime.block_on(tx.commit())?;
        self.status()?.ok_or(ImportError::Identity)
    }
}
fn portable_locator(m: &ImportManifest, stored: &str) -> Result<String, ImportError> {
    let matches = m
        .observation_assets
        .iter()
        .filter(|asset| {
            asset.relative_path == stored
                || asset
                    .relative_path
                    .strip_prefix("observation/")
                    .is_some_and(|relative| {
                        stored == relative || stored.ends_with(&format!("/{relative}"))
                    })
        })
        .collect::<Vec<_>>();
    if matches.len() != 1 {
        return Err(ImportError::Mapping);
    }
    Ok(matches[0].relative_path.clone())
}
