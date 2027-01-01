use hiroute_domain::*;
use hiroute_observation::{
    DigestAuthority, LocalObservationStore,
    text_index::TextIndexBuilder,
    writer::{IngestOutcome, ObservationCommitPort},
};

pub fn ingest_local(
    store: &LocalObservationStore,
    authority: &DigestAuthority,
    fact: &ExecutionFactEnvelopeV1,
    text: &str,
    now: i64,
) -> String {
    let stream = ObservationStreamV1 {
        producer_id: ProducerId::parse("t95-content").unwrap(),
        producer_epoch: ProducerEpoch::parse("t95-content-epoch").unwrap(),
        stream_id: StreamId::parse("t95-content-stream").unwrap(),
    };
    let correlation = ContentCorrelationV2 {
        workspace_id: fact.correlation.workspace_id.clone(),
        conversation_id: fact.correlation.conversation_id.clone(),
        request_id: fact.correlation.request_id.clone(),
        turn_id: fact.correlation.turn_id.clone(),
        session_scope: fact.correlation.session_scope,
        correlation_provenance: fact.correlation.correlation_provenance,
    };
    let base = |sequence, phase| ConversationContentEnvelopeV1 {
        schema_version: CONVERSATION_CONTENT_SCHEMA_V2.into(),
        schema_digest: CONVERSATION_CONTENT_PORT_DIGEST_V2.into(),
        channel: ConversationContentChannelV2::ConversationContent,
        producer: ObservationProducerV2 {
            component: "gateway-content".into(),
            revision: "t95-fixture".into(),
            stream: stream.clone(),
        },
        sequence,
        event_id: EventId::parse(format!("t95-body-{sequence}")).unwrap(),
        correlation: correlation.clone(),
        direction: ConversationContentDirectionV2::RequestInput,
        phase,
        attempt_id: None,
        fork_id: "fork-request".into(),
        parent_transcript_root: None,
        result_transcript_root: None,
        message_instance_id: None,
        message_role: None,
        content_kind: None,
        content_id: None,
        content_blob_digest: None,
        message_ordinal: None,
        part_ordinal: None,
        chunk_ordinal: None,
        capture: None,
        transport_frame_id: None,
        canonical_media_type: None,
        canonical_bytes_base64: None,
        content_ref: None,
        downstream_delivery: None,
        abort_reason: None,
        occurred_at_unix_nanos: (now as u64) * 1_000_000 + sequence,
        loss_watermark: None,
        completeness_delta: None,
    };
    let ack = |e: &ConversationContentEnvelopeV1| {
        let result = store.ingest_content(e, &[]).unwrap();
        assert!(matches!(result, IngestOutcome::Ack(_)), "{result:?}")
    };
    ack(&base(1, ConversationContentPhaseV2::Begin));
    let digest = authority.content_blob_digest("text/plain", text.as_bytes());
    let mut sequence = 2;
    for (ordinal, chunk) in text.as_bytes().chunks(48 * 1024).enumerate() {
        let mut e = base(sequence, ConversationContentPhaseV2::Append);
        e.message_instance_id = Some(MessageInstanceId::parse("message-example").unwrap());
        e.message_role = Some("user".into());
        e.content_kind = Some("text".into());
        e.content_id = Some(ContentId::parse("content-example").unwrap());
        e.content_blob_digest = Some(digest.clone());
        e.message_ordinal = Some(0);
        e.part_ordinal = Some(0);
        e.chunk_ordinal = Some(ordinal as u32);
        e.canonical_media_type = Some("text/plain".into());
        e.canonical_bytes_base64 = Some(base64(chunk));
        e.content_ref = Some(ContentRefV2 {
            content_id: e.content_id.clone().unwrap(),
            digest: digest.clone(),
            byte_count: text.len() as u64,
            media_type: "text/plain".into(),
        });
        ack(&e);
        sequence += 1;
    }
    let root = format!("transcript-{}", "17".repeat(32));
    let mut finish = base(sequence, ConversationContentPhaseV2::Finish);
    finish.result_transcript_root = Some(TranscriptRoot::parse(root.clone()).unwrap());
    finish.completeness_delta = Some(ContentCompletenessDeltaV2::Complete);
    ack(&finish);
    let mut index = TextIndexBuilder::new(store).unwrap();
    for _ in 0..20 {
        index.cycle(store).unwrap();
    }
    root
}
fn base64(bytes: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::new();
    for c in bytes.chunks(3) {
        let (a, b, d) = (
            c[0],
            c.get(1).copied().unwrap_or(0),
            c.get(2).copied().unwrap_or(0),
        );
        s.push(A[(a >> 2) as usize] as char);
        s.push(A[(((a & 3) << 4) | (b >> 4)) as usize] as char);
        s.push(if c.len() > 1 {
            A[(((b & 15) << 2) | (d >> 6)) as usize] as char
        } else {
            '='
        });
        s.push(if c.len() > 2 {
            A[(d & 63) as usize] as char
        } else {
            '='
        });
    }
    s
}
