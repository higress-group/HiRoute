//! Authenticated Tier 2 storage operations in one caller-owned transaction.
//! These helpers retain the existing admission, immutability and deletion fences.
use super::catalog::identifier;
use super::*;
use hiroute_domain::*;

#[allow(clippy::too_many_arguments)] // Immutable coordinates share the caller-owned transaction.
pub(crate) async fn put_text(
    tx: &tokio_postgres::Transaction<'_>,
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
    super::fence::content_write(tx, workspace.as_str(), epoch, request.as_str()).await?;
    let live:bool=tx.query_one("SELECT EXISTS(SELECT 1 FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3)",&[&workspace.as_str(),&epoch,&request.as_str()]).await.map_err(storage)?.get(0);
    if !live {
        return Err(Error::NotFound);
    }
    let expired:bool=tx.query_one("SELECT EXISTS(SELECT 1 FROM observation_query_content_tombstone WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND content_id=$4)",&[&workspace.as_str(),&epoch,&request.as_str(),&content_id]).await.map_err(storage)?.try_get(0).map_err(storage)?;
    if expired {
        return Err(Error::StalePreview);
    }
    let digest = authority
        .content_blob_digest("text/plain", text.as_bytes())
        .to_string();
    let direction = serde_json::to_value(direction)
        .map_err(storage)?
        .as_str()
        .ok_or(Error::Corrupt)?
        .to_owned();
    let page = ObservationContentPageV2 {
        request_id: request.clone(),
        content_id: content_id.into(),
        message_occurrence_id: occurrence.into(),
        media_type: "text/plain".into(),
        original_digest: digest,
        original_byte_count: text.len() as u64,
        direction,
        downstream_delivery: None,
        state: "complete".into(),
        chunks: vec![],
        next_cursor: None,
    };
    let body = encode(&page)?;
    let inserted=tx.execute("INSERT INTO observation_query_content(workspace,control_epoch,request_id,content_id,page,expires_at_ms) VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT DO NOTHING",&[&workspace.as_str(),&epoch,&request.as_str(),&content_id,&body,&expires_at_ms]).await.map_err(storage)?;
    if inserted == 0 {
        let row=tx.query_one("SELECT page=$5 AND expires_at_ms=$6 FROM observation_query_content WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND content_id=$4",&[&workspace.as_str(),&epoch,&request.as_str(),&content_id,&body,&expires_at_ms]).await.map_err(storage)?;
        if !row.get::<_, bool>(0) {
            return Err(Error::Corrupt);
        }
    }
    if inserted > 0 {
        tx.execute("UPDATE observation_query_meta SET revision=revision+1 WHERE workspace=$1 AND control_epoch=$2",&[&workspace.as_str(),&epoch]).await.map_err(storage)?;
        let mut start = 0usize;
        let mut ordinal = 0i64;
        while start < text.len() {
            let mut end = (start + 64 * 1024).min(text.len());
            while !text.is_char_boundary(end) {
                end -= 1
            }
            let mut search_start = start.saturating_sub(1024);
            while !text.is_char_boundary(search_start) {
                search_start += 1;
            }
            let (folded, offsets) = hiroute_observation::text_index::fold(&text[search_start..end]);
            let grams = hiroute_observation::text_index::literal_search_grams(&folded, 1..=3)
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>();
            tx.execute("INSERT INTO observation_query_content_chunk(workspace,control_epoch,request_id,content_id,ordinal,start_byte,body,search_start,folded,offsets,grams) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)",&[&workspace.as_str(),&epoch,&request.as_str(),&content_id,&ordinal,&(start as i64),&&text[start..end],&(search_start as i64),&folded,&offsets,&grams]).await.map_err(storage)?;
            start = end;
            ordinal += 1;
        }
    }
    Ok(())
}

pub(crate) async fn put_catalog(
    tx: &tokio_postgres::Transaction<'_>,
    workspace: &WorkspaceId,
    epoch: &str,
    entry: &ObservationCatalogEntryV2,
) -> Result<(), Error> {
    validate_catalog_entry(epoch, entry)?;
    super::fence::content_write(tx, workspace.as_str(), epoch, entry.request_id.as_str()).await?;
    put_catalog_inner(tx, workspace, epoch, entry).await
}

pub(crate) async fn put_catalog_fenced(
    tx: &deadpool_postgres::Transaction<'_>,
    workspace: &WorkspaceId,
    epoch: &str,
    entry: &ObservationCatalogEntryV2,
) -> Result<(), Error> {
    validate_catalog_entry(epoch, entry)?;
    put_catalog_inner(tx, workspace, epoch, entry).await
}

fn validate_catalog_entry(epoch: &str, entry: &ObservationCatalogEntryV2) -> Result<(), Error> {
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
    Ok(())
}

async fn put_catalog_inner(
    tx: &tokio_postgres::Transaction<'_>,
    workspace: &WorkspaceId,
    epoch: &str,
    entry: &ObservationCatalogEntryV2,
) -> Result<(), Error> {
    let row=tx.query_opt("SELECT page,catalog FROM observation_query_content WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND content_id=$4",&[&workspace.as_str(),&epoch,&entry.request_id.as_str(),&entry.content_id]).await.map_err(storage)?.ok_or(Error::NotFound)?;
    let page: ObservationContentPageV2 = decode(&row.get::<_, String>(0))?;
    if page.message_occurrence_id != entry.message_occurrence_id
        || page.direction != entry.direction
        || page.media_type != entry.media_type
        || page.original_byte_count != entry.byte_count
        || page.state != entry.state
        || page.downstream_delivery != entry.downstream_delivery
    {
        return Err(Error::Corrupt);
    }
    let body = encode(entry)?;
    if let Some(old) = row.get::<_, Option<String>>(1) {
        if decode::<ObservationCatalogEntryV2>(&old)? != *entry {
            return Err(Error::Corrupt);
        }
    } else {
        tx.execute("UPDATE observation_query_content SET catalog=$5,id=DEFAULT WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND content_id=$4",&[&workspace.as_str(),&epoch,&entry.request_id.as_str(),&entry.content_id,&body]).await.map_err(storage)?;
        tx.execute("UPDATE observation_query_meta SET revision=revision+1 WHERE workspace=$1 AND control_epoch=$2",&[&workspace.as_str(),&epoch]).await.map_err(storage)?;
    }
    Ok(())
}

pub(crate) async fn put_transcript(
    tx: &tokio_postgres::Transaction<'_>,
    workspace: &WorkspaceId,
    epoch: &str,
    root: &ObservationTranscriptRootV2,
    parent_root: Option<&str>,
    occurred_at_ms: i64,
) -> Result<(), Error> {
    validate_transcript(epoch, root, parent_root, occurred_at_ms)?;
    super::fence::content_write(tx, workspace.as_str(), epoch, root.request_id.as_str()).await?;
    put_transcript_inner(tx, workspace, epoch, root, parent_root, occurred_at_ms).await
}

pub(crate) async fn put_transcript_fenced(
    tx: &deadpool_postgres::Transaction<'_>,
    workspace: &WorkspaceId,
    epoch: &str,
    root: &ObservationTranscriptRootV2,
    parent_root: Option<&str>,
    occurred_at_ms: i64,
) -> Result<(), Error> {
    validate_transcript(epoch, root, parent_root, occurred_at_ms)?;
    put_transcript_inner(tx, workspace, epoch, root, parent_root, occurred_at_ms).await
}

fn validate_transcript(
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
    Ok(())
}

async fn put_transcript_inner(
    tx: &tokio_postgres::Transaction<'_>,
    workspace: &WorkspaceId,
    epoch: &str,
    root: &ObservationTranscriptRootV2,
    parent_root: Option<&str>,
    occurred_at_ms: i64,
) -> Result<(), Error> {
    let exists:bool=tx.query_one("SELECT EXISTS(SELECT 1 FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3)",&[&workspace.as_str(),&epoch,&root.request_id.as_str()]).await.map_err(storage)?.get(0);
    if !exists {
        return Err(Error::NotFound);
    }
    if super::capture_storage::fork_expired(
        tx,
        workspace.as_str(),
        epoch,
        root.request_id.as_str(),
        &root.direction,
        &root.fork_id,
    )
    .await?
    {
        return Err(Error::StalePreview);
    }
    let body = encode(root)?;
    let inserted=tx.execute("INSERT INTO observation_query_transcript(workspace,control_epoch,request_id,transcript_root,root,parent_root,occurred_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT DO NOTHING",&[&workspace.as_str(),&epoch,&root.request_id.as_str(),&root.transcript_root,&body,&parent_root,&occurred_at_ms]).await.map_err(storage)?;
    if inserted == 0 {
        let row=tx.query_one("SELECT root,parent_root,occurred_at_ms FROM observation_query_transcript WHERE workspace=$1 AND control_epoch=$2 AND transcript_root=$3",&[&workspace.as_str(),&epoch,&root.transcript_root]).await.map_err(storage)?;
        if decode::<ObservationTranscriptRootV2>(&row.get::<_, String>(0))? != *root
            || row.get::<_, Option<String>>(1).as_deref() != parent_root
            || row.get::<_, i64>(2) != occurred_at_ms
        {
            return Err(Error::Corrupt);
        }
    } else {
        tx.execute("UPDATE observation_query_meta SET revision=revision+1 WHERE workspace=$1 AND control_epoch=$2",&[&workspace.as_str(),&epoch]).await.map_err(storage)?;
    }
    super::content_state::request(tx, workspace.as_str(), epoch, root.request_id.as_str()).await?;
    let session:String=tx.query_one("SELECT session_id FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",&[&workspace.as_str(),&epoch,&root.request_id.as_str()]).await.map_err(storage)?.get(0);
    tx.execute("UPDATE observation_query_legacy_session SET updated_at_ms=greatest(updated_at_ms,$4) WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3",&[&workspace.as_str(),&epoch,&session,&occurred_at_ms]).await.map_err(storage)?;
    Ok(())
}

pub(crate) async fn put_message(
    tx: &tokio_postgres::Transaction<'_>,
    workspace: &WorkspaceId,
    epoch: &str,
    message: &StoredMessageV1,
) -> Result<(), Error> {
    if !message.bytes.is_empty() {
        return Err(Error::InvalidQuery);
    }
    super::fence::content_write(tx, workspace.as_str(), epoch, message.request_id.as_str()).await?;
    put_message_inner(tx, workspace, epoch, message).await
}

pub(crate) async fn put_message_fenced(
    tx: &deadpool_postgres::Transaction<'_>,
    workspace: &WorkspaceId,
    epoch: &str,
    message: &StoredMessageV1,
) -> Result<(), Error> {
    if !message.bytes.is_empty() {
        return Err(Error::InvalidQuery);
    }
    put_message_inner(tx, workspace, epoch, message).await
}

async fn put_message_inner(
    tx: &tokio_postgres::Transaction<'_>,
    workspace: &WorkspaceId,
    epoch: &str,
    message: &StoredMessageV1,
) -> Result<(), Error> {
    let row=tx.query_opt("SELECT c.page,c.catalog,c.legacy_message,r.session_id FROM observation_query_content c JOIN observation_query_request r USING(workspace,control_epoch,request_id) WHERE c.workspace=$1 AND c.control_epoch=$2 AND c.request_id=$3 AND c.content_id=$4",&[&workspace.as_str(),&epoch,&message.request_id.as_str(),&message.content_id.as_str()]).await.map_err(storage)?.ok_or(Error::NotFound)?;
    let page: ObservationContentPageV2 = decode(&row.get::<_, String>(0))?;
    let catalog: ObservationCatalogEntryV2 =
        decode(&row.get::<_, Option<String>>(1).ok_or(Error::Unavailable)?)?;
    if message.message_instance_id.as_str() != page.message_occurrence_id
        || message.blob_digest.as_str() != page.original_digest
        || message.media_type != page.media_type
        || message.direction.as_str() != page.direction
        || message.fork_id != catalog.fork_id
        || u64::from(message.message_ordinal) != catalog.message_ordinal
        || u64::from(message.part_ordinal) != catalog.part_ordinal
        || message.role != catalog.role
        || message.kind != catalog.kind
        || message.attempt_id.as_ref().map(ToString::to_string) != catalog.attempt_id
        || message.content_ref.as_ref().is_some_and(|r| {
            r.content_id != message.content_id
                || r.digest != message.blob_digest
                || r.byte_count != page.original_byte_count
                || r.media_type != message.media_type
        })
    {
        return Err(Error::Corrupt);
    }
    let body = encode(message)?;
    if let Some(old) = row.get::<_, Option<String>>(2) {
        if decode::<StoredMessageV1>(&old)? != *message {
            return Err(Error::Corrupt);
        }
    } else {
        tx.execute("UPDATE observation_query_content SET legacy_message=$5 WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND content_id=$4",&[&workspace.as_str(),&epoch,&message.request_id.as_str(),&message.content_id.as_str(),&body]).await.map_err(storage)?;
        tx.execute("UPDATE observation_query_meta SET revision=revision+1 WHERE workspace=$1 AND control_epoch=$2",&[&workspace.as_str(),&epoch]).await.map_err(storage)?;
    }
    let occurred = i64::try_from(message.occurred_at_unix_nanos / 1_000_000)
        .map_err(|_| Error::InvalidQuery)?;
    tx.execute("UPDATE observation_query_legacy_session SET updated_at_ms=greatest(updated_at_ms,$4) WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3",&[&workspace.as_str(),&epoch,&row.get::<_,String>(3),&occurred]).await.map_err(storage)?;
    Ok(())
}
