//! Catalog and ancestry preserve authentic Tier 2 occurrence identities. A text
//! blob alone cannot invent message ordinals, transcript roots or input proof.
use super::*;
use hiroute_domain::*;
use std::collections::BTreeSet;

pub(super) fn identifier(s: &str) -> bool {
    !s.is_empty() && s.len() <= 256 && !s.chars().any(char::is_control)
}
impl PgPool {
    /// Authenticated Tier 2 receiver seam; replay must carry identical metadata.
    pub async fn put_observation_catalog_entry(
        &self,
        workspace: &WorkspaceId,
        epoch: &str,
        entry: &ObservationCatalogEntryV2,
    ) -> Result<(), Error> {
        if ![
            epoch,
            &entry.content_id,
            &entry.message_occurrence_id,
            &entry.role,
            &entry.kind,
            &entry.direction,
            &entry.fork_id,
            &entry.media_type,
            &entry.state,
        ]
        .into_iter()
        .all(identifier)
        {
            return Err(Error::InvalidQuery);
        }
        let mut db = self.get().await.map_err(storage)?;
        let tx = db.transaction().await.map_err(storage)?;
        super::tier2_write::put_catalog(&tx, workspace, epoch, entry).await?;
        tx.commit().await.map_err(storage)
    }
    pub async fn put_observation_transcript_root(
        &self,
        workspace: &WorkspaceId,
        epoch: &str,
        root: &ObservationTranscriptRootV2,
        parent_root: Option<&str>,
        occurred_at_ms: i64,
    ) -> Result<(), Error> {
        if occurred_at_ms < 0
            || ![
                epoch,
                &root.transcript_root,
                &root.fork_id,
                &root.direction,
                &root.state,
            ]
            .into_iter()
            .all(identifier)
            || parent_root.is_some_and(|s| !identifier(s))
        {
            return Err(Error::InvalidQuery);
        }
        let mut db = self.get().await.map_err(storage)?;
        let tx = db.transaction().await.map_err(storage)?;
        super::tier2_write::put_transcript(
            &tx,
            workspace,
            epoch,
            root,
            parent_root,
            occurred_at_ms,
        )
        .await?;
        tx.commit().await.map_err(storage)
    }
}
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    binding: String,
    visibility: i64,
    watermark: i64,
    after: Option<(String, String, u64, u64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    input_anchor: Option<ObservationInputAnchorV1>,
}
impl PgObservationStore {
    pub(super) fn catalog(
        &self,
        reader: &ObservationReaderContext,
        q: &ObservationCatalogQueryV2,
        now: i64,
    ) -> Result<ObservationCatalogPageV2, Error> {
        reader.check(now, true, false)?;
        if q.limit == 0 || q.limit > 200 {
            return Err(Error::InvalidQuery);
        }
        let r = reader.clone();
        let q = q.clone();
        let current = self.epoch.clone();
        let bound = self.read_workspace.clone();
        let authority = self.authority.clone();
        self.bridge.run(read_deadline(&r),move|pool|async move {
            let mut db=pool.get().await.map_err(storage)?;
            let tx=db.build_transaction().isolation_level(tokio_postgres::IsolationLevel::RepeatableRead).read_only(true).start().await.map_err(storage)?;
            let target=recovery::target(&tx,bound.as_ref(),&r,&current,&q.request_id,true).await?;
            let epoch=target.epoch.clone();
            let retention_cutoff=capture_storage::cutoff(&tx,r.workspace().as_str(),&epoch,now).await?;
            queries::authorize(&tx,&r,&epoch,q.request_id.as_str(),now).await?;
            let visibility=visibility(&tx,r.workspace().as_str(),&epoch).await?;
            let mut normalized=q.clone();normalized.cursor=None;
            let binding=CanonicalDigest::of(&("pg-catalog/v1",r.binding()?,&epoch,normalized)).map_err(storage)?.to_string();
            let (input_anchor, anchor_partial) = if q.include_semantic_metadata {
                input_anchor::read(&tx, &r, bound.as_ref(), &current, &epoch, &q.request_id, now, retention_cutoff).await?
            } else {
                (None, false)
            };
            let mut cursor=if let Some(c)=&q.cursor{let c:Cursor=decode_cursor(&authority,c)?;if c.binding!=binding||c.visibility!=visibility||c.input_anchor!=input_anchor{return Err(Error::StalePreview)}c}else{Cursor{binding,visibility,watermark:tx.query_one("SELECT COALESCE(MAX(id),0) FROM observation_query_content WHERE workspace=$1 AND control_epoch=$2",&[&r.workspace().as_str(),&epoch]).await.map_err(storage)?.get(0),after:None,input_anchor:input_anchor.clone()}};
            let after=cursor.after.clone().unwrap_or_default();
            let rows=tx.query("SELECT c.catalog FROM observation_query_content c JOIN observation_query_request r USING(workspace,control_epoch,request_id) WHERE c.workspace=$1 AND c.control_epoch=$2 AND c.request_id=$3 AND c.catalog IS NOT NULL AND c.expires_at_ms>$4 AND r.started_at_ms>$5 AND c.id<=$6 AND (NOT $7 OR (c.catalog::jsonb->>'direction',c.catalog::jsonb->>'fork_id',(c.catalog::jsonb->>'message_ordinal')::numeric,(c.catalog::jsonb->>'part_ordinal')::numeric)>($8,$9,$10::text::numeric,$11::text::numeric)) ORDER BY c.catalog::jsonb->>'direction',c.catalog::jsonb->>'fork_id',(c.catalog::jsonb->>'message_ordinal')::numeric,(c.catalog::jsonb->>'part_ordinal')::numeric LIMIT $12",&[&r.workspace().as_str(),&epoch,&q.request_id.as_str(),&now,&retention_cutoff,&cursor.watermark,&cursor.after.is_some(),&after.0,&after.1,&after.2.to_string(),&after.3.to_string(),&(i64::from(q.limit)+1)]).await.map_err(storage)?;
            let more=rows.len()>usize::from(q.limit);let mut contents=Vec::new();
            for row in rows.into_iter().take(usize::from(q.limit)) {let mut e:ObservationCatalogEntryV2=decode(&row.get::<_,String>(0))?;cursor.after=Some((e.direction.clone(),e.fork_id.clone(),e.message_ordinal,e.part_ordinal));if !q.include_semantic_metadata{e.attempt_id=None;e.capture=None;}contents.push(e);}
            let roots=tx.query("SELECT t.root FROM observation_query_transcript t JOIN observation_query_request r USING(workspace,control_epoch,request_id) LEFT JOIN observation_tier2_capture f ON (f.workspace,f.control_epoch,f.request_id,f.direction,f.fork_id)=(t.workspace,t.control_epoch,t.request_id,t.root::jsonb->>'direction',t.root::jsonb->>'fork_id') WHERE t.workspace=$1 AND t.control_epoch=$2 AND t.request_id=$3 AND r.started_at_ms>$4 AND (f.expires_at_ms IS NULL OR f.expires_at_ms>$5) ORDER BY t.transcript_root LIMIT 33",&[&r.workspace().as_str(),&epoch,&q.request_id.as_str(),&retention_cutoff,&now]).await.map_err(storage)?;
            let content_completeness = content_state::catalog(
                &tx, r.workspace().as_str(), &epoch, q.request_id.as_str(), &current,
                now,
            ).await?;
            let roots_partial = anchor_partial || roots.len() > 32 || content_completeness == Some(ContentCompleteness::Partial);
            let transcript_roots=roots.into_iter().take(32).map(|r|decode::<ObservationTranscriptRootV2>(&r.get::<_,String>(0)).map(|r|r.transcript_root)).collect::<Result<Vec<_>,_>>()?;
            let input_selection=if q.include_input_selection {
                let row=tx.query_opt("SELECT jsonb_agg(f)::text FROM observation_query_request r CROSS JOIN LATERAL jsonb_array_elements(r.timeline_facts::jsonb) f WHERE r.workspace=$1 AND r.control_epoch=$2 AND r.request_id=$3 AND r.started_at_ms>$4 AND jsonb_array_length(r.timeline_facts::jsonb)<=128 AND f->'fact'->>'kind'='request_input_selection' AND octet_length(f::text)<=65536 AND NOT EXISTS(SELECT 1 FROM observation_query_tombstone t WHERE t.workspace=r.workspace AND t.control_epoch=r.control_epoch AND t.request_id=r.request_id)",&[&r.workspace().as_str(),&epoch,&q.request_id.as_str(),&retention_cutoff]).await.map_err(storage)?;
                row.and_then(|row|row.get::<_,Option<String>>(0)).and_then(|body|decode::<Vec<ExecutionFactEnvelopeV1>>(&body).ok()).filter(|facts|facts.len()==1).and_then(|mut facts|{let f=facts.pop()?;if f.validate_persisted_contract().is_err()||f.correlation.workspace_id!=*r.workspace()||f.correlation.request_id!=q.request_id{return None}match f.fact{ExecutionFactV1::RequestInputSelection(selection)=>Some(selection),_=>None}})
            }else{None};
            tx.commit().await.map_err(storage)?;check_visibility(&db,r.workspace().as_str(),&epoch,visibility).await?;recovery::check(&db,r.workspace(),&current,&target).await?;
            Ok(ObservationCatalogPageV2{contents,next_cursor:more.then(||encode_cursor(&authority,&cursor)).transpose()?,transcript_roots,roots_partial,content_completeness,input_selection,input_anchor})
        })
    }
    pub(super) fn ancestry(
        &self,
        reader: &ObservationReaderContext,
        q: &ObservationAncestryQueryV2,
        now: i64,
    ) -> Result<ObservationAncestryV2, Error> {
        reader.check(now, true, false)?;
        if !identifier(&q.transcript_root) {
            return Err(Error::InvalidQuery);
        }
        let r = reader.clone();
        let q = q.clone();
        let current = self.epoch.clone();
        let bound = self.read_workspace.clone();
        self.bridge.run(read_deadline(&r),move|pool|async move {
            let mut db=pool.get().await.map_err(storage)?;let tx=db.build_transaction().isolation_level(tokio_postgres::IsolationLevel::RepeatableRead).read_only(true).start().await.map_err(storage)?;
            let target=recovery::target(&tx,bound.as_ref(),&r,&current,&q.request_id,true).await?;
            let epoch=target.epoch.clone();
            let retention_cutoff=capture_storage::cutoff(&tx,r.workspace().as_str(),&epoch,now).await?;
            queries::authorize(&tx,&r,&epoch,q.request_id.as_str(),now).await?;
            let visibility=visibility(&tx,r.workspace().as_str(),&epoch).await?;
            let session=tx.query_opt("SELECT session_id FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND started_at_ms>$4",&[&r.workspace().as_str(),&epoch,&q.request_id.as_str(),&retention_cutoff]).await.map_err(storage)?.ok_or(Error::Unavailable)?.get::<_,String>(0);
            let mut next=Some(q.transcript_root);let mut visited=BTreeSet::new();let mut roots=Vec::new();let mut gap=None;
            while let Some(root)=next.take(){
                if !visited.insert(root.clone()){gap=Some("cycle".into());break}
                if roots.len()==32 {gap=Some("depth_budget".into());break}
                let row=tx.query_opt("SELECT t.root,t.parent_root FROM observation_query_transcript t JOIN observation_query_request r USING(workspace,control_epoch,request_id) LEFT JOIN observation_tier2_capture f ON (f.workspace,f.control_epoch,f.request_id,f.direction,f.fork_id)=(t.workspace,t.control_epoch,t.request_id,t.root::jsonb->>'direction',t.root::jsonb->>'fork_id') WHERE t.workspace=$1 AND t.control_epoch=$2 AND t.transcript_root=$3 AND r.session_id=$4 AND r.started_at_ms>$5 AND (f.expires_at_ms IS NULL OR f.expires_at_ms>$6)",&[&r.workspace().as_str(),&epoch,&root,&session,&retention_cutoff,&now]).await.map_err(storage)?;
                let Some(row)=row else{gap=Some("history_unavailable".into());break};
                let root:ObservationTranscriptRootV2=decode(&row.get::<_,String>(0))?;
                if roots.is_empty()&&root.request_id!=q.request_id{return Err(Error::InvalidQuery)}
                let linked=recovery::target(&tx,bound.as_ref(),&r,&current,&root.request_id,true).await;
                if !matches!(linked,Ok(ref value) if value.epoch==epoch) || queries::authorize(&tx,&r,&epoch,root.request_id.as_str(),now).await.is_err(){gap=Some("history_unavailable".into());break}
                roots.push(root);next=row.get(1);
            }
            tx.commit().await.map_err(storage)?;check_visibility(&db,r.workspace().as_str(),&epoch,visibility).await?;recovery::check(&db,r.workspace(),&current,&target).await?;Ok(ObservationAncestryV2{roots,gap})
        })
    }
}
impl PgPool {
    /// Complete legacy message metadata from the authenticated content receiver.
    /// Bytes already live in the PG content chunks and must not be copied here.
    pub async fn put_observation_legacy_message_metadata(
        &self,
        workspace: &WorkspaceId,
        epoch: &str,
        message: &StoredMessageV1,
    ) -> Result<(), Error> {
        if !message.bytes.is_empty() {
            return Err(Error::InvalidQuery);
        }
        let mut db = self.get().await.map_err(storage)?;
        let tx = db.transaction().await.map_err(storage)?;
        super::tier2_write::put_message(&tx, workspace, epoch, message).await?;
        tx.commit().await.map_err(storage)
    }
}
