//! ManagedText shares T95's admitted management pool, epoch and observation
//! authority. No SQLite/filesystem fallback and no reference-based authorization.
mod pending;
mod progress;
mod retention;
use super::*;
use hiroute_observation::managed_text::*;
use sha2::{Digest, Sha256};
use std::future::Future;
use tokio_postgres::Transaction;
type Result<T> = std::result::Result<T, ManagedTextError>;
fn failed(_: impl std::fmt::Debug) -> ManagedTextError {
    ManagedTextError::Storage
}
fn signed(value: u64) -> Result<i64> {
    i64::try_from(value).map_err(|_| ManagedTextError::Invalid)
}
fn unsigned(value: i64) -> Result<u64> {
    u64::try_from(value).map_err(failed)
}
pub(crate) fn scope_key(scope: &ManagedTextScope) -> Result<String> {
    if hiroute_domain::WorkspaceId::parse(scope.workspace_id.as_str()).is_err()
        || [&scope.task_id, &scope.run_id]
            .into_iter()
            .any(|id| id.is_empty() || id.len() > 256 || id.chars().any(char::is_control))
    {
        return Err(ManagedTextError::Invalid);
    }
    serde_json::to_string(scope).map_err(failed)
}
pub(crate) fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
impl PgObservationStore {
    fn text_run<T, F, Fut>(&self, run: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(PgPool) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        self.bridge
            .run(None, move |pool| async move { Ok(run(pool).await) })
            .map_err(failed)?
    }
    pub fn managed_text_put(
        &self,
        input: &ManagedTextInput,
        now_ms: i64,
    ) -> Result<ManagedTextRef> {
        let scope = scope_key(&input.scope)?;
        if input.source_event_id.is_empty()
            || input.source_event_id.len() > 256
            || input.source_event_id.chars().any(char::is_control)
            || input.original_created_at_ms < 0
            || input.original_created_at_ms > now_ms
            || input.source_revision > i64::MAX as u64
        {
            return Err(ManagedTextError::Invalid);
        }
        let deadline = input
            .original_created_at_ms
            .checked_add(RETENTION_MS)
            .ok_or(ManagedTextError::Invalid)?;
        let identity = serde_json::to_vec(&(&scope, &input.source_event_id, input.source_revision))
            .map_err(failed)?;
        let id = format!(
            "text-{}",
            self.authority
                .content_blob_digest("managed-text-id/v1", &identity)
        );
        let metadata = serde_json::to_vec(&(
            &identity,
            input.purpose,
            input.original_created_at_ms,
            input
                .import_origin
                .as_ref()
                .map(|r| (&r.opaque_id, r.visibility_generation)),
        ))
        .map_err(failed)?;
        let fingerprint = digest(&metadata);
        let input = input.clone();
        let epoch = self.epoch.clone();
        self.text_run(move|pool|async move{
            let mut db=pool.get().await.map_err(failed)?;let tx=db.transaction().await.map_err(failed)?;
            let (_,cutoff)=lock(&tx,&input.scope,&epoch,&scope).await?;
            if let Some(existing)=load(&tx,&input.scope,&epoch,&id,now_ms).await?{
                let stored:String=tx.query_one("SELECT input_digest FROM observation_managed_text_ref WHERE workspace=$1 AND control_epoch=$2 AND id=$3",&[&input.scope.workspace_id.as_str(),&epoch,&id]).await.map_err(failed)?.get(0);
                if stored!=fingerprint{return Err(ManagedTextError::Conflict)}
                tx.commit().await.map_err(failed)?;return Ok(existing)
            }
            if now_ms>=deadline||input.original_created_at_ms<=cutoff{return Err(ManagedTextError::Unavailable)}
            if let Some(origin)=&input.import_origin{
                let old=checked(&tx,&input.scope,&epoch,origin,now_ms).await?;
                if old.state!=ManagedTextState::Complete||old.original_retention_deadline_ms!=deadline{return Err(ManagedTextError::Unavailable)}
            }
            tx.execute("INSERT INTO observation_managed_text_ref(workspace,control_epoch,id,scope,input_digest,created_ms,deadline_ms,state) VALUES($1,$2,$3,$4,$5,$6,$7,'pending')",&[&input.scope.workspace_id.as_str(),&epoch,&id,&scope,&fingerprint,&input.original_created_at_ms,&deadline]).await.map_err(failed)?;
            let result=load(&tx,&input.scope,&epoch,&id,now_ms).await?.ok_or(ManagedTextError::Storage)?;
            tx.commit().await.map_err(failed)?;Ok(result)
        })
    }
    pub fn managed_text_append(
        &self,
        scope: &ManagedTextScope,
        reference: &ManagedTextRef,
        ordinal: u64,
        bytes: &[u8],
        now_ms: i64,
    ) -> Result<()> {
        if bytes.is_empty() || bytes.len() > CHUNK_BYTES {
            return Err(ManagedTextError::Invalid);
        }
        let ordinal = signed(ordinal)?;
        let scope = scope.clone();
        let reference = reference.clone();
        let bytes = bytes.to_vec();
        let epoch = self.epoch.clone();
        let key = scope_key(&scope)?;
        self.text_run(move|pool|async move{
            let mut db=pool.get().await.map_err(failed)?;let tx=db.transaction().await.map_err(failed)?;
            lock(&tx,&scope,&epoch,&key).await?;let current=checked(&tx,&scope,&epoch,&reference,now_ms).await?;
            let hash=digest(&bytes);
            let pending=pending::admit_append(&tx,scope.workspace_id.as_str(),&epoch,&current.opaque_id,ordinal,&bytes).await?;
            if let Some(row)=tx.query_opt("SELECT digest,body FROM observation_managed_text_chunk WHERE workspace=$1 AND control_epoch=$2 AND ref_id=$3 AND ordinal=$4",&[&scope.workspace_id.as_str(),&epoch,&current.opaque_id,&ordinal]).await.map_err(failed)?{
                if pending{return Err(ManagedTextError::Storage)}
                if row.get::<_,String>(0)!=hash||row.get::<_,Vec<u8>>(1)!=bytes{return Err(ManagedTextError::Conflict)}
                tx.commit().await.map_err(failed)?;return Ok(())
            }
            if current.state!=ManagedTextState::Pending{return Err(ManagedTextError::Conflict)}
            let count:i64=tx.query_one("SELECT chunk_count FROM observation_managed_text_ref WHERE workspace=$1 AND control_epoch=$2 AND id=$3",&[&scope.workspace_id.as_str(),&epoch,&current.opaque_id]).await.map_err(failed)?.get(0);
            if count!=ordinal{return Err(ManagedTextError::Conflict)}
            tx.execute("INSERT INTO observation_managed_text_chunk(workspace,control_epoch,ref_id,ordinal,digest,body) VALUES($1,$2,$3,$4,$5,$6)",&[&scope.workspace_id.as_str(),&epoch,&current.opaque_id,&ordinal,&hash,&bytes]).await.map_err(failed)?;
            if pending {tx.execute("DELETE FROM observation_managed_text_pending_chunk WHERE workspace=$1 AND control_epoch=$2 AND ref_id=$3 AND ordinal=$4",&[&scope.workspace_id.as_str(),&epoch,&current.opaque_id,&ordinal]).await.map_err(failed)?;}
            tx.execute("UPDATE observation_managed_text_ref SET chunk_count=chunk_count+1 WHERE workspace=$1 AND control_epoch=$2 AND id=$3",&[&scope.workspace_id.as_str(),&epoch,&current.opaque_id]).await.map_err(failed)?;
            tx.commit().await.map_err(failed)
        })
    }
    pub fn managed_text_finish(
        &self,
        scope: &ManagedTextScope,
        reference: &ManagedTextRef,
        chunk_count: u64,
        now_ms: i64,
    ) -> Result<ManagedTextRef> {
        let count = signed(chunk_count)?;
        let scope = scope.clone();
        let reference = reference.clone();
        let epoch = self.epoch.clone();
        let key = scope_key(&scope)?;
        self.text_run(move|pool|async move{
            let mut db=pool.get().await.map_err(failed)?;let tx=db.transaction().await.map_err(failed)?;
            lock(&tx,&scope,&epoch,&key).await?;let current=checked(&tx,&scope,&epoch,&reference,now_ms).await?;
            let row=tx.query_one("SELECT r.chunk_count,(SELECT count(*) FROM observation_managed_text_chunk c WHERE c.workspace=r.workspace AND c.control_epoch=r.control_epoch AND c.ref_id=r.id) FROM observation_managed_text_ref r WHERE r.workspace=$1 AND r.control_epoch=$2 AND r.id=$3",&[&scope.workspace_id.as_str(),&epoch,&current.opaque_id]).await.map_err(failed)?;
            let pending:bool=tx.query_one("SELECT EXISTS(SELECT 1 FROM observation_managed_text_pending_chunk WHERE workspace=$1 AND control_epoch=$2 AND ref_id=$3)",&[&scope.workspace_id.as_str(),&epoch,&current.opaque_id]).await.map_err(failed)?.get(0);
            if pending||row.get::<_,i64>(0)!=count||row.get::<_,i64>(1)!=count{return Err(ManagedTextError::Conflict)}
            tx.execute("UPDATE observation_managed_text_ref SET state='complete' WHERE workspace=$1 AND control_epoch=$2 AND id=$3",&[&scope.workspace_id.as_str(),&epoch,&current.opaque_id]).await.map_err(failed)?;
            let result=load(&tx,&scope,&epoch,&current.opaque_id,now_ms).await?.ok_or(ManagedTextError::Storage)?;
            tx.commit().await.map_err(failed)?;Ok(result)
        })
    }
    pub fn managed_text_resolve(
        &self,
        scope: &ManagedTextScope,
        reference: &ManagedTextRef,
        now_ms: i64,
    ) -> Result<ManagedTextRef> {
        if scope != &reference.scope {
            return Err(ManagedTextError::ScopeMismatch);
        }
        scope_key(scope)?;
        let scope = scope.clone();
        let reference = reference.clone();
        let epoch = self.epoch.clone();
        self.text_run(move |pool| async move {
            let mut db = pool.get().await.map_err(failed)?;
            let tx = db.transaction().await.map_err(failed)?;
            let result = load(&tx, &scope, &epoch, &reference.opaque_id, now_ms)
                .await?
                .ok_or(ManagedTextError::Unavailable)?;
            tx.commit().await.map_err(failed)?;
            Ok(result)
        })
    }
    pub fn managed_text_read(
        &self,
        scope: &ManagedTextScope,
        reference: &ManagedTextRef,
        first_chunk: u64,
        max_chunks: usize,
        now_ms: i64,
    ) -> Result<ManagedTextPage> {
        if max_chunks == 0 || max_chunks > PAGE_BYTES / CHUNK_BYTES {
            return Err(ManagedTextError::Invalid);
        }
        let first = signed(first_chunk)?;
        let scope = scope.clone();
        let reference = reference.clone();
        let epoch = self.epoch.clone();
        let key = scope_key(&scope)?;
        self.text_run(move|pool|async move{
            let mut db=pool.get().await.map_err(failed)?;let tx=db.transaction().await.map_err(failed)?;
            // The same scope lock serializes deletion and release. No buffered
            // page can be returned after a deletion that committed before it.
            lock(&tx,&scope,&epoch,&key).await?;let current=checked(&tx,&scope,&epoch,&reference,now_ms).await?;
            let rows=tx.query("SELECT ordinal,digest,body FROM observation_managed_text_chunk WHERE workspace=$1 AND control_epoch=$2 AND ref_id=$3 AND ordinal>=$4 ORDER BY ordinal LIMIT $5",&[&scope.workspace_id.as_str(),&epoch,&current.opaque_id,&first,&((max_chunks+1) as i64)]).await.map_err(failed)?;
            let mut bytes=Vec::new();
            for (index,row) in rows.iter().take(max_chunks).enumerate(){
                let ordinal:i64=row.get(0);let body:Vec<u8>=row.get(2);
                if ordinal!=first+index as i64||body.is_empty()||body.len()>CHUNK_BYTES||digest(&body)!=row.get::<_,String>(1){return Err(ManagedTextError::Storage)}
                bytes.extend_from_slice(&body);
            }
            let next_chunk=rows.get(max_chunks).map(|row|unsigned(row.get::<_,i64>(0))).transpose()?;
            tx.commit().await.map_err(failed)?;Ok(ManagedTextPage{reference:current,bytes,next_chunk})
        })
    }
}
async fn lock(
    tx: &Transaction<'_>,
    scope: &ManagedTextScope,
    epoch: &str,
    key: &str,
) -> Result<(u64, i64)> {
    tx.batch_execute("SET LOCAL synchronous_commit=on")
        .await
        .map_err(failed)?;
    super::ingest::lock(tx, scope.workspace_id.as_str(), epoch)
        .await
        .map_err(failed)?;
    tx.execute("INSERT INTO observation_managed_text_scope(workspace,control_epoch,scope) VALUES($1,$2,$3) ON CONFLICT DO NOTHING",&[&scope.workspace_id.as_str(),&epoch,&key]).await.map_err(failed)?;
    let row=tx.query_one("SELECT generation,deleted_through_ms FROM observation_managed_text_scope WHERE workspace=$1 AND control_epoch=$2 AND scope=$3 FOR UPDATE",&[&scope.workspace_id.as_str(),&epoch,&key]).await.map_err(failed)?;
    Ok((unsigned(row.get(0))?, row.get(1)))
}
async fn load(
    tx: &Transaction<'_>,
    scope: &ManagedTextScope,
    epoch: &str,
    id: &str,
    now_ms: i64,
) -> Result<Option<ManagedTextRef>> {
    if now_ms < 0 || id.is_empty() || id.len() > 256 || id.chars().any(char::is_control) {
        return Err(ManagedTextError::Invalid);
    }
    let key = scope_key(scope)?;
    let row=tx.query_opt("SELECT r.state,r.deadline_ms,s.generation FROM observation_managed_text_ref r JOIN observation_managed_text_scope s USING(workspace,control_epoch,scope) WHERE r.workspace=$1 AND r.control_epoch=$2 AND r.id=$3 AND r.scope=$4",&[&scope.workspace_id.as_str(),&epoch,&id,&key]).await.map_err(failed)?;
    row.map(|row| {
        let deadline: i64 = row.get(1);
        let state = match row.get::<_, String>(0).as_str() {
            _ if now_ms >= deadline => ManagedTextState::Expired,
            "deleted" => ManagedTextState::Deleted,
            "pending" => ManagedTextState::Pending,
            "complete" => ManagedTextState::Complete,
            _ => return Err(ManagedTextError::Storage),
        };
        Ok(ManagedTextRef {
            opaque_id: id.into(),
            scope: scope.clone(),
            visibility_generation: unsigned(row.get(2))?,
            original_retention_deadline_ms: deadline,
            state,
        })
    })
    .transpose()
}
async fn checked(
    tx: &Transaction<'_>,
    scope: &ManagedTextScope,
    epoch: &str,
    reference: &ManagedTextRef,
    now_ms: i64,
) -> Result<ManagedTextRef> {
    if scope != &reference.scope {
        return Err(ManagedTextError::ScopeMismatch);
    }
    let current = load(tx, scope, epoch, &reference.opaque_id, now_ms)
        .await?
        .ok_or(ManagedTextError::Unavailable)?;
    if matches!(
        current.state,
        ManagedTextState::Deleted | ManagedTextState::Expired | ManagedTextState::Missing
    ) {
        return Err(ManagedTextError::Unavailable);
    }
    if current.visibility_generation != reference.visibility_generation {
        return Err(ManagedTextError::Stale);
    }
    Ok(current)
}

pub(crate) async fn validate(
    client: &impl deadpool_postgres::GenericClient,
    schema: &str,
    allow_absent: bool,
) -> std::result::Result<(), PgError> {
    let tables = [
        (
            "observation_managed_text_scope",
            vec![
                "workspace",
                "control_epoch",
                "scope",
                "generation",
                "deleted_through_ms",
            ],
        ),
        (
            "observation_managed_text_ref",
            vec![
                "workspace",
                "control_epoch",
                "id",
                "scope",
                "input_digest",
                "created_ms",
                "deadline_ms",
                "state",
                "chunk_count",
            ],
        ),
        (
            "observation_managed_text_chunk",
            vec![
                "workspace",
                "control_epoch",
                "ref_id",
                "ordinal",
                "digest",
                "body",
            ],
        ),
        (
            "observation_managed_text_delete_job",
            vec![
                "workspace",
                "control_epoch",
                "scope",
                "generation",
                "through_ms",
                "hidden_count",
                "native_gc_pending",
            ],
        ),
    ];
    let names = tables.iter().map(|(name, _)| *name).collect::<Vec<_>>();
    let row=client.query_one("SELECT count(*),count(*) FILTER(WHERE c.relkind='r') FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname=$1 AND c.relname=ANY($2::text[]::name[])",&[&schema,&names]).await.map_err(PgError::database)?;
    if row.get::<_, i64>(0) == 0 && allow_absent {
        let extras:bool=client.query_one("SELECT EXISTS(SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname=$1 AND c.relname IN('observation_managed_text_pending_chunk','observation_managed_text_progress','observation_managed_text_progress_block','observation_managed_text_progress_clock'))",&[&schema]).await.map_err(PgError::database)?.get(0);
        return if extras { Err(PgError::Schema) } else { Ok(()) };
    }
    if row.get::<_, i64>(0) != tables.len() as i64 || row.get::<_, i64>(1) != tables.len() as i64 {
        return Err(PgError::Schema);
    }
    let additional = [
        (
            "observation_managed_text_pending_chunk",
            vec![
                "workspace",
                "control_epoch",
                "ref_id",
                "ordinal",
                "digest",
                "expected_size",
                "provisional_body",
            ],
        ),
        (
            "observation_managed_text_progress",
            vec![
                "workspace",
                "control_epoch",
                "scope",
                "created_ms",
                "segment",
                "head",
                "tail",
            ],
        ),
        (
            "observation_managed_text_progress_block",
            vec![
                "workspace",
                "control_epoch",
                "scope",
                "segment",
                "start_byte",
                "end_byte",
                "body",
                "digest",
                "order_seq",
            ],
        ),
        (
            "observation_managed_text_progress_clock",
            vec!["singleton", "next_order_seq"],
        ),
    ];
    let extra_names = additional.iter().map(|(name, _)| *name).collect::<Vec<_>>();
    let extra=client.query_one("SELECT count(*),count(*) FILTER(WHERE c.relkind='r') FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname=$1 AND c.relname=ANY($2::text[]::name[])",&[&schema,&extra_names]).await.map_err(PgError::database)?;
    if !(allow_absent && extra.get::<_, i64>(0) == 0)
        && (extra.get::<_, i64>(0) != additional.len() as i64
            || extra.get::<_, i64>(1) != additional.len() as i64)
    {
        return Err(PgError::Schema);
    }
    for (table, columns) in additional.iter().filter(|_| extra.get::<_, i64>(0) > 0) {
        let present=client.query("SELECT column_name FROM information_schema.columns WHERE table_schema=$1 AND table_name=$2",&[&schema,table]).await.map_err(PgError::database)?.iter().map(|r|r.get::<_,String>(0)).collect::<std::collections::BTreeSet<_>>();
        if columns.iter().any(|column| !present.contains(*column)) {
            return Err(PgError::Schema);
        }
    }
    for (table, columns) in tables {
        let present=client.query("SELECT column_name FROM information_schema.columns WHERE table_schema=$1 AND table_name=$2",&[&schema,&table]).await.map_err(PgError::database)?.iter().map(|r|r.get::<_,String>(0)).collect::<std::collections::BTreeSet<_>>();
        if columns.iter().any(|column| !present.contains(*column)) {
            return Err(PgError::Schema);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
