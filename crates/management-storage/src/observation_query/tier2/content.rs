//! One frozen content stream state machine. Request bodies never become a
//! second execution/usage record, and a terminal cannot erase prior loss.
use super::*;
use hiroute_observation::decode_canonical_content_bytes;
use prost::Message;

pub(super) enum Failure {
    Storage(Error),
    Reject(bool, ObservationNackDetailV1),
    RetainedCapacity { bytes: i64 },
}
impl From<Error> for Failure {
    fn from(value: Error) -> Self {
        Self::Storage(value)
    }
}
fn invalid(field: &str) -> Failure {
    Failure::Reject(
        false,
        ObservationNackDetailV1::InvalidEnvelope {
            violation: ObservationEnvelopeViolationV1::InvalidFieldValue,
            field: Some(field.into()),
        },
    )
}
fn coordinates(e: &ConversationContentEnvelopeV1) -> Result<String, Error> {
    encode(&(
        &e.producer,
        &e.correlation,
        e.direction,
        &e.attempt_id,
        &e.fork_id,
        &e.parent_transcript_root,
    ))
}

pub(super) fn part_metadata(e: &ConversationContentEnvelopeV1) -> ConversationContentEnvelopeV1 {
    let mut metadata = e.clone();
    metadata.sequence = 1;
    metadata.event_id = EventId::parse("tier2-part-metadata").expect("constant identifier");
    metadata.chunk_ordinal = None;
    metadata.canonical_bytes_base64 = None;
    metadata.loss_watermark = None;
    metadata.completeness_delta = None;
    metadata
}

pub(super) async fn apply(
    tx: &Transaction<'_>,
    workspace: &WorkspaceId,
    epoch: &str,
    e: &ConversationContentEnvelopeV1,
    authority: &Tier2ContentAuthority,
) -> Result<ObservationContentAcknowledgementV1, Failure> {
    e.validate().map_err(|_| invalid("envelope"))?;
    match super::super::fence::content_write(
        tx,
        workspace.as_str(),
        epoch,
        e.correlation.request_id.as_str(),
    )
    .await
    {
        Ok(()) => {}
        Err(Error::NotFound) => {
            return Err(Failure::Reject(
                true,
                ObservationNackDetailV1::MissingPrerequisite {
                    prerequisite_sequence: 1,
                    prerequisite_event_id: None,
                },
            ));
        }
        Err(Error::StalePreview) => return Err(invalid("retired_request")),
        Err(error) => return Err(error.into()),
    }
    let request = e.correlation.request_id.as_str();
    let direction = e.direction.as_str();
    let fork = e.fork_id.as_str();
    let live=tx.query_one("SELECT session_id,turn_id,started_at_ms,session_scope,correlation FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",&[&workspace.as_str(),&epoch,&request]).await.map_err(storage)?;
    let session_scope: SessionScopeV1 =
        decode(&serde_json::to_string(&live.get::<_, String>(3)).map_err(storage)?)?;
    let correlation: CorrelationProvenance =
        decode(&serde_json::to_string(&live.get::<_, String>(4)).map_err(storage)?)?;
    if live.get::<_, String>(0) != e.correlation.conversation_id.as_str()
        || live.get::<_, String>(1) != e.correlation.turn_id.as_str()
        || session_scope != e.correlation.session_scope
        || correlation != e.correlation.correlation_provenance
    {
        return Err(invalid("correlation"));
    }
    let expires = live
        .get::<_, i64>(2)
        .checked_add(
            super::super::capture_storage::retention_ms(tx, workspace.as_str(), epoch).await?,
        )
        .ok_or(Error::Corrupt)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|n| i64::try_from(n.as_millis()).ok())
        .ok_or(Error::Unavailable)?;
    let cutoff = super::super::capture_storage::cutoff(tx, workspace.as_str(), epoch, now).await?;
    if expires <= now || live.get::<_, i64>(2) <= cutoff {
        return Err(invalid("expired_request"));
    }
    if let Some(attempt) = &e.attempt_id {
        let observed:bool=tx.query_one("SELECT EXISTS(SELECT 1 FROM observation_query_request r CROSS JOIN LATERAL json_array_elements(r.timeline_facts::json) f WHERE r.workspace=$1 AND r.control_epoch=$2 AND r.request_id=$3 AND f->>'attempt_id'=$4 AND f->'fact'->>'kind'='attempt_started')",&[&workspace.as_str(),&epoch,&request,&attempt.as_str()]).await.map_err(storage)?.get(0);
        if !observed {
            return Err(Failure::Reject(
                true,
                ObservationNackDetailV1::MissingPrerequisite {
                    prerequisite_sequence: e.sequence.saturating_sub(1).max(1),
                    prerequisite_event_id: None,
                },
            ));
        }
    }
    let metadata = coordinates(e)?;
    let bundle = authority.version().encode_to_vec();
    if e.phase == ConversationContentPhaseV2::Begin {
        if let Some(parent) = &e.parent_transcript_root {
            let visible: bool = tx.query_one(
                "SELECT EXISTS (
                     SELECT 1 FROM observation_query_transcript t
                     JOIN observation_query_request r USING(workspace,control_epoch,request_id)
                     LEFT JOIN observation_tier2_capture f ON
                         (f.workspace,f.control_epoch,f.request_id,f.direction,f.fork_id)=
                         (t.workspace,t.control_epoch,t.request_id,t.root::jsonb->>'direction',t.root::jsonb->>'fork_id')
                     WHERE t.workspace=$1 AND t.control_epoch=$2 AND t.transcript_root=$3
                       AND r.session_id=$4 AND r.started_at_ms>$5
                       AND (f.expires_at_ms IS NULL OR f.expires_at_ms>$6)
                 )",
                &[&workspace.as_str(), &epoch, &parent.as_str(),
                  &e.correlation.conversation_id.as_str(), &cutoff, &now],
            ).await.map_err(storage)?.get(0);
            if !visible {
                return Err(Failure::Reject(
                    true,
                    ObservationNackDetailV1::UnknownTranscriptRoot {
                        request_id: request.into(),
                        direction: e.direction,
                        fork_id: fork.into(),
                        transcript_root: parent.to_string(),
                    },
                ));
            }
        }
        let input_anchor = super::super::input_anchor::begin(e)?;
        let inserted=tx.execute("INSERT INTO observation_tier2_capture(workspace,control_epoch,request_id,direction,fork_id,producer_id,producer_epoch,stream_id,begin_sequence,metadata,bundle,partial,expires_at_ms,input_anchor) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9::text::numeric,$10,$11,$12,$13,$14::text::jsonb) ON CONFLICT DO NOTHING",&[&workspace.as_str(),&epoch,&request,&direction,&fork,&e.producer.stream.producer_id.as_str(),&e.producer.stream.producer_epoch.as_str(),&e.producer.stream.stream_id.as_str(),&e.sequence.to_string(),&metadata,&bundle,&e.loss_watermark.is_some(),&expires,&input_anchor]).await.map_err(storage)?;
        if inserted == 0 {
            return Err(invalid("duplicate_begin"));
        }
        if e.direction == ConversationContentDirectionV2::RequestInput
            && e.capture.is_some()
            && e.correlation.session_scope == SessionScopeV1::Conversation
            && e.correlation.correlation_provenance != CorrelationProvenance::Unproven
        {
            tx.execute("INSERT INTO observation_tier2_context_owner(workspace,control_epoch,session_id,request_id) VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING",&[&workspace.as_str(),&epoch,&e.correlation.conversation_id.as_str(),&request]).await.map_err(storage)?;
        }
        super::super::content_state::request(tx, workspace.as_str(), epoch, request).await?;
        return Ok(ack(e, 0, vec![]));
    }
    let row = tx
        .query_opt(
            "SELECT metadata,bundle,next_chunk,state,active_content,expires_at_ms,
                input_anchor IS NOT NULL,
                CASE WHEN jsonb_typeof(input_anchor)='string' THEN input_anchor #>> '{}' END
         FROM observation_tier2_capture
         WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND direction=$4 AND fork_id=$5",
            &[&workspace.as_str(), &epoch, &request, &direction, &fork],
        )
        .await
        .map_err(storage)?;
    let Some(row) = row else {
        if super::super::capture_storage::fork_expired(
            tx,
            workspace.as_str(),
            epoch,
            request,
            direction,
            fork,
        )
        .await?
        {
            return Err(invalid("expired_capture"));
        }
        return Err(Failure::Reject(
            true,
            ObservationNackDetailV1::MissingPrerequisite {
                prerequisite_sequence: e.sequence.saturating_sub(1).max(1),
                prerequisite_event_id: None,
            },
        ));
    };
    if row.get::<_, String>(0) != metadata || row.get::<_, Vec<u8>>(1) != bundle {
        return Err(invalid("capture_identity"));
    }
    if row.get::<_, bool>(6)
        && row.get::<_, Option<&str>>(7) != super::super::input_anchor::witness(e)
    {
        return Err(invalid("input_anchor_id"));
    }
    if row.get::<_, String>(3) != "open" {
        return Err(invalid("terminal_capture"));
    }
    // A later policy extension cannot extend the deadline admitted at Begin.
    let expires = expires.min(row.get::<_, i64>(5));
    if expires <= now {
        return Err(invalid("expired_capture"));
    }
    let next = u32::try_from(row.get::<_, i64>(2)).map_err(|_| Error::Corrupt)?;
    let active: Option<String> = row.get(4);
    let mut blobs = Vec::new();
    match e.phase {
        ConversationContentPhaseV2::Append => {
            policy(e)?;
            let ordinal = e.chunk_ordinal.ok_or_else(|| invalid("chunk_ordinal"))?;
            if ordinal != next {
                return Err(Failure::Reject(
                    false,
                    ObservationNackDetailV1::ChunkOrdinalConflict {
                        request_id: request.into(),
                        direction: e.direction,
                        fork_id: fork.into(),
                        expected_chunk_ordinal: next,
                        rejected_chunk_ordinal: ordinal,
                    },
                ));
            }
            let id = e
                .content_id
                .as_ref()
                .ok_or_else(|| invalid("content_id"))?
                .as_str();
            if let Some(old) = active.as_deref().filter(|old| *old != id) {
                blobs.push(
                    publish::finish_part(tx, workspace, epoch, request, old, authority).await?,
                );
            }
            let skip=e.direction==ConversationContentDirectionV2::RequestInput&&e.capture.as_ref().is_some_and(|c|c.context_only)&&!tx.query_one("SELECT EXISTS(SELECT 1 FROM observation_tier2_context_owner WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3 AND request_id=$4)",&[&workspace.as_str(),&epoch,&e.correlation.conversation_id.as_str(),&request]).await.map_err(storage)?.get::<_,bool>(0);
            let mut new_active = None;
            if !skip {
                let expired:bool=tx.query_one("SELECT EXISTS(SELECT 1 FROM observation_query_content_tombstone WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND content_id=$4)",&[&workspace.as_str(),&epoch,&request,&id]).await.map_err(storage)?.get(0);
                if expired {
                    return Err(invalid("expired_content"));
                }
                let message_id = e
                    .message_instance_id
                    .as_ref()
                    .ok_or(Error::Corrupt)?
                    .as_str();
                let role = e.message_role.as_deref().ok_or(Error::Corrupt)?;
                let conflict:bool=tx.query_one("SELECT EXISTS(SELECT 1 FROM observation_tier2_part WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND metadata::jsonb->>'direction'=$4 AND metadata::jsonb->>'fork_id'=$5 AND metadata::jsonb->>'message_ordinal'=$6 AND (metadata::jsonb->>'message_instance_id' IS DISTINCT FROM $7::text OR metadata::jsonb->>'message_role' IS DISTINCT FROM $8::text))",&[&workspace.as_str(),&epoch,&request,&direction,&fork,&e.message_ordinal.ok_or(Error::Corrupt)?.to_string(),&message_id,&role]).await.map_err(storage)?.get(0);
                if conflict {
                    return Err(invalid("message_occurrence_identity"));
                }
                let occupied=tx.query_opt("SELECT content_id,metadata FROM observation_tier2_part WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND metadata::jsonb->>'direction'=$4 AND metadata::jsonb->>'fork_id'=$5 AND metadata::jsonb->>'message_ordinal'=$6 AND metadata::jsonb->>'part_ordinal'=$7",&[&workspace.as_str(),&epoch,&request,&direction,&fork,&e.message_ordinal.ok_or(Error::Corrupt)?.to_string(),&e.part_ordinal.ok_or(Error::Corrupt)?.to_string()]).await.map_err(storage)?;
                if let Some(occupied) = occupied
                    && occupied.get::<_, String>(0) != id
                {
                    return Err(Failure::Reject(
                        false,
                        ObservationNackDetailV1::ImmutableProjectionConflict {
                            projection_key: format!("content_ordinal:{request}:{direction}:{fork}"),
                            existing_digest: CanonicalDigest::of_bytes(
                                occupied.get::<_, String>(1).as_bytes(),
                            )
                            .to_string(),
                            rejected_digest: CanonicalDigest::of(&part_metadata(e))
                                .map_err(storage)?
                                .to_string(),
                        },
                    ));
                }
                let mut part = part_metadata(e);
                let existing=tx.query_opt("SELECT metadata,byte_count,published,expires_at_ms FROM observation_tier2_part WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND content_id=$4",&[&workspace.as_str(),&epoch,&request,&id]).await.map_err(storage)?;
                let count = if let Some(old) = existing {
                    let original: ConversationContentEnvelopeV1 = decode(&old.get::<_, String>(0))?;
                    part.occurred_at_unix_nanos = original.occurred_at_unix_nanos;
                    if old.get::<_, i64>(3) <= now {
                        return Err(invalid("expired_content"));
                    }
                    if original != part || old.get::<_, bool>(2) {
                        return Err(invalid("immutable_content"));
                    }
                    old.get::<_, i64>(1)
                } else {
                    tx.execute("INSERT INTO observation_tier2_part(workspace,control_epoch,request_id,content_id,metadata,expires_at_ms) VALUES($1,$2,$3,$4,$5,$6)",&[&workspace.as_str(),&epoch,&request,&id,&encode(&part)?,&expires]).await.map_err(storage)?;
                    0
                };
                let bytes = decode_canonical_content_bytes(
                    e.canonical_bytes_base64
                        .as_deref()
                        .ok_or_else(|| invalid("canonical_bytes_base64"))?,
                )
                .map_err(|_| invalid("canonical_bytes_base64"))?;
                let chunk_bytes = i64::try_from(bytes.len()).map_err(|_| Error::Corrupt)?;
                let total = count.checked_add(chunk_bytes).ok_or(Error::Corrupt)?;
                if e.content_ref
                    .as_ref()
                    .is_some_and(|r| u64::try_from(total).map_or(true, |n| n > r.byte_count))
                {
                    return Err(invalid("byte_count"));
                }
                tx.execute("INSERT INTO observation_tier2_chunk(workspace,control_epoch,request_id,content_id,ordinal,body,sha256) VALUES($1,$2,$3,$4,$5,$6,$7)",&[&workspace.as_str(),&epoch,&request,&id,&i64::from(ordinal),&bytes,&CanonicalDigest::of_bytes(&bytes).as_str()])
                    .await
                    .map_err(|error| {
                        if super::is_retained_capacity(&error) {
                            Failure::RetainedCapacity { bytes: chunk_bytes }
                        } else {
                            Failure::Storage(storage(error))
                        }
                    })?;
                tx.execute("UPDATE observation_tier2_part SET byte_count=$5 WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND content_id=$4",&[&workspace.as_str(),&epoch,&request,&id,&total]).await.map_err(storage)?;
                new_active = Some(id.to_owned());
                if e.content_ref
                    .as_ref()
                    .is_some_and(|r| r.byte_count == total as u64)
                {
                    blobs.push(
                        publish::finish_part(tx, workspace, epoch, request, id, authority).await?,
                    );
                    new_active = None;
                }
            }
            let next = next
                .checked_add(1)
                .ok_or_else(|| invalid("chunk_ordinal"))?;
            tx.execute("UPDATE observation_tier2_capture SET next_chunk=$6,active_content=$7 WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND direction=$4 AND fork_id=$5",&[&workspace.as_str(),&epoch,&request,&direction,&fork,&i64::from(next),&new_active]).await.map_err(storage)?;
            Ok(ack(e, next, blobs))
        }
        ConversationContentPhaseV2::Finish | ConversationContentPhaseV2::Abort => {
            if let Some(id) = active {
                blobs.push(
                    publish::finish_part(tx, workspace, epoch, request, &id, authority).await?,
                );
            }
            let root = e
                .result_transcript_root
                .as_ref()
                .ok_or_else(|| invalid("result_transcript_root"))?;
            tx.execute("UPDATE observation_tier2_capture SET state=$6,terminal_sequence=$7::text::numeric,partial=partial OR $8,active_content=NULL WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND direction=$4 AND fork_id=$5",&[&workspace.as_str(),&epoch,&request,&direction,&fork,&e.phase.as_str(),&e.sequence.to_string(),&(e.phase==ConversationContentPhaseV2::Abort||e.loss_watermark.is_some())]).await.map_err(storage)?;
            super::super::tier2_write::put_transcript(
                tx,
                workspace,
                epoch,
                &ObservationTranscriptRootV2 {
                    transcript_root: root.to_string(),
                    request_id: e.correlation.request_id.clone(),
                    fork_id: e.fork_id.clone(),
                    direction: direction.into(),
                    state: e.phase.as_str().into(),
                },
                e.parent_transcript_root.as_ref().map(|r| r.as_str()),
                i64::try_from(e.occurred_at_unix_nanos / 1_000_000)
                    .map_err(|_| Error::InvalidQuery)?,
            )
            .await?;
            let mut result = ack(e, next, blobs);
            result.transcript_root = Some(root.to_string());
            Ok(result)
        }
        ConversationContentPhaseV2::Begin => Err(invalid("phase")),
    }
}

fn ack(
    e: &ConversationContentEnvelopeV1,
    next: u32,
    blobs: Vec<ObservationBlobAcknowledgementV1>,
) -> ObservationContentAcknowledgementV1 {
    ObservationContentAcknowledgementV1 {
        request_id: e.correlation.request_id.to_string(),
        direction: e.direction,
        fork_id: e.fork_id.clone(),
        next_chunk_ordinal: next,
        transcript_root: None,
        delta_parent_transcript_root: e.parent_transcript_root.as_ref().map(ToString::to_string),
        acknowledged_blobs: blobs,
    }
}
fn policy(e: &ConversationContentEnvelopeV1) -> Result<(), Failure> {
    // Mirror the existing producer's capture surface. Opaque provider state,
    // system/developer/setup and execution-private ownership have no kind here.
    if !matches!(e.message_role.as_deref(), Some("user" | "assistant")) {
        return Err(invalid("message_role"));
    }
    let kind = e
        .content_kind
        .as_deref()
        .ok_or_else(|| invalid("content_kind"))?;
    let media = e
        .canonical_media_type
        .as_deref()
        .ok_or_else(|| invalid("canonical_media_type"))?;
    let allowed = match e.direction {
        ConversationContentDirectionV2::RequestInput => matches!(
            kind,
            "message_name"
                | "text"
                | "image_url"
                | "image_base64"
                | "tool_call_id"
                | "tool_call_namespace"
                | "tool_call_name"
                | "tool_call_arguments"
                | "tool_result_id"
                | "tool_result_error"
                | "tool_result_text"
                | "tool_result_json"
                | "reasoning"
        ),
        ConversationContentDirectionV2::ResponseDelivered => {
            matches!(
                kind,
                "text_annotation"
                    | "text_finished"
                    | "reasoning_finished"
                    | "refusal_finished"
                    | "web_search"
                    | "content_block_started"
                    | "text_delta"
                    | "reasoning_delta"
                    | "refusal_delta"
                    | "tool_call_started"
                    | "tool_arguments_delta"
                    | "tool_call_finished"
            ) && matches!(
                media,
                CANONICAL_RESPONSE_CONTENT_MEDIA_TYPE_V1 | SEMANTIC_TERMINAL_CONTENT_MEDIA_TYPE_V1
            )
        }
    };
    if !allowed {
        return Err(invalid("content_kind"));
    }
    Ok(())
}
