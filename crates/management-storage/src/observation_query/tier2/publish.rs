//! Verify the original Gateway HMAC with bounded PG reads. PG chunk/whole-body
//! SHA256 proofs are independent of cursor signing and never replace that HMAC.
use super::*;
use content::Failure;
use prost::Message;
use sha2::{Digest, Sha256};

pub(crate) fn textual(media: &str) -> bool {
    media.starts_with("text/")
        || media == "application/json"
        || media.starts_with("application/vnd.hiroute.")
}
fn hash_text(hash: Sha256) -> Result<String, Error> {
    CanonicalDigest::parse(format!("sha256:{:x}", hash.finalize()))
        .map(|v| v.to_string())
        .map_err(storage)
}

pub(super) async fn finish_part(
    tx: &deadpool_postgres::Transaction<'_>,
    workspace: &WorkspaceId,
    epoch: &str,
    request: &str,
    id: &str,
    authority: &Tier2ContentAuthority,
) -> Result<ObservationBlobAcknowledgementV1, Failure> {
    let part_stmt = tx
        .prepare_cached(
            "SELECT metadata,byte_count,published,expires_at_ms FROM observation_tier2_part WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND content_id=$4",
        )
        .await
        .map_err(storage)?;
    let row = tx
        .query_one(&part_stmt, &[&workspace.as_str(), &epoch, &request, &id])
        .await
        .map_err(storage)?;
    let metadata: ConversationContentEnvelopeV1 = decode(&row.get::<_, String>(0))?;
    let count = u64::try_from(row.get::<_, i64>(1)).map_err(|_| Error::Corrupt)?;
    let digest = metadata
        .content_blob_digest
        .as_ref()
        .ok_or(Error::Corrupt)?;
    if row.get::<_, bool>(2) {
        return Ok(ObservationBlobAcknowledgementV1 {
            content_id: id.into(),
            digest: digest.to_string(),
        });
    }
    if metadata
        .content_ref
        .as_ref()
        .is_some_and(|r| r.byte_count != count)
    {
        return Err(Failure::Reject(
            true,
            ObservationNackDetailV1::MissingBlob {
                request_id: request.into(),
                direction: metadata.direction,
                fork_id: metadata.fork_id.clone(),
                blobs: vec![ObservationBlobAcknowledgementV1 {
                    content_id: id.into(),
                    digest: digest.to_string(),
                }],
            },
        ));
    }
    let media = metadata
        .canonical_media_type
        .as_deref()
        .ok_or(Error::Corrupt)?;
    let delivery = metadata
        .downstream_delivery
        .map(|v| serde_json::to_value(v).map_err(storage))
        .transpose()?
        .and_then(|v| v.as_str().map(str::to_owned));
    let page = ObservationContentPageV2 {
        request_id: metadata.correlation.request_id.clone(),
        content_id: id.into(),
        message_occurrence_id: metadata
            .message_instance_id
            .as_ref()
            .ok_or(Error::Corrupt)?
            .to_string(),
        media_type: media.into(),
        original_digest: digest.to_string(),
        original_byte_count: count,
        direction: metadata.direction.as_str().into(),
        downstream_delivery: delivery.clone(),
        state: "complete".into(),
        chunks: vec![],
        next_cursor: None,
    };
    let body = encode(&page)?;
    let expires: i64 = row.get(3);
    let content_insert_stmt = tx
        .prepare_cached(
            "INSERT INTO observation_query_content(workspace,control_epoch,request_id,content_id,page,expires_at_ms) VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT DO NOTHING",
        )
        .await
        .map_err(storage)?;
    let inserted = tx
        .execute(
            &content_insert_stmt,
            &[&workspace.as_str(), &epoch, &request, &id, &body, &expires],
        )
        .await
        .map_err(storage)?;
    if inserted == 0 {
        let old=tx.query_one("SELECT page,expires_at_ms FROM observation_query_content WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND content_id=$4",&[&workspace.as_str(),&epoch,&request,&id]).await.map_err(storage)?;
        if decode::<ObservationContentPageV2>(&old.get::<_, String>(0))? != page
            || old.get::<_, i64>(1) != expires
        {
            return Err(Failure::Reject(
                false,
                ObservationNackDetailV1::ImmutableProjectionConflict {
                    projection_key: id.into(),
                    existing_digest: "existing_content_metadata".into(),
                    rejected_digest: CanonicalDigest::of(&page).map_err(storage)?.to_string(),
                },
            ));
        }
        // This part has not yet been published. An existing unrelated public
        // body cannot be adopted merely because its visible metadata matches.
        return Err(Failure::Reject(
            false,
            ObservationNackDetailV1::ImmutableProjectionConflict {
                projection_key: id.into(),
                existing_digest: "existing_body".into(),
                rejected_digest: digest.to_string(),
            },
        ));
    }
    let mut hmac = authority.digester().content_accumulator(media);
    let mut sha = Sha256::new();
    let mut total = 0u64;
    let mut after = -1i64;
    let mut tail = Vec::new();
    let mut index = Indexer::default();
    let chunk_stmt = tx
        .prepare_cached(
            "SELECT ordinal,body,sha256 FROM observation_tier2_chunk WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND content_id=$4 AND ordinal>$5 ORDER BY ordinal LIMIT 32",
        )
        .await
        .map_err(storage)?;
    loop {
        let rows = tx
            .query(
                &chunk_stmt,
                &[&workspace.as_str(), &epoch, &request, &id, &after],
            )
            .await
            .map_err(storage)?;
        if rows.is_empty() {
            break;
        }
        for row in rows {
            after = row.get(0);
            let bytes: Vec<u8> = row.get(1);
            if CanonicalDigest::of_bytes(&bytes).as_str() != row.get::<_, String>(2) {
                return Err(Error::Corrupt.into());
            }
            total = total
                .checked_add(bytes.len() as u64)
                .ok_or(Error::Corrupt)?;
            hmac.update(&bytes);
            sha.update(&bytes);
            if textual(media) {
                let mut source = std::mem::take(&mut tail);
                source.extend_from_slice(&bytes);
                let valid = match std::str::from_utf8(&source) {
                    Ok(_) => source.len(),
                    Err(error) if error.error_len().is_none() => error.valid_up_to(),
                    Err(_) => return Err(invalid_text()),
                };
                index
                    .push(
                        tx,
                        workspace,
                        epoch,
                        request,
                        id,
                        std::str::from_utf8(&source[..valid]).map_err(|_| Error::Corrupt)?,
                        inserted > 0,
                    )
                    .await?;
                tail.extend_from_slice(&source[valid..]);
            }
        }
    }
    let (actual, actual_count) = hmac.finish();
    if actual != *digest || actual_count != count || total != count {
        return Err(Failure::Reject(
            false,
            ObservationNackDetailV1::DigestMismatch {
                subject: ObservationDigestSubjectV1::ContentBlob,
                subject_id: id.into(),
                expected_digest: digest.to_string(),
                rejected_digest: actual.to_string(),
            },
        ));
    }
    if !tail.is_empty() {
        return Err(invalid_text());
    }
    index
        .flush(tx, workspace, epoch, request, id, inserted > 0)
        .await?;
    let sha = hash_text(sha)?;
    let source = authority.version().encode_to_vec();
    let key_epoch = authority.key_epoch().to_string();
    let integrity_stmt = tx
        .prepare_cached(
            "INSERT INTO observation_tier2_integrity(workspace,control_epoch,request_id,content_id,body_sha256,source_bundle,key_epoch) VALUES($1,$2,$3,$4,$5,$6,$7::text::numeric) ON CONFLICT DO NOTHING",
        )
        .await
        .map_err(storage)?;
    let integrity = tx
        .execute(
            &integrity_stmt,
            &[
                &workspace.as_str(),
                &epoch,
                &request,
                &id,
                &sha,
                &source,
                &key_epoch,
            ],
        )
        .await
        .map_err(storage)?;
    if integrity == 0 {
        let old=tx.query_one("SELECT body_sha256,source_bundle,key_epoch::text FROM observation_tier2_integrity WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND content_id=$4",&[&workspace.as_str(),&epoch,&request,&id]).await.map_err(storage)?;
        if old.get::<_, String>(0) != sha
            || old.get::<_, Vec<u8>>(1) != source
            || old.get::<_, String>(2) != key_epoch
        {
            return Err(Error::Corrupt.into());
        }
    }
    let catalog = ObservationCatalogEntryV2 {
        request_id: metadata.correlation.request_id.clone(),
        content_id: id.into(),
        message_occurrence_id: page.message_occurrence_id.clone(),
        message_ordinal: u64::from(metadata.message_ordinal.ok_or(Error::Corrupt)?),
        part_ordinal: u64::from(metadata.part_ordinal.ok_or(Error::Corrupt)?),
        role: metadata.message_role.clone().ok_or(Error::Corrupt)?,
        kind: metadata.content_kind.clone().ok_or(Error::Corrupt)?,
        direction: metadata.direction.as_str().into(),
        fork_id: metadata.fork_id.clone(),
        media_type: media.into(),
        byte_count: count,
        state: "complete".into(),
        downstream_delivery: delivery,
        attempt_id: metadata.attempt_id.as_ref().map(ToString::to_string),
        capture: metadata.capture.clone(),
    };
    super::super::tier2_write::put_catalog_fenced(tx, workspace, epoch, &catalog).await?;
    let message = StoredMessageV1 {
        request_id: metadata.correlation.request_id.clone(),
        attempt_id: metadata.attempt_id.clone(),
        fork_id: metadata.fork_id.clone(),
        message_instance_id: metadata.message_instance_id.clone().ok_or(Error::Corrupt)?,
        content_id: metadata.content_id.clone().ok_or(Error::Corrupt)?,
        blob_digest: digest.clone(),
        transcript_root: None,
        parent_transcript_root: metadata.parent_transcript_root.clone(),
        direction: metadata.direction,
        message_ordinal: metadata.message_ordinal.ok_or(Error::Corrupt)?,
        part_ordinal: metadata.part_ordinal.ok_or(Error::Corrupt)?,
        kind: catalog.kind.clone(),
        role: catalog.role.clone(),
        media_type: media.into(),
        transport_frame_id: metadata.transport_frame_id.clone(),
        content_ref: metadata.content_ref.clone(),
        downstream_delivery: metadata.downstream_delivery,
        occurred_at_unix_nanos: metadata.occurred_at_unix_nanos,
        bytes: vec![],
    };
    super::super::tier2_write::put_message_fenced(tx, workspace, epoch, &message).await?;
    let publish_part_stmt = tx
        .prepare_cached(
            "UPDATE observation_tier2_part SET published=true,body_sha256=$5 WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND content_id=$4",
        )
        .await
        .map_err(storage)?;
    tx.execute(
        &publish_part_stmt,
        &[&workspace.as_str(), &epoch, &request, &id, &sha],
    )
    .await
    .map_err(storage)?;
    if textual(media) {
        let delete_chunks_stmt = tx
            .prepare_cached(
                "DELETE FROM observation_tier2_chunk WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND content_id=$4",
            )
            .await
            .map_err(storage)?;
        tx.execute(
            &delete_chunks_stmt,
            &[&workspace.as_str(), &epoch, &request, &id],
        )
        .await
        .map_err(storage)?;
    }
    Ok(ObservationBlobAcknowledgementV1 {
        content_id: id.into(),
        digest: digest.to_string(),
    })
}
fn invalid_text() -> Failure {
    Failure::Reject(
        false,
        ObservationNackDetailV1::InvalidEnvelope {
            violation: ObservationEnvelopeViolationV1::InvalidFieldValue,
            field: Some("canonical_utf8".into()),
        },
    )
}

#[derive(Default)]
struct Indexer {
    pending: String,
    overlap: String,
    offset: i64,
    ordinal: i64,
}
impl Indexer {
    #[allow(clippy::too_many_arguments)]
    async fn push(
        &mut self,
        tx: &deadpool_postgres::Transaction<'_>,
        workspace: &WorkspaceId,
        epoch: &str,
        request: &str,
        id: &str,
        mut text: &str,
        write: bool,
    ) -> Result<(), Error> {
        while !text.is_empty() {
            let mut end = (64 * 1024 - self.pending.len()).min(text.len());
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            if end == 0 {
                self.flush(tx, workspace, epoch, request, id, write).await?;
                continue;
            }
            self.pending.push_str(&text[..end]);
            text = &text[end..];
            if self.pending.len() == 64 * 1024 {
                self.flush(tx, workspace, epoch, request, id, write).await?;
            }
        }
        Ok(())
    }
    async fn flush(
        &mut self,
        tx: &deadpool_postgres::Transaction<'_>,
        workspace: &WorkspaceId,
        epoch: &str,
        request: &str,
        id: &str,
        write: bool,
    ) -> Result<(), Error> {
        if self.pending.is_empty() {
            return Ok(());
        }
        if write {
            let search_start = self.offset - i64::try_from(self.overlap.len()).map_err(storage)?;
            let source = format!("{}{}", self.overlap, self.pending);
            let (folded, offsets) = hiroute_observation::text_index::fold(&source);
            let grams = hiroute_observation::text_index::literal_search_grams(&folded, 1..=3)
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>();
            let chunk_insert = tx
                .prepare_cached(
                    "INSERT INTO observation_query_content_chunk(workspace,control_epoch,request_id,content_id,ordinal,start_byte,body,search_start,folded,offsets,grams) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)",
                )
                .await
                .map_err(storage)?;
            tx.execute(
                &chunk_insert,
                &[
                    &workspace.as_str(),
                    &epoch,
                    &request,
                    &id,
                    &self.ordinal,
                    &self.offset,
                    &self.pending,
                    &search_start,
                    &folded,
                    &offsets,
                    &grams,
                ],
            )
            .await
            .map_err(storage)?;
            let proof = CanonicalDigest::of(&(self.ordinal, self.offset, &self.pending))
                .map_err(storage)?;
            let live_insert = tx
                .prepare_cached(
                    "INSERT INTO observation_tier2_live_chunk(workspace,control_epoch,request_id,content_id,ordinal,sha256) VALUES($1,$2,$3,$4,$5,$6)",
                )
                .await
                .map_err(storage)?;
            tx.execute(
                &live_insert,
                &[
                    &workspace.as_str(),
                    &epoch,
                    &request,
                    &id,
                    &self.ordinal,
                    &proof.as_str(),
                ],
            )
            .await
            .map_err(storage)?;
        }
        self.offset = self
            .offset
            .checked_add(i64::try_from(self.pending.len()).map_err(storage)?)
            .ok_or(Error::Corrupt)?;
        self.ordinal += 1;
        let mut start = self.pending.len().saturating_sub(1024);
        while !self.pending.is_char_boundary(start) {
            start += 1;
        }
        self.overlap = self.pending[start..].into();
        self.pending.clear();
        Ok(())
    }
}

pub(crate) async fn read_verified_legacy(
    tx: &Transaction<'_>,
    workspace: &WorkspaceId,
    epoch: &str,
    request: &str,
    id: &str,
    media: &str,
    budget: usize,
) -> Result<Option<Vec<u8>>, Error> {
    let proof=tx.query_opt("SELECT body_sha256 FROM observation_tier2_integrity WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND content_id=$4",&[&workspace.as_str(),&epoch,&request,&id]).await.map_err(storage)?;
    let Some(proof) = proof else {
        let published:bool=tx.query_one("SELECT EXISTS(SELECT 1 FROM observation_tier2_part WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND content_id=$4 AND published)",&[&workspace.as_str(),&epoch,&request,&id]).await.map_err(storage)?.get(0);
        return if published {
            Err(Error::Corrupt)
        } else {
            Ok(None)
        };
    };
    let sql = if textual(media) {
        "SELECT ordinal,convert_to(body,'UTF8') FROM observation_query_content_chunk WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND content_id=$4 AND ordinal>$5 ORDER BY ordinal LIMIT 32"
    } else {
        "SELECT ordinal,body FROM observation_tier2_chunk WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND content_id=$4 AND ordinal>$5 ORDER BY ordinal LIMIT 32"
    };
    let mut after = -1i64;
    let mut bytes = Vec::new();
    loop {
        let rows = tx
            .query(sql, &[&workspace.as_str(), &epoch, &request, &id, &after])
            .await
            .map_err(storage)?;
        if rows.is_empty() {
            break;
        }
        for row in rows {
            after = row.get(0);
            let part: Vec<u8> = row.get(1);
            if bytes
                .len()
                .checked_add(part.len())
                .is_none_or(|n| n > budget)
            {
                return Err(Error::InvalidQuery);
            }
            bytes.extend_from_slice(&part);
        }
    }
    if CanonicalDigest::of_bytes(&bytes).as_str() != proof.get::<_, String>(0) {
        return Err(Error::Corrupt);
    }
    Ok(Some(bytes))
}

#[allow(clippy::too_many_arguments)] // One authenticated block and its immutable coordinates.
pub(crate) async fn verify_live_chunk(
    tx: &Transaction<'_>,
    workspace: &WorkspaceId,
    epoch: &str,
    request: &str,
    id: &str,
    ordinal: i64,
    offset: i64,
    text: &str,
) -> Result<(), Error> {
    let row=tx.query_opt("SELECT sha256 FROM observation_tier2_live_chunk WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND content_id=$4 AND ordinal=$5",&[&workspace.as_str(),&epoch,&request,&id,&ordinal]).await.map_err(storage)?;
    if let Some(row) = row {
        if CanonicalDigest::of(&(ordinal, offset, text))
            .map_err(storage)?
            .as_str()
            != row.get::<_, String>(0)
        {
            return Err(Error::Corrupt);
        }
    } else {
        let published:bool=tx.query_one("SELECT EXISTS(SELECT 1 FROM observation_tier2_part WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND content_id=$4 AND published)",&[&workspace.as_str(),&epoch,&request,&id]).await.map_err(storage)?.get(0);
        if published {
            return Err(Error::Corrupt);
        }
    }
    Ok(())
}
