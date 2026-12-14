//! Typed storage boundary for the future authenticated Tier 2 receiver. It does
//! not enable body capture or infer completeness from an execution fact.
use super::*;
use hiroute_domain::*;
impl PgPool {
    #[allow(clippy::too_many_arguments)] // Explicit authenticated storage coordinates and immutable payload.
    pub async fn put_observation_text(
        &self,
        workspace: &WorkspaceId,
        epoch: &str,
        request: &LogicalRequestId,
        content_id: &str,
        occurrence: &str,
        direction: ConversationContentDirectionV2,
        text: &str,
        expires_at_ms: i64,
        authority: &hiroute_observation::DigestAuthority,
    ) -> Result<(), Error> {
        if epoch.is_empty()
            || content_id.is_empty()
            || content_id.len() > 256
            || occurrence.is_empty()
            || expires_at_ms < 0
        {
            return Err(Error::InvalidQuery);
        }
        let mut db = self.get().await.map_err(storage)?;
        let tx = db.transaction().await.map_err(storage)?;
        super::tier2_write::put_text(
            &tx,
            workspace,
            epoch,
            request,
            content_id,
            occurrence,
            direction,
            text,
            expires_at_ms,
            authority,
        )
        .await?;
        tx.commit().await.map_err(storage)
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ContentCursor {
    binding: String,
    visibility: i64,
    watermark: i64,
    last: i64,
    after_id: String,
}
/// One caller-owned snapshot; the outer reader performs the fresh visibility
/// check. Analysis uses this directly instead of nesting the synchronous bridge.
pub(super) async fn page(
    tx: &tokio_postgres::Transaction<'_>,
    r: &ObservationReaderContext,
    q: &ObservationContentQueryV2,
    epoch: &str,
    authority: &hiroute_observation::DigestAuthority,
    n: i64,
) -> Result<(ObservationContentPageV2, i64), Error> {
    r.check(n, true, false)?;
    queries::authorize(tx, r, epoch, q.request_id.as_str(), n).await?;
    let retention_cutoff = capture_storage::cutoff(tx, r.workspace().as_str(), epoch, n).await?;
    let row=tx.query_opt("SELECT c.page FROM observation_query_content c JOIN observation_query_request r USING(workspace,control_epoch,request_id) WHERE c.workspace=$1 AND c.control_epoch=$2 AND c.request_id=$3 AND c.content_id=$4 AND c.expires_at_ms>$5 AND r.started_at_ms>$6",&[&r.workspace().as_str(),&epoch,&q.request_id.as_str(),&q.content_id,&n,&retention_cutoff]).await.map_err(storage)?.ok_or(Error::NotFound)?;
    let mut page: ObservationContentPageV2 =
        decode(&row.try_get::<_, String>(0).map_err(storage)?)?;
    if !super::tier2::textual(&page.media_type) {
        if q.cursor.is_some()
            || q.anchor_offset
                .is_some_and(|n| n > page.original_byte_count)
        {
            return Err(Error::InvalidQuery);
        }
        r.check(n, true, false)?;
        page.state = "binary_reference".into();
        page.chunks.clear();
        page.next_cursor = None;
        return Ok((
            page,
            super::visibility(tx, r.workspace().as_str(), epoch).await?,
        ));
    }
    let visibility = tx
        .query_one(
            "SELECT visibility FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2",
            &[&r.workspace().as_str(), &epoch],
        )
        .await
        .map_err(storage)?
        .try_get::<_, i64>(0)
        .map_err(storage)?;
    let binding = CanonicalDigest::of(&(
        r.binding()?,
        &epoch,
        &q.request_id,
        &q.content_id,
        q.anchor_offset,
        &page.original_digest,
    ))
    .map_err(storage)?
    .to_string();
    let start = if let Some(cursor) = &q.cursor {
        let c: ContentCursor = decode_cursor(authority, cursor)?;
        if c.binding != binding || c.visibility != visibility {
            return Err(Error::StalePreview);
        }
        c.last
    } else {
        let anchor = q.anchor_offset.unwrap_or(0);
        if anchor > page.original_byte_count {
            return Err(Error::InvalidQuery);
        }
        tx.query_opt("SELECT ordinal FROM observation_query_content_chunk WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND content_id=$4 AND start_byte<=$5 ORDER BY start_byte DESC LIMIT 1",&[&r.workspace().as_str(),&epoch,&q.request_id.as_str(),&q.content_id,&(anchor as i64)]).await.map_err(storage)?.map(|row|row.try_get::<_,i64>(0).map_err(storage)).transpose()?.unwrap_or(0)
    };
    let rows=tx.query("SELECT ordinal,start_byte,body FROM observation_query_content_chunk WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND content_id=$4 AND ordinal>=$5 ORDER BY ordinal LIMIT 3",&[&r.workspace().as_str(),&epoch,&q.request_id.as_str(),&q.content_id,&start]).await.map_err(storage)?;
    for row in rows.iter().take(2) {
        super::tier2::verify_live_chunk(
            tx,
            r.workspace(),
            epoch,
            q.request_id.as_str(),
            &q.content_id,
            row.get(0),
            row.get(1),
            &row.get::<_, String>(2),
        )
        .await?;
    }
    page.next_cursor = if rows.len() > 2 {
        Some(encode_cursor(
            authority,
            &ContentCursor {
                binding,
                visibility,
                watermark: 0,
                last: rows[2].try_get(0).map_err(storage)?,
                after_id: String::new(),
            },
        )?)
    } else {
        None
    };
    page.chunks = rows
        .iter()
        .take(2)
        .map(|row| {
            Ok(ObservationTextChunkV2 {
                original_byte_offset: row.try_get::<_, i64>(1).map_err(storage)? as u64,
                text: row.try_get(2).map_err(storage)?,
            })
        })
        .collect::<Result<_, Error>>()?;
    page.state = "available".into();
    r.check(n, true, false)?;
    Ok((page, visibility))
}
