//! Bounded PostgreSQL text blocks share Local's Unicode offset semantics.
use super::*;
use hiroute_domain::*;
use hiroute_observation::text_index::original_offset;
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    binding: String,
    visibility: i64,
    watermark: i64,
    request_watermark: i64,
    content: i64,
    ordinal: i64,
    position: usize,
}
fn validate(
    r: &ObservationReaderContext,
    q: &ObservationSearchQueryV2,
    now: i64,
) -> Result<(), Error> {
    r.check(now, true, true)?;
    if q.keyword.trim().is_empty()
        || q.keyword.len() > 256
        || q.from_ms < 0
        || q.from_ms >= q.to_ms
        || q.limit == 0
        || q.limit > 200
        || [
            &q.session_id,
            &q.agent_id,
            &q.plan_id,
            &q.native_model,
            &q.outcome,
        ]
        .into_iter()
        .flatten()
        .any(|s| s.is_empty() || s.len() > 256 || s.chars().any(char::is_control))
    {
        return Err(Error::InvalidQuery);
    }
    Ok(())
}
fn anchor(row: &tokio_postgres::Row, found: usize) -> Result<ObservationTextAnchorV2, Error> {
    let original =
        original_offset(&row.get::<_, Vec<u8>>("offsets"), found).ok_or(Error::Corrupt)?;
    let link = row
        .get::<_, Option<String>>("link")
        .map(|s| decode::<RunObservationLink>(&s))
        .transpose()?;
    let page: ObservationContentPageV2 = decode(&row.get::<_, String>("page"))?;
    Ok(ObservationTextAnchorV2 {
        session_id: row.get("session_id"),
        request_id: row.get("request_id"),
        native_turn_id: link.and_then(|l| l.native_turn_id),
        message_occurrence_id: page.message_occurrence_id,
        content_id: page.content_id,
        original_text_offset: u64::try_from(row.get::<_, i64>("search_start")).map_err(storage)?
            + original,
        match_kind: "literal_text".into(),
    })
}
// The directory window is materialized before expensive body/filter work. Empty
// or unauthorized windows still advance the cursor without leaking a gap.

impl PgObservationStore {
    pub(super) fn text_search(
        &self,
        reader: &ObservationReaderContext,
        q: &ObservationSearchQueryV2,
        now: i64,
    ) -> Result<ObservationSearchPageV2, Error> {
        validate(reader, q, now)?;
        self.check_workspace(reader.workspace())?;
        let r = reader.clone();
        let q = q.clone();
        let epoch = self.epoch.clone();
        let authority = self.authority.clone();
        self.bridge.run(read_deadline(&r),move|pool|async move {
            let mut db=pool.get_fast().await.map_err(storage)?;let tx=db.build_transaction().isolation_level(tokio_postgres::IsolationLevel::RepeatableRead).read_only(true).start().await.map_err(storage)?;
            let visibility=visibility(&tx,r.workspace().as_str(),&epoch).await?;let from=q.from_ms.max(now.saturating_sub(hiroute_observation::managed_text::RETENTION_MS).saturating_add(1));let mut normalized=q.clone();normalized.cursor=None;normalized.keyword=q.keyword.trim().to_lowercase();
            let binding=CanonicalDigest::of(&("pg-text-search/v1",r.binding()?,&epoch,&normalized)).map_err(storage)?.to_string();
            let mut cursor=if let Some(c)=&q.cursor{let c:Cursor=decode_cursor(&authority,c)?;if c.binding!=binding||c.visibility!=visibility{return Err(Error::StalePreview)}c}else{Cursor{binding,visibility,watermark:tx.query_one("SELECT COALESCE(MAX(id),0) FROM observation_query_content WHERE workspace=$1 AND control_epoch=$2",&[&r.workspace().as_str(),&epoch]).await.map_err(storage)?.get(0),request_watermark:request_watermark(&tx,r.workspace().as_str(),&epoch).await?,content:0,ordinal:0,position:0}};
            let window:i64=tx.query_one("SELECT COALESCE(MAX(id),$4) FROM(SELECT id FROM observation_query_content WHERE workspace=$1 AND control_epoch=$2 AND id>=$3 AND id<=$4 ORDER BY id LIMIT 256) bounded",&[&r.workspace().as_str(),&epoch,&cursor.content,&cursor.watermark]).await.map_err(storage)?.get(0);
            let runs=r.allowed_runs().map(|r|r.iter().cloned().collect::<Vec<_>>());
            let cte=native_turns::scoped_cte("$5", "$6", Some("$8"), "$10");
            let sql=cte+", "+&format!(include_str!("search/candidates.sql"),visible_content=capture_storage::visible_content_sql("r","c","$7"));
            let rows=tx.query(&sql,&[&r.workspace().as_str(),&epoch,&cursor.content,&cursor.watermark,&from,&q.to_ms,&now,&cursor.request_watermark,&q.session_id,&runs,&q.agent_id,&q.plan_id,&q.native_model,&q.outcome,&q.only_model_switch,&cursor.ordinal]).await.map_err(storage)?;
            let mut hits=Vec::new();let mut bytes=0;let mut more=false;let mut budget_exhausted=false;
            'blocks:for row in rows.iter().take(8){
                let id:i64=row.get("id");let ordinal:i64=row.get("ordinal");let text:String=row.get("folded");let offsets:Vec<u8>=row.get("offsets");
                if bytes+text.len()+offsets.len()>8*1024*1024 {more=true;budget_exhausted=true;break}
                bytes+=text.len()+offsets.len();let mut position=if cursor.content==id&&cursor.ordinal==ordinal{cursor.position}else{0};
                if !text.is_char_boundary(position){return Err(Error::StalePreview)}
                while let Some(relative)=text[position..].find(&normalized.keyword){
                    let found=position+relative;position=found+text[found..].chars().next().ok_or(Error::Corrupt)?.len_utf8();
                    cursor.content=id;cursor.ordinal=ordinal;cursor.position=position;
                    let end=original_offset(&offsets,found+normalized.keyword.len()).ok_or(Error::Corrupt)?+u64::try_from(row.get::<_,i64>("search_start")).map_err(storage)?;
                    if ordinal>0&&end<=u64::try_from(row.get::<_,i64>("start_byte")).map_err(storage)?{continue}
                    hits.push(anchor(row,found)?);
                    if hits.len()==usize::from(q.limit){more=true;break 'blocks}
                }
                cursor.content=id;cursor.ordinal=ordinal+1;cursor.position=0;
            }
            if !more {
                if rows.len()>8{more=true;budget_exhausted=true}else{cursor.content=window.saturating_add(1);cursor.ordinal=0;cursor.position=0;more=window<cursor.watermark;budget_exhausted|=more;}
            }
            tx.commit().await.map_err(storage)?;check_visibility(&db,r.workspace().as_str(),&epoch,visibility).await?;r.check(now,true,true)?;
            Ok(ObservationSearchPageV2{hits,next_cursor:more.then(||encode_cursor(&authority,&cursor)).transpose()?,index_partial:false,budget_exhausted})
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_single_epoch_session_cursor_keeps_its_shape() {
        let original =
            serde_json::json!({"binding":"query","visibility":1,"last_at":2,"last_id":"session"});
        let cursor: SessionCursor = serde_json::from_value(original.clone()).unwrap();
        assert_eq!(serde_json::to_value(cursor).unwrap(), original);
    }

    #[test]
    fn search_validation_retains_content_permission_and_query_bounds() {
        let workspace = WorkspaceId::default();
        let allowed = ObservationReaderContext::local_user(
            workspace.clone(),
            "search".into(),
            1,
            10_000,
            true,
            true,
        )
        .unwrap();
        let denied = ObservationReaderContext::local_user(
            workspace,
            "search".into(),
            1,
            10_000,
            false,
            false,
        )
        .unwrap();
        let q = ObservationSearchQueryV2 {
            from_ms: 1,
            to_ms: 100,
            session_id: None,
            keyword: "needle".into(),
            limit: 1,
            cursor: None,
            agent_id: None,
            plan_id: None,
            native_model: None,
            outcome: None,
            only_model_switch: false,
        };
        assert_eq!(validate(&allowed, &q, 10), Ok(()));
        assert_eq!(validate(&denied, &q, 10), Err(Error::Unauthorized));
        for invalid in [
            ObservationSearchQueryV2 {
                keyword: " ".into(),
                ..q.clone()
            },
            ObservationSearchQueryV2 {
                limit: 201,
                ..q.clone()
            },
            ObservationSearchQueryV2 {
                session_id: Some("session\n".into()),
                ..q.clone()
            },
            ObservationSearchQueryV2 { from_ms: 100, ..q },
        ] {
            assert_eq!(validate(&allowed, &invalid, 10), Err(Error::InvalidQuery));
        }
    }
}
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionCursor {
    binding: String,
    visibility: i64,
    last_at: i64,
    last_id: String,
}
impl PgObservationStore {
    pub(super) fn session_search(
        &self,
        reader: &ObservationReaderContext,
        q: &ObservationSearchQueryV2,
        now: i64,
    ) -> Result<ObservationSessionSearchPageV1, Error> {
        validate(reader, q, now)?;
        self.check_workspace(reader.workspace())?;
        let r = reader.clone();
        let q = q.clone();
        let epoch = self.epoch.clone();
        let authority = self.authority.clone();
        self.bridge.run(read_deadline(&r),move|pool|async move {
            let mut db=pool.get_fast().await.map_err(storage)?;let tx=db.build_transaction().isolation_level(tokio_postgres::IsolationLevel::RepeatableRead).read_only(true).start().await.map_err(storage)?;
            let visibility=visibility(&tx,r.workspace().as_str(),&epoch).await?;let from=q.from_ms.max(now.saturating_sub(hiroute_observation::managed_text::RETENTION_MS).saturating_add(1));let mut normalized=q.clone();normalized.cursor=None;normalized.keyword=q.keyword.trim().to_lowercase();
            let binding=CanonicalDigest::of(&("pg-session-search/v1",r.binding()?,&epoch,&normalized)).map_err(storage)?.to_string();
            let mut cursor=if let Some(c)=&q.cursor{let c:SessionCursor=decode_cursor(&authority,c)?;if c.binding!=binding||c.visibility!=visibility{return Err(Error::StalePreview)}c}else{SessionCursor{binding,visibility,last_at:i64::MAX,last_id:String::new()}};
            let size=normalized.keyword.chars().count().min(3);let grams=hiroute_observation::text_index::literal_search_grams(&normalized.keyword,size..=size).into_iter().map(str::to_owned).collect::<Vec<_>>();
            let runs=r.allowed_runs().map(|r|r.iter().cloned().collect::<Vec<_>>());
            // GIN narrows literal candidates before matching current authorized
            // requests. Select the latest matching request once per session.
            let cte=native_turns::scoped_cte("$5", "$6", None, "$9");
            let sql=cte+", "+&format!(include_str!("search/sessions.sql"),visible_content=capture_storage::visible_content_sql("r","c","$7"));
            let rows=tx.query(&sql,&[&r.workspace().as_str(),&epoch,&grams,&normalized.keyword,&from,&q.to_ms,&now,&q.session_id,&runs,&q.agent_id,&q.plan_id,&q.native_model,&q.outcome,&q.only_model_switch,&cursor.last_at,&cursor.last_id,&(i64::from(q.limit)+1)]).await.map_err(storage)?;
            let more=rows.len()>usize::from(q.limit);let page=&rows[..rows.len().min(usize::from(q.limit))];let mut hits=Vec::with_capacity(page.len());
            if !page.is_empty() {
                let mut req_ids: Vec<&str> = Vec::with_capacity(page.len());
                let mut content_ids: Vec<&str> = Vec::with_capacity(page.len());
                let mut ordinals: Vec<i64> = Vec::with_capacity(page.len());
                for row in page {
                    req_ids.push(row.get("request_id"));
                    content_ids.push(row.get("content_id"));
                    ordinals.push(row.get("ordinal"));
                }
                let block_stmt = tx
                    .prepare_cached(
                        "SELECT b.folded,b.offsets,b.search_start,r.session_id,r.request_id,c.page,
                                CASE WHEN NOT l.conflicted THEN l.body END AS link
                         FROM unnest($3::text[],$4::text[],$5::bigint[]) WITH ORDINALITY AS k(request_id,content_id,ordinal,ord)
                         JOIN observation_query_content_chunk b
                           ON b.workspace=$1 AND b.control_epoch=$2
                          AND b.request_id=k.request_id AND b.content_id=k.content_id AND b.ordinal=k.ordinal
                         JOIN observation_query_content c
                           ON c.workspace=b.workspace AND c.control_epoch=b.control_epoch
                          AND c.request_id=b.request_id AND c.content_id=b.content_id
                         JOIN observation_query_request r
                           ON r.workspace=b.workspace AND r.control_epoch=b.control_epoch
                          AND r.request_id=b.request_id
                         LEFT JOIN observation_query_relation l
                           ON l.workspace=b.workspace AND l.control_epoch=b.control_epoch
                          AND l.request_id=b.request_id
                         ORDER BY k.ord",
                    )
                    .await
                    .map_err(storage)?;
                let blocks = tx
                    .query(
                        &block_stmt,
                        &[&r.workspace().as_str(), &epoch, &req_ids, &content_ids, &ordinals],
                    )
                    .await
                    .map_err(storage)?;
                if blocks.len() != page.len() {
                    return Err(Error::Corrupt);
                }
                for (row, block) in page.iter().zip(blocks.iter()) {
                    let folded: String = block.get("folded");
                    let found = folded.find(&normalized.keyword).ok_or(Error::Corrupt)?;
                    hits.push(anchor(block, found)?);
                    cursor.last_at = row.get("started_at_ms");
                    cursor.last_id = row.get("session_id");
                }
            }
            tx.commit().await.map_err(storage)?;check_visibility(&db,r.workspace().as_str(),&epoch,visibility).await?;r.check(now,true,true)?;
            Ok(ObservationSessionSearchPageV1{hits,next_cursor:more.then(||encode_cursor(&authority,&cursor)).transpose()?,index_partial:false})
        })
    }
}
