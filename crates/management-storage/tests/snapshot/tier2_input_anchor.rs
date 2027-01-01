//! Real Tier 1/2 publication and catalog reads. Visibility faults are seeded in
//! the owned fixture.
use super::*;
use hiroute_management_storage::{PgConfig, observation_query::PgObservationStore};
use hiroute_observation::DigestAuthority;
use serde_json::Value;
use std::{collections::BTreeSet, sync::Arc};
use tokio_postgres::Client;

const INPUT: &str = "anchored-input-occurrence";
const SOURCE: &str = "anchor-original";
const CONTINUATION: &str = "anchor-continuation";
const NO_APPEND: &str = "anchor-empty-continuation";
const SESSION: &str = "anchor-session";

struct Part<'a> {
    occurrence: &'a str,
    kind: &'a str,
    context_only: bool,
}

#[allow(clippy::too_many_arguments)]
fn capture(
    version: &v1::BundleVersion,
    digester: &DigestAuthority,
    request: &str,
    sequence: u64,
    now_ms: i64,
    parent: Option<&str>,
    root: &str,
    parts: &[Part<'_>],
) -> Vec<Value> {
    let envelope = |sequence: u64, phase: &str| {
        json!({
            "schema_version": CONVERSATION_CONTENT_SCHEMA_V2,
            "schema_digest": CONVERSATION_CONTENT_PORT_DIGEST_V2,
            "channel": "conversation_content", "sequence": sequence,
            "event_id": format!("anchor-event-{sequence}"),
            "producer": {"component":"gateway-content", "revision":"anchor-regression",
                "producer_id":"producer-content", "producer_epoch":"epoch-content", "stream_id":"stream-content"},
            "correlation": {"workspace_id":version.workspace_id, "conversation_id":SESSION, "request_id":request,
                "turn_id":"anchor-turn", "session_scope":"conversation", "correlation_provenance":"agent_supplied"},
            "direction":"request_input", "phase":phase, "fork_id":"input-fork",
            "parent_transcript_root":parent,
            "capture":{"boundary_verified":true,"context_only":false,"input_anchor_id":INPUT},
            "occurred_at_unix_nanos": u64::try_from(now_ms).unwrap() * 1_000_000 + sequence
        })
    };
    let mut result = vec![envelope(sequence, "begin")];
    for (ordinal, part) in parts.iter().enumerate() {
        let sequence = sequence + 1 + ordinal as u64;
        let mut append = envelope(sequence, "append");
        append["message_instance_id"] = json!(part.occurrence);
        append["message_role"] = json!("user");
        append["message_ordinal"] = json!(ordinal);
        append["chunk_ordinal"] = json!(ordinal);
        append["part_ordinal"] = json!(0);
        append["content_id"] = json!(format!("anchor-content-{sequence}"));
        append["content_kind"] = json!(part.kind);
        append["capture"]["context_only"] = json!(part.context_only);
        append["canonical_media_type"] = json!("text/plain");
        append["canonical_bytes_base64"] = json!("YWJj");
        append["content_blob_digest"] = json!(digester.content_blob_digest("text/plain", b"abc"));
        result.push(append);
    }
    let mut finish = envelope(sequence + result.len() as u64, "finish");
    finish["result_transcript_root"] = json!(root);
    finish["completeness_delta"] = json!("complete");
    result.push(finish);
    result
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn verify(
    pool: &PgPool,
    db: &Client,
    store: &PgTier2Store,
    instance: &v1::InstanceIdentity,
    grant: &Tier2HolderGrant,
    version: &v1::BundleVersion,
    publication: &PublicationRecordV1,
    digester: &DigestAuthority,
    config: PgConfig,
) {
    let now = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    let workspace = WorkspaceId::parse(version.workspace_id.clone()).unwrap();
    let ws = workspace.as_str();
    let epoch = &version.control_epoch;
    let duplicate = "anchor-ambiguous-owner";
    for (request, started) in [
        (SOURCE, now - 3000),
        (CONTINUATION, now - 1000),
        (NO_APPEND, now - 500),
        (duplicate, now - 2000),
    ] {
        let correlation = json!({ "workspace_id":ws, "conversation_id":SESSION, "request_id":request,
            "turn_id":"anchor-turn", "session_scope":"conversation", "correlation_provenance":"agent_supplied" });
        commit_origin(
            pool,
            instance,
            version,
            publication,
            &correlation,
            u64::try_from(started).unwrap() * 1_000_000,
        )
        .await;
    }
    let source_root = format!("transcript-{}", "23".repeat(32));
    let continuation_root = format!("transcript-{}", "24".repeat(32));
    let source_part = [Part {
        occurrence: INPUT,
        kind: "text",
        context_only: false,
    }];
    let source = capture(
        version,
        digester,
        SOURCE,
        6,
        now,
        None,
        &source_root,
        &source_part,
    );
    let continuation = capture(
        version,
        digester,
        CONTINUATION,
        9,
        now,
        None,
        &continuation_root,
        &[
            Part {
                occurrence: "tool-result-a",
                kind: "tool_result_text",
                context_only: false,
            },
            Part {
                occurrence: "tool-result-b",
                kind: "tool_result_text",
                context_only: false,
            },
            Part {
                occurrence: INPUT,
                kind: "text",
                context_only: true,
            },
        ],
    );
    // Same content stream uses the already-accounted capacity fixture prefix.
    receive_ack(store, instance, grant, version, &source[0]).await;
    let mut contradictory = source[1].clone();
    contradictory["capture"]["input_anchor_id"] = json!("different-anchor");
    let record = Tier2Record::from_gateway_payload(
        &serde_json::to_vec(&contradictory).unwrap(),
        version.clone(),
    )
    .unwrap();
    let rejected = store
        .receive_for_instance(
            &[record],
            instance,
            &[Some(grant.clone())],
            Instant::now() + Duration::from_secs(5),
        )
        .await
        .unwrap();
    assert!(
        matches!(&rejected[..], [IngestOutcome::Nack(nack)] if matches!(
            &nack.detail, ObservationNackDetailV1::InvalidEnvelope { field: Some(field), .. } if field == "input_anchor_id"
        ))
    );
    for envelope in source[1..].iter().chain(&continuation) {
        receive_ack(store, instance, grant, version, envelope).await;
    }
    receive_ack(store, instance, grant, version, &continuation[0]).await;
    let saved = db.query_one(
        "SELECT input_anchor #>> '{}' FROM observation_tier2_capture WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",
        &[&ws, &epoch, &CONTINUATION],
    ).await.unwrap();
    assert_eq!(saved.get::<_, String>(0), INPUT);

    let query_store = PgObservationStore::open(
        config,
        epoch.clone(),
        Arc::new(DigestAuthority::new([41; 32])),
    )
    .unwrap();
    let reader = ObservationReaderContext::local_user(
        workspace.clone(),
        "reader".into(),
        1,
        now + 10_000,
        true,
        false,
    )
    .unwrap();
    let mut query = ObservationCatalogQueryV2 {
        request_id: LogicalRequestId::parse(CONTINUATION).unwrap(),
        limit: 1,
        cursor: None,
        include_input_selection: false,
        include_semantic_metadata: false,
    };
    let page = |query: &ObservationCatalogQueryV2| {
        query_store.observed_catalog(&reader, query, now).unwrap()
    };
    assert!(page(&query).input_anchor.is_none());
    query.include_semantic_metadata = true;
    let first = page(&query);
    let expected = Some(ObservationInputAnchorV1 {
        source_request_id: LogicalRequestId::parse(SOURCE).unwrap(),
        message_occurrence_id: INPUT.into(),
    });
    assert_eq!(first.input_anchor, expected);
    assert_eq!(first.contents[0].kind, "tool_result_text");
    let second = ObservationCatalogQueryV2 {
        cursor: first.next_cursor,
        ..query.clone()
    };
    assert!(second.cursor.is_some());
    assert_eq!(page(&second).input_anchor, expected);
    let body = ObservationContentQueryV2 {
        request_id: LogicalRequestId::parse(SOURCE).unwrap(),
        content_id: "anchor-content-7".into(),
        cursor: None,
        anchor_offset: None,
    };
    let body = query_store
        .observed_content_page(&reader, &body, now)
        .unwrap();
    assert_eq!(body.message_occurrence_id, INPUT);
    assert_eq!(body.chunks[0].text, "abc");

    // A direct parent and retained Begin witness suffice for an empty input fork.
    let empty_root = format!("transcript-{}", "26".repeat(32));
    for envelope in capture(
        version,
        digester,
        NO_APPEND,
        14,
        now,
        Some(&source_root),
        &empty_root,
        &[],
    ) {
        receive_ack(store, instance, grant, version, &envelope).await;
    }
    let empty = page(&ObservationCatalogQueryV2 {
        request_id: LogicalRequestId::parse(NO_APPEND).unwrap(),
        ..query.clone()
    });
    assert!(empty.contents.is_empty());
    assert_eq!(empty.input_anchor, expected);

    // A legacy capture can use only unanimously retained Append witnesses.
    db.execute("UPDATE observation_tier2_capture SET input_anchor=NULL WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3", &[&ws, &epoch, &CONTINUATION]).await.unwrap();
    assert_eq!(page(&query).input_anchor, expected);
    db.execute("UPDATE observation_tier2_capture SET input_anchor='null'::jsonb WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3", &[&ws, &epoch, &CONTINUATION]).await.unwrap();
    assert!(page(&query).input_anchor.is_none());
    db.execute("UPDATE observation_tier2_capture SET input_anchor=NULL WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3", &[&ws, &epoch, &CONTINUATION]).await.unwrap();
    db.execute("UPDATE observation_tier2_part SET metadata=jsonb_set(metadata::jsonb,'{capture,input_anchor_id}','\"unrelated\"')::text WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND content_id='anchor-content-10'", &[&ws, &epoch, &CONTINUATION]).await.unwrap();
    let gap = page(&query);
    assert!(gap.input_anchor.is_none() && gap.roots_partial);
    db.execute("UPDATE observation_tier2_capture SET input_anchor=to_jsonb($4::text) WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3", &[&ws, &epoch, &CONTINUATION, &INPUT]).await.unwrap();

    let other = WorkspaceId::parse("t35/other-anchor-workspace").unwrap();
    let outside =
        ObservationReaderContext::local_user(other, "reader".into(), 1, now + 10_000, true, false)
            .unwrap();
    assert!(
        query_store
            .observed_catalog(&outside, &query, now)
            .unwrap()
            .input_anchor
            .is_none()
    );
    for (request, run) in [(CONTINUATION, "run-continuation"), (SOURCE, "run-original")] {
        db.execute("INSERT INTO observation_query_relation(workspace,control_epoch,request_id,run_id,body,scope_digest) VALUES($1,$2,$3,$4,'{}','anchor-scope')", &[&ws, &epoch, &request, &run]).await.unwrap();
    }
    let restricted = |runs: &[&str]| {
        ObservationReaderContext::run_scoped(
            workspace.clone(),
            "reader".into(),
            1,
            now + 10_000,
            runs.iter()
                .map(|run| (*run).to_owned())
                .collect::<BTreeSet<_>>(),
            true,
            false,
        )
        .unwrap()
    };
    let redacted = query_store
        .observed_catalog(&restricted(&["run-continuation"]), &query, now)
        .unwrap();
    assert!(redacted.input_anchor.is_none() && redacted.roots_partial);
    assert_eq!(
        query_store
            .observed_catalog(
                &restricted(&["run-continuation", "run-original"]),
                &query,
                now
            )
            .unwrap()
            .input_anchor,
        expected
    );

    db.execute("UPDATE observation_tier2_capture SET expires_at_ms=$4 WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3", &[&ws, &epoch, &SOURCE, &now]).await.unwrap();
    assert!(page(&query).input_anchor.is_none());
    assert!(matches!(
        query_store.observed_catalog(&reader, &second, now),
        Err(ObservationQueryError::StalePreview)
    ));
    db.execute("UPDATE observation_tier2_capture SET expires_at_ms=$4 WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3", &[&ws, &epoch, &SOURCE, &(now + 20_000)]).await.unwrap();
    db.execute("INSERT INTO observation_query_tombstone(workspace,control_epoch,request_id,session_id,content_only,delete_rollups,deleted_at_ms) VALUES($1,$2,$3,$4,true,false,$5)", &[&ws, &epoch, &SOURCE, &SESSION, &now]).await.unwrap();
    assert!(page(&query).input_anchor.is_none());
    db.execute("DELETE FROM observation_query_tombstone WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3", &[&ws, &epoch, &SOURCE]).await.unwrap();

    // A different original fork cannot be picked by time or authorization.
    let duplicate_root = format!("transcript-{}", "25".repeat(32));
    for envelope in capture(
        version,
        digester,
        duplicate,
        16,
        now,
        Some(&source_root),
        &duplicate_root,
        &source_part,
    ) {
        receive_ack(store, instance, grant, version, &envelope).await;
    }
    let ambiguous = page(&query);
    assert!(ambiguous.input_anchor.is_none() && ambiguous.roots_partial);
}
