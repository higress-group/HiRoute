//! Existing CLI reads over bounded, committed PostgreSQL session and receipt projections.
use super::*;
use hiroute_domain::*;
use hiroute_observation::receipt;
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};
const MAX: usize = 200;
// V1 query ports have no caller-supplied clock. Keep a single time across the
// session status, search and message reads in the same snapshot.
const NOW_SQL: &str = "(floor(extract(epoch FROM transaction_timestamp()) * 1000)::bigint)";
mod details;
mod list;

fn parsed<T: serde::de::DeserializeOwned>(value: &str) -> Result<T, Error> {
    decode(&serde_json::to_string(value).map_err(storage)?)
}
async fn summary(
    tx: &deadpool_postgres::Transaction<'_>,
    workspace: &WorkspaceId,
    epoch: &str,
    id: &SessionId,
) -> Result<SessionSummaryV1, Error> {
    let row=tx.query_opt("SELECT agent_id,correlation,started_at_ms,updated_at_ms,facts_completeness,content_completeness,tombstone_reason FROM observation_query_legacy_session WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3",&[&workspace.as_str(),&epoch,&id.as_str()]).await.map_err(storage)?.ok_or(Error::NotFound)?;
    let stored_content: String = row.try_get(5).map_err(storage)?;
    let counts = tx
        .query_one(
            &format!(
                "SELECT count(*),count(DISTINCT turn_id),{session_state}
                 FROM (SELECT r.turn_id, CASE WHEN $4::text IN ('deleted','expired') THEN $4
                                              ELSE {request_state} END AS content_state
                       FROM observation_query_request r
                       WHERE r.workspace=$1 AND r.control_epoch=$2 AND r.session_id=$3) states",
                request_state = content_state::read_sql("r", "FALSE", NOW_SQL),
                session_state = content_state::SESSION_SQL,
            ),
            &[&workspace.as_str(), &epoch, &id.as_str(), &stored_content],
        )
        .await
        .map_err(storage)?;
    let models=tx.query_one("SELECT COUNT(*),COALESCE(bool_or(models>1),false) FROM(SELECT a.request_id,COUNT(DISTINCT a.model) AS models FROM observation_query_attempt_model a JOIN observation_query_request r USING(workspace,control_epoch,request_id) WHERE a.workspace=$1 AND a.control_epoch=$2 AND r.session_id=$3 AND a.model<>'' GROUP BY a.request_id) witnessed",&[&workspace.as_str(),&epoch,&id.as_str()]).await.map_err(storage)?;
    let updated: i64 = row.try_get(3).map_err(storage)?;
    let content = if matches!(stored_content.as_str(), "deleted" | "expired") {
        stored_content
    } else {
        counts.try_get(2).map_err(storage)?
    };
    Ok(SessionSummaryV1 {
        session_id: id.clone(),
        agent_id: row.try_get(0).map_err(storage)?,
        correlation_provenance: parsed(&row.try_get::<_, String>(1).map_err(storage)?)?,
        started_at_ms: row.try_get(2).map_err(storage)?,
        updated_at_ms: updated,
        retention_deadline_ms: updated
            .checked_add(hiroute_observation::managed_text::RETENTION_MS)
            .ok_or(Error::Corrupt)?,
        turn_count: u64::try_from(counts.try_get::<_, i64>(1).map_err(storage)?)
            .map_err(storage)?,
        request_count: u64::try_from(counts.try_get::<_, i64>(0).map_err(storage)?)
            .map_err(storage)?,
        model_switch: (models.try_get::<_, i64>(0).map_err(storage)? > 0)
            .then_some(models.try_get::<_, bool>(1).map_err(storage)?),
        facts_completeness: parsed(&row.try_get::<_, String>(4).map_err(storage)?)?,
        content_completeness: parsed(&content)?,
        completeness_scope: ObservationCompletenessScope::GatewayVisible,
        tombstone_reason: row
            .try_get::<_, Option<String>>(6)
            .map_err(storage)?
            .as_deref()
            .map(parsed)
            .transpose()?,
    })
}
async fn messages(
    tx: &deadpool_postgres::Transaction<'_>,
    workspace: &WorkspaceId,
    epoch: &str,
    requests: &[String],
    mode: ContentMode,
    authority: &hiroute_observation::DigestAuthority,
    remaining: &mut usize,
) -> Result<Vec<StoredMessageV1>, Error> {
    let rows = tx
        .query(
            &format!(
            "SELECT c.legacy_message,c.catalog,c.page,c.request_id FROM observation_query_content c
             JOIN observation_query_request r USING(workspace,control_epoch,request_id)
             WHERE c.workspace=$1 AND c.control_epoch=$2 AND c.request_id=ANY($3::text[])
               AND c.catalog IS NOT NULL AND c.expires_at_ms>{NOW_SQL} AND r.started_at_ms>{cutoff}
             ORDER BY (c.catalog::jsonb->>'message_ordinal')::numeric,
                      (c.catalog::jsonb->>'part_ordinal')::numeric,c.content_id LIMIT 201",
            cutoff = content_state::cutoff_sql("r", NOW_SQL),
        ),
            &[&workspace.as_str(), &epoch, &requests],
        )
        .await
        .map_err(storage)?;
    let mut messages = Vec::new();
    for row in rows {
        let catalog: ObservationCatalogEntryV2 =
            decode(&row.try_get::<_, String>(1).map_err(storage)?)?;
        if catalog.state != "complete" {
            continue;
        }
        if mode == ContentMode::Messages
            && (catalog.kind.starts_with("tool_")
                || catalog.kind.contains("tool_call")
                || catalog.kind.contains("tool_result"))
        {
            continue;
        }
        let metadata = row
            .try_get::<_, Option<String>>(0)
            .map_err(storage)?
            .ok_or(Error::Unavailable)?;
        let mut message: StoredMessageV1 = decode(&metadata)?;
        let page: ObservationContentPageV2 =
            decode(&row.try_get::<_, String>(2).map_err(storage)?)?;
        if !message.bytes.is_empty()
            || message.request_id.as_str() != row.try_get::<_, String>(3).map_err(storage)?
            || message.content_id.as_str() != catalog.content_id
            || message.message_instance_id.as_str() != catalog.message_occurrence_id
            || u64::from(message.message_ordinal) != catalog.message_ordinal
            || u64::from(message.part_ordinal) != catalog.part_ordinal
            || message.kind != catalog.kind
            || message.role != catalog.role
            || message.media_type != catalog.media_type
            || message.blob_digest.as_str() != page.original_digest
        {
            return Err(Error::Corrupt);
        }
        *remaining = remaining.checked_sub(4096).ok_or(Error::InvalidQuery)?;
        if page.original_byte_count > u64::try_from(*remaining).map_err(storage)? {
            return Err(Error::InvalidQuery);
        }
        if let Some(bytes) = super::imported_binary(
            tx,
            workspace,
            epoch,
            message.request_id.as_str(),
            message.content_id.as_str(),
            *remaining,
            authority,
            &message.media_type,
        )
        .await?
        {
            if bytes.len() as u64 != page.original_byte_count
                || authority.content_blob_digest(&message.media_type, &bytes) != message.blob_digest
            {
                return Err(Error::Corrupt);
            }
            *remaining = remaining
                .checked_sub(bytes.len())
                .ok_or(Error::InvalidQuery)?;
            message.bytes = bytes;
            messages.push(message);
            continue;
        }
        if let Some(bytes) = super::tier2::read_verified_legacy(
            tx,
            workspace,
            epoch,
            message.request_id.as_str(),
            message.content_id.as_str(),
            &message.media_type,
            *remaining,
        )
        .await?
        {
            if bytes.len() as u64 != page.original_byte_count {
                return Err(Error::Corrupt);
            }
            *remaining = remaining
                .checked_sub(bytes.len())
                .ok_or(Error::InvalidQuery)?;
            message.bytes = bytes;
            messages.push(message);
            continue;
        }
        let chunks=tx.query("SELECT start_byte,body FROM observation_query_content_chunk WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND content_id=$4 ORDER BY ordinal LIMIT 201",&[&workspace.as_str(),&epoch,&message.request_id.as_str(),&message.content_id.as_str()]).await.map_err(storage)?;
        let mut bytes = Vec::new();
        for chunk in chunks {
            let offset =
                u64::try_from(chunk.try_get::<_, i64>(0).map_err(storage)?).map_err(storage)?;
            if offset != bytes.len() as u64 {
                return Err(Error::Corrupt);
            }
            let text: String = chunk.try_get(1).map_err(storage)?;
            *remaining = remaining
                .checked_sub(text.len())
                .ok_or(Error::InvalidQuery)?;
            bytes.extend_from_slice(text.as_bytes());
        }
        if bytes.len() as u64 != page.original_byte_count {
            return Err(Error::Corrupt);
        }
        if authority.content_blob_digest(&message.media_type, &bytes) != message.blob_digest {
            return Err(Error::Corrupt);
        }
        message.bytes = bytes;
        messages.push(message);
    }
    Ok(messages)
}
impl PgObservationStore {
    pub(super) fn legacy_sessions(
        &self,
        workspace: &WorkspaceId,
        q: &SessionListQueryV1,
    ) -> Result<SessionListV1, Error> {
        if q.from_ms.zip(q.to_ms).is_some_and(|(from, to)| from > to)
            || q.query.as_ref().is_some_and(|text| text.trim().len() > 256)
        {
            return Err(Error::InvalidQuery);
        }
        let workspace = workspace.clone();
        let q = q.clone();
        let epoch = self.epoch.clone();
        let bound = self.read_workspace.clone();
        self.bridge.run(Some(Instant::now()+Duration::from_secs(1)),move|pool|async move{
            let mut db=pool.get().await.map_err(storage)?;let tx=db.build_transaction().isolation_level(tokio_postgres::IsolationLevel::RepeatableRead).read_only(true).start().await.map_err(storage)?;let scope=super::recovery::ListScope::capture_workspace(&*tx,bound.as_ref(),&workspace,&epoch).await?;
            if scope.recovered(){let page=list::read(&tx,&workspace,&scope.epochs,&epoch,&q).await?;tx.commit().await.map_err(storage)?;scope.check(&**db).await?;return Ok(page)}
            let rows=tx.query("SELECT session_id,correlation FROM observation_query_legacy_session WHERE workspace=$1 AND control_epoch=$2 AND ($3::bigint IS NULL OR updated_at_ms>=$3) AND ($4::bigint IS NULL OR updated_at_ms<=$4) AND ($5::text IS NULL OR agent_id=$5) ORDER BY updated_at_ms DESC,session_id LIMIT 201",&[&workspace.as_str(),&epoch,&q.from_ms,&q.to_ms,&q.agent_id]).await.map_err(storage)?;
            if rows.len()>MAX{return Err(Error::InvalidQuery)}let mut sessions=Vec::new();let mut search_count=0usize;let mut search_bytes=0usize;
            let search_sql = format!(
                "SELECT k.folded FROM observation_query_content_chunk k
                 JOIN observation_query_content c USING(workspace,control_epoch,request_id,content_id)
                 JOIN observation_query_request r USING(workspace,control_epoch,request_id)
                 WHERE k.workspace=$1 AND k.control_epoch=$2 AND r.session_id=$3
                   AND c.catalog IS NOT NULL AND c.catalog::jsonb->>'state'='complete'
                   AND c.expires_at_ms>{NOW_SQL} AND r.started_at_ms>{cutoff}
                 ORDER BY c.id,k.ordinal LIMIT 201",
                cutoff = content_state::cutoff_sql("r", NOW_SQL),
            );
            for row in rows{if !q.include_unlinked&&row.try_get::<_,String>(1).map_err(storage)?=="unproven"{continue}let id=SessionId::parse(row.try_get::<_,String>(0).map_err(storage)?).map_err(storage)?;let item=summary(&tx,&workspace,&epoch,&id).await?;
                let matched=match q.model_switch{ModelSwitchFilter::Any=>true,ModelSwitchFilter::Only=>item.model_switch==Some(true),ModelSwitchFilter::Exclude=>item.model_switch==Some(false)};if !matched{continue}
                if let Some(text)=q.query.as_ref().filter(|v|!v.trim().is_empty()){
                    let needle=text.trim().to_lowercase();let content=tx.query(&search_sql,&[&workspace.as_str(),&epoch,&id.as_str()]).await.map_err(storage)?;let mut found=false;for chunk in content{search_count+=1;let text:String=chunk.try_get(0).map_err(storage)?;search_bytes=search_bytes.checked_add(text.len()).ok_or(Error::InvalidQuery)?;if search_count>200||search_bytes>8*1024*1024{return Err(Error::InvalidQuery)}
                    if text.contains(&needle){found=true;break}}if !found{continue}
                }
                sessions.push(item);
            }
            tx.commit().await.map_err(storage)?;scope.check(&**db).await?;Ok(SessionListV1{sessions})
        })
    }
    pub(super) fn legacy_session(
        &self,
        workspace: &WorkspaceId,
        id: &SessionId,
        mode: ContentMode,
    ) -> Result<SessionDetailV1, Error> {
        let workspace = workspace.clone();
        let id = id.clone();
        let epoch = self.epoch.clone();
        let authority = self.authority.clone();
        let bound = self.read_workspace.clone();
        self.bridge.run(Some(Instant::now()+Duration::from_secs(1)),move|pool|async move{
            let mut db=pool.get().await.map_err(storage)?;let tx=db.build_transaction().isolation_level(tokio_postgres::IsolationLevel::RepeatableRead).read_only(true).start().await.map_err(storage)?;let scope=super::recovery::ListScope::capture_workspace(&*tx,bound.as_ref(),&workspace,&epoch).await?;
            if scope.recovered(){let detail=details::read(&tx,&workspace,&scope.epochs,&epoch,&id,mode,&authority).await?;tx.commit().await.map_err(storage)?;scope.check(&**db).await?;return Ok(detail)}
            let summary=summary(&tx,&workspace,&epoch,&id).await?;
            let rows=tx.query("SELECT turn_id,request_id,started_at_ms,receipt_id,finished_at_ms FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3 ORDER BY started_at_ms,request_id LIMIT 201",&[&workspace.as_str(),&epoch,&id.as_str()]).await.map_err(storage)?;
            if rows.len()>MAX{return Err(Error::InvalidQuery)}let mut grouped:BTreeMap<String,TurnDetailV1>=BTreeMap::new();let mut receipt_times=BTreeMap::new();let mut identities=MAX;
            for row in rows{identities=identities.checked_sub(1).ok_or(Error::InvalidQuery)?;let turn:String=row.try_get(0).map_err(storage)?;let at:i64=row.try_get(2).map_err(storage)?;let request:String=row.try_get(1).map_err(storage)?;let detail=grouped.entry(turn.clone()).or_insert(TurnDetailV1{turn_id:TurnId::parse(turn).map_err(storage)?,started_at_ms:at,request_ids:Vec::new(),receipt_ids:Vec::new(),messages:Vec::new()});detail.started_at_ms=detail.started_at_ms.min(at);detail.request_ids.push(LogicalRequestId::parse(request).map_err(storage)?);if let Some(receipt)=row.try_get::<_,Option<String>>(3).map_err(storage)?{identities=identities.checked_sub(1).ok_or(Error::InvalidQuery)?;let receipt=ReceiptId::parse(receipt).map_err(storage)?;receipt_times.insert(receipt.to_string(),row.try_get::<_,Option<i64>>(4).map_err(storage)?.ok_or(Error::Corrupt)?);detail.receipt_ids.push(receipt);}}
            let mut turns=grouped.into_values().collect::<Vec<_>>();turns.sort_by(|a,b|a.started_at_ms.cmp(&b.started_at_ms).then_with(||a.turn_id.as_str().cmp(b.turn_id.as_str())));let mut remaining=128*1024;
            for turn in &mut turns{turn.receipt_ids.sort_by(|a,b|receipt_times.get(a.as_str()).cmp(&receipt_times.get(b.as_str())).then_with(||a.as_str().cmp(b.as_str())));if mode!=ContentMode::None{let ids=turn.request_ids.iter().map(ToString::to_string).collect::<Vec<_>>();turn.messages=messages(&tx,&workspace,&epoch,&ids,mode,&authority,&mut remaining).await?;}}
            tx.commit().await.map_err(storage)?;scope.check(&**db).await?;Ok(SessionDetailV1{summary,turns,content_access:if mode==ContentMode::None{ContentAccess::NotRequested}else{ContentAccess::Authorized}})
        })
    }
    pub(super) fn legacy_receipt(
        &self,
        workspace: &WorkspaceId,
        id: &ReceiptId,
    ) -> Result<RoutingReceiptV1, Error> {
        let workspace = workspace.clone();
        let id = id.clone();
        let epoch = self.epoch.clone();
        let bound = self.read_workspace.clone();
        self.bridge.run(
            Some(Instant::now() + Duration::from_secs(1)),
            move |pool| async move {
                let mut db = pool.get().await.map_err(storage)?;
                let tx = db
                    .build_transaction()
                    .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
                    .read_only(true)
                    .start()
                    .await
                    .map_err(storage)?;
                let scope = super::recovery::ListScope::capture_workspace(
                    &*tx,
                    bound.as_ref(),
                    &workspace,
                    &epoch,
                )
                .await?;
                let row = details::receipt_row(&tx, &workspace, &scope.epochs, &id).await?;
                let stored: String = row.try_get(1).map_err(storage)?;
                if stored.len() > 1024 * 1024 {
                    return Err(Error::InvalidQuery);
                }
                let result: RoutingReceiptV1 = decode(&stored)?;
                result.validate().map_err(|_| Error::Corrupt)?;
                if result.workspace_id != workspace
                    || result.receipt_id != id
                    || result.request_id.as_str() != row.try_get::<_, String>(0).map_err(storage)?
                {
                    return Err(Error::Corrupt);
                }
                let facts: Vec<ExecutionFactEnvelopeV1> =
                    decode(&row.try_get::<_, String>(2).map_err(storage)?)?;
                let mut ordinary = 0usize;
                let mut all = 0usize;
                if facts.len() > MAX {
                    return Err(Error::InvalidQuery);
                }
                for fact in &facts {
                    let size = encode(fact)?.len();
                    all = all.checked_add(size).ok_or(Error::InvalidQuery)?;
                    if !matches!(
                        fact.fact,
                        ExecutionFactV1::AgentTurnFinished { .. }
                            | ExecutionFactV1::BranchAssessmentRecorded { .. }
                            | ExecutionFactV1::StageAssessmentRecorded(_)
                    ) || size > MAX_HISTORY_MEMBERSHIP_FACT_BYTES
                    {
                        ordinary = ordinary.checked_add(size).ok_or(Error::InvalidQuery)?;
                    }
                }
                if ordinary > 1024 * 1024
                    || all > 1024 * 1024 + 3 * MAX_HISTORY_MEMBERSHIP_FACT_BYTES
                {
                    return Err(Error::InvalidQuery);
                }
                let rebuilt = receipt::build_projected_receipt(&facts, result.facts_completeness)?;
                if rebuilt != result {
                    return Err(Error::Corrupt);
                }
                tx.commit().await.map_err(storage)?;
                scope.check(&**db).await?;
                Ok(result)
            },
        )
    }
}
