use super::*;
impl PgObservationStore {
    pub fn managed_text_delete_preview(
        &self,
        scope: &ManagedTextScope,
        through_ms: i64,
        now_ms: i64,
    ) -> Result<ManagedTextDeletePreview> {
        if through_ms < 0 || through_ms > now_ms {
            return Err(ManagedTextError::Invalid);
        }
        let key = scope_key(scope)?;
        let scope = scope.clone();
        let epoch = self.epoch.clone();
        self.text_run(move|pool|async move{
            let mut db=pool.get().await.map_err(failed)?;let tx=db.transaction().await.map_err(failed)?;
            let generation=tx.query_opt("SELECT generation FROM observation_managed_text_scope WHERE workspace=$1 AND control_epoch=$2 AND scope=$3",&[&scope.workspace_id.as_str(),&epoch,&key]).await.map_err(failed)?.map_or(Ok(0),|row|unsigned(row.get(0)))?;
            let count:i64=tx.query_one("SELECT count(*) FROM observation_managed_text_ref WHERE workspace=$1 AND control_epoch=$2 AND scope=$3 AND created_ms<=$4 AND state<>'deleted'",&[&scope.workspace_id.as_str(),&epoch,&key,&through_ms]).await.map_err(failed)?.get(0);
            tx.commit().await.map_err(failed)?;
            Ok(ManagedTextDeletePreview{scope,through_ms,visibility_generation:generation,reference_count:unsigned(count)?})
        })
    }
    pub fn managed_text_delete_apply(
        &self,
        preview: &ManagedTextDeletePreview,
    ) -> Result<ManagedTextDeleteResult> {
        if preview.through_ms < 0 {
            return Err(ManagedTextError::Invalid);
        }
        let key = scope_key(&preview.scope)?;
        let preview = preview.clone();
        let epoch = self.epoch.clone();
        let next = signed(
            preview
                .visibility_generation
                .checked_add(1)
                .ok_or(ManagedTextError::Invalid)?,
        )?;
        self.text_run(move|pool|async move{
            let mut db=pool.get().await.map_err(failed)?;let tx=db.transaction().await.map_err(failed)?;
            let (generation,_)=lock(&tx,&preview.scope,&epoch,&key).await?;
            if let Some(row)=tx.query_opt("SELECT through_ms,hidden_count,native_gc_pending FROM observation_managed_text_delete_job WHERE workspace=$1 AND control_epoch=$2 AND scope=$3 AND generation=$4",&[&preview.scope.workspace_id.as_str(),&epoch,&key,&next]).await.map_err(failed)?{
                if row.get::<_,i64>(0)!=preview.through_ms||unsigned(row.get(1))?!=preview.reference_count{return Err(ManagedTextError::Stale)}
                let native_gc_pending:bool=row.get(2);tx.commit().await.map_err(failed)?;
                return Ok(ManagedTextDeleteResult{visibility_generation:next as u64,logically_hidden:preview.reference_count,object_gc_pending:false,native_gc_pending})
            }
            if generation!=preview.visibility_generation{return Err(ManagedTextError::Stale)}
            let count:i64=tx.query_one("SELECT count(*) FROM observation_managed_text_ref WHERE workspace=$1 AND control_epoch=$2 AND scope=$3 AND created_ms<=$4 AND state<>'deleted'",&[&preview.scope.workspace_id.as_str(),&epoch,&key,&preview.through_ms]).await.map_err(failed)?.get(0);
            if unsigned(count)?!=preview.reference_count{return Err(ManagedTextError::Stale)}
            tx.execute("UPDATE observation_managed_text_scope SET generation=$4,deleted_through_ms=GREATEST(deleted_through_ms,$5) WHERE workspace=$1 AND control_epoch=$2 AND scope=$3",&[&preview.scope.workspace_id.as_str(),&epoch,&key,&next,&preview.through_ms]).await.map_err(failed)?;
            tx.execute("UPDATE observation_managed_text_ref SET state='deleted' WHERE workspace=$1 AND control_epoch=$2 AND scope=$3 AND created_ms<=$4",&[&preview.scope.workspace_id.as_str(),&epoch,&key,&preview.through_ms]).await.map_err(failed)?;
            tx.execute("DELETE FROM observation_managed_text_chunk c USING observation_managed_text_ref r WHERE c.workspace=r.workspace AND c.control_epoch=r.control_epoch AND c.ref_id=r.id AND r.workspace=$1 AND r.control_epoch=$2 AND r.scope=$3 AND r.created_ms<=$4",&[&preview.scope.workspace_id.as_str(),&epoch,&key,&preview.through_ms]).await.map_err(failed)?;
            tx.execute("DELETE FROM observation_managed_text_pending_chunk c USING observation_managed_text_ref r WHERE c.workspace=r.workspace AND c.control_epoch=r.control_epoch AND c.ref_id=r.id AND r.workspace=$1 AND r.control_epoch=$2 AND r.scope=$3 AND r.created_ms<=$4",&[&preview.scope.workspace_id.as_str(),&epoch,&key,&preview.through_ms]).await.map_err(failed)?;
            // PG removes objects transactionally, but external native caches need
            // their existing exact-scope consumer acknowledgement.
            tx.execute("INSERT INTO observation_managed_text_delete_job(workspace,control_epoch,scope,generation,through_ms,hidden_count,native_gc_pending) VALUES($1,$2,$3,$4,$5,$6,true)",&[&preview.scope.workspace_id.as_str(),&epoch,&key,&next,&preview.through_ms,&count]).await.map_err(failed)?;
            tx.commit().await.map_err(failed)?;Ok(ManagedTextDeleteResult{visibility_generation:next as u64,logically_hidden:count as u64,object_gc_pending:false,native_gc_pending:true})
        })
    }
    pub fn managed_text_scope_cleanup_state(
        &self,
        scope: &ManagedTextScope,
        now_ms: i64,
    ) -> Result<Option<ManagedTextScopeCleanupState>> {
        if now_ms < 0 {
            return Err(ManagedTextError::Invalid);
        }
        let key = scope_key(scope)?;
        let scope = scope.clone();
        let epoch = self.epoch.clone();
        self.text_run(move|pool|async move{
            let mut db=pool.get().await.map_err(failed)?;let tx=db.transaction().await.map_err(failed)?;
            let Some(row)=tx.query_opt("SELECT generation,deleted_through_ms FROM observation_managed_text_scope WHERE workspace=$1 AND control_epoch=$2 AND scope=$3",&[&scope.workspace_id.as_str(),&epoch,&key]).await.map_err(failed)? else{return Ok(None)};
            let count=tx.query_one("SELECT count(*),count(*) FILTER(WHERE state<>'deleted' AND deadline_ms>$4),max(created_ms) FROM observation_managed_text_ref WHERE workspace=$1 AND control_epoch=$2 AND scope=$3",&[&scope.workspace_id.as_str(),&epoch,&key,&now_ms]).await.map_err(failed)?;
            let result=ManagedTextScopeCleanupState{visibility_generation:unsigned(row.get(0))?,deleted_through_ms:row.get(1),reference_count:unsigned(count.get(0))?,visible_reference_count:unsigned(count.get(1))?,latest_created_ms:count.get(2)};
            tx.commit().await.map_err(failed)?;Ok(Some(result))
        })
    }
    pub fn managed_text_pending_native_cleanup_page(
        &self,
        after: Option<&ManagedTextNativeCleanupCursor>,
        limit: usize,
    ) -> Result<Vec<ManagedTextNativeCleanup>> {
        if limit == 0 || limit > 200 {
            return Err(ManagedTextError::Invalid);
        }
        let key = after.map(|c| scope_key(&c.scope)).transpose()?;
        let generation = after
            .map(|c| signed(c.visibility_generation))
            .transpose()?
            .unwrap_or(0);
        let epoch = self.epoch.clone();
        self.text_run(move|pool|async move{
            let db=pool.get().await.map_err(failed)?;
            let rows=db.query("SELECT scope,generation,through_ms FROM observation_managed_text_delete_job WHERE control_epoch=$1 AND native_gc_pending AND ($2::text IS NULL OR scope>$2 OR(scope=$2 AND generation>$3)) ORDER BY scope,generation LIMIT $4",&[&epoch,&key,&generation,&(limit as i64)]).await.map_err(failed)?;
            rows.iter().map(|row|Ok(ManagedTextNativeCleanup{scope:serde_json::from_str(&row.get::<_,String>(0)).map_err(failed)?,visibility_generation:unsigned(row.get(1))?,through_ms:row.get(2)})).collect()
        })
    }
    pub fn managed_text_native_gc_ack_exact(&self, job: &ManagedTextNativeCleanup) -> Result<()> {
        let key = scope_key(&job.scope)?;
        let job = job.clone();
        let epoch = self.epoch.clone();
        let generation = signed(job.visibility_generation)?;
        self.text_run(move|pool|async move{
            let mut db=pool.get().await.map_err(failed)?;let tx=db.transaction().await.map_err(failed)?;
            lock(&tx,&job.scope,&epoch,&key).await?;
            let changed=tx.execute("UPDATE observation_managed_text_delete_job SET native_gc_pending=false WHERE workspace=$1 AND control_epoch=$2 AND scope=$3 AND generation=$4 AND through_ms=$5",&[&job.scope.workspace_id.as_str(),&epoch,&key,&generation,&job.through_ms]).await.map_err(failed)?;
            if changed!=1{return Err(ManagedTextError::Unavailable)}
            tx.commit().await.map_err(failed)
        })
    }
    pub fn managed_text_gc(&self, now_ms: i64, limit: usize) -> Result<usize> {
        if now_ms < 0 || limit == 0 || limit > 200 {
            return Err(ManagedTextError::Invalid);
        }
        let epoch = self.epoch.clone();
        self.text_run(move|pool|async move{
            let mut db=pool.get().await.map_err(failed)?;let tx=db.transaction().await.map_err(failed)?;
            tx.batch_execute("SET LOCAL synchronous_commit=on").await.map_err(failed)?;
            let count=tx.execute("DELETE FROM observation_managed_text_chunk c USING (SELECT c.workspace,c.control_epoch,c.ref_id,c.ordinal FROM observation_managed_text_chunk c JOIN observation_managed_text_ref r ON r.workspace=c.workspace AND r.control_epoch=c.control_epoch AND r.id=c.ref_id WHERE c.control_epoch=$1 AND (r.state='deleted' OR r.deadline_ms<=$2) ORDER BY c.ref_id,c.ordinal LIMIT $3 FOR UPDATE OF c) selected WHERE c.workspace=selected.workspace AND c.control_epoch=selected.control_epoch AND c.ref_id=selected.ref_id AND c.ordinal=selected.ordinal",&[&epoch,&now_ms,&(limit as i64)]).await.map_err(failed)?;
            let remaining=(limit as i64).saturating_sub(i64::try_from(count).map_err(failed)?);
            let pending=tx.execute("DELETE FROM observation_managed_text_pending_chunk c USING (SELECT c.workspace,c.control_epoch,c.ref_id,c.ordinal FROM observation_managed_text_pending_chunk c JOIN observation_managed_text_ref r ON r.workspace=c.workspace AND r.control_epoch=c.control_epoch AND r.id=c.ref_id WHERE c.control_epoch=$1 AND (r.state='deleted' OR r.deadline_ms<=$2) ORDER BY c.ref_id,c.ordinal LIMIT $3 FOR UPDATE OF c) selected WHERE c.workspace=selected.workspace AND c.control_epoch=selected.control_epoch AND c.ref_id=selected.ref_id AND c.ordinal=selected.ordinal",&[&epoch,&now_ms,&remaining]).await.map_err(failed)?;
            tx.commit().await.map_err(failed)?;usize::try_from(count+pending).map_err(failed)
        })
    }
}

impl PgObservationStore {
    pub fn managed_text_expire_pending(&self, now_ms: i64, limit: usize) -> Result<usize> {
        if now_ms < 0 || limit == 0 || limit > 200 {
            return Err(ManagedTextError::Invalid);
        }
        let Some(through) = now_ms.checked_sub(RETENTION_MS).filter(|value| *value >= 0) else {
            return Ok(0);
        };
        let epoch = self.epoch.clone();
        let scopes:Vec<ManagedTextScope>=self.text_run(move|pool|async move{
            let db=pool.get().await.map_err(failed)?;
            db.query("SELECT DISTINCT scope FROM observation_managed_text_ref WHERE control_epoch=$1 AND deadline_ms<=$2 AND state<>'deleted' ORDER BY scope LIMIT $3",&[&epoch,&now_ms,&(limit as i64)]).await.map_err(failed)?.iter().map(|r|serde_json::from_str(&r.get::<_,String>(0)).map_err(failed)).collect()
        })?;
        let mut expired = 0;
        for scope in scopes {
            let preview = self.managed_text_delete_preview(&scope, through, now_ms)?;
            if preview.reference_count > 0 {
                match self.managed_text_delete_apply(&preview) {
                    Ok(_) => expired += 1,
                    Err(ManagedTextError::Stale) => {}
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(expired)
    }
}
