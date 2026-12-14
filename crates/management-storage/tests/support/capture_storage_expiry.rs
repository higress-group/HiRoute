use super::*;
use serde_json::json;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an exclusive owned native PostgreSQL fixture"]
async fn capture_storage_manual_expiry_preserves_live_siblings_and_explicit_deletion() {
    let (pool, store, workspace, epoch) = setup("mixed-deadlines").await;
    let started = 4 * DAY;
    let now = started + DAY;
    let live_until = started + 7 * DAY;
    let owner = ObservationPrincipalV1::local_user(workspace.clone());
    let reader = reader(&workspace, now);
    store
        .set_capture_storage_policy(&reader, &owner, 0, MIB, 1, started)
        .unwrap();

    let id = "mixed-request";
    let request_id = LogicalRequestId::parse(id).unwrap();
    let old_wire = legacy_upload(id, b"retire this wire attempt");
    request(&pool, &workspace, &epoch, id, started, &old_wire).await;
    let mut second: serde_json::Value =
        serde_json::from_slice(&legacy_upload(id, b"keep this wire attempt")).unwrap();
    second["attempt_ordinal"] = json!(2);
    let live_wire = serde_json::to_vec(&second).unwrap();
    let db = pool.get().await.unwrap();
    db.execute(
        "INSERT INTO observation_query_legacy_session(workspace,control_epoch,session_id,agent_id,
             correlation,started_at_ms,updated_at_ms,facts_completeness,content_completeness)
         VALUES($1,$2,'capture-storage-session','','unproven',$3,$3,'complete','unknown')",
        &[&workspace.as_str(), &epoch, &started],
    )
    .await
    .unwrap();
    db.execute(
        "UPDATE observation_upstream_wire SET expires_at_ms=$4
         WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",
        &[&workspace.as_str(), &epoch, &id, &now],
    )
    .await
    .unwrap();

    let extension = store
        .set_capture_storage_policy(&reader, &owner, 1, MIB, 7, started + DAY / 2)
        .unwrap();
    assert!(!extension.cleanup_pending);
    db.execute(
        "INSERT INTO observation_upstream_wire(workspace,control_epoch,request_id,attempt_ordinal,
             capture_id,digest,source_bundle,body,expires_at_ms)
         VALUES($1,$2,$3,2,'mixed-wire-live',$4,''::bytea,$5,$6)",
        &[
            &workspace.as_str(),
            &epoch,
            &id,
            &CanonicalDigest::of_bytes(&live_wire).as_str(),
            &live_wire,
            &live_until,
        ],
    )
    .await
    .unwrap();

    db.execute(
        "INSERT INTO observation_tier2_capture(workspace,control_epoch,request_id,direction,
             fork_id,producer_id,producer_epoch,stream_id,begin_sequence,metadata,bundle,
             state,active_content,expires_at_ms)
         VALUES
         ($1,$2,$3,'request_input','old','p','e','s',1,'{}',''::bytea,'finish',NULL,$4),
         ($1,$2,$3,'response_delivered','live','p','e','s',2,'{}',''::bytea,'finish',NULL,$5),
         ($1,$2,$3,'response_delivered','open','p','e','s',3,'{}',''::bytea,'open','old-stage',$5),
         ($1,$2,$3,'response_delivered','staging','p','e','s',4,'{}',''::bytea,'open','live-stage',$5)",
        &[&workspace.as_str(), &epoch, &id, &now, &live_until],
    ).await.unwrap();
    db.execute(
        "INSERT INTO observation_tier2_part(workspace,control_epoch,request_id,content_id,
             metadata,byte_count,expires_at_ms)
         VALUES
         ($1,$2,$3,'old-stage','{\"direction\":\"response_delivered\",\"fork_id\":\"open\",\"message_ordinal\":0,\"part_ordinal\":0}',3,$4),
         ($1,$2,$3,'live-stage','{\"direction\":\"response_delivered\",\"fork_id\":\"staging\",\"message_ordinal\":0,\"part_ordinal\":0}',4,$5)",
        &[&workspace.as_str(), &epoch, &id, &now, &live_until],
    ).await.unwrap();
    db.execute(
        "INSERT INTO observation_tier2_chunk(workspace,control_epoch,request_id,content_id,
             ordinal,body,sha256)
         VALUES ($1,$2,$3,'old-stage',0,'old'::bytea,'fixture'),
                ($1,$2,$3,'live-stage',0,'live'::bytea,'fixture')",
        &[&workspace.as_str(), &epoch, &id],
    )
    .await
    .unwrap();
    let old_root = transcript(&request_id, "old", "request_input");
    let live_root = transcript(&request_id, "live", "response_delivered");
    for root in [&old_root, &live_root] {
        pool.put_observation_transcript_root(&workspace, &epoch, root, None, started)
            .await
            .unwrap();
    }
    let authority = DigestAuthority::new([73; 32]);
    for (content, expires) in [("old-text", now), ("live-text", live_until)] {
        pool.put_observation_text(
            &workspace,
            &epoch,
            &request_id,
            content,
            content,
            ConversationContentDirectionV2::ResponseDelivered,
            content,
            expires,
            &authority,
        )
        .await
        .unwrap();
    }
    let catalog = ObservationCatalogQueryV2 {
        request_id: request_id.clone(),
        limit: 4,
        cursor: None,
        include_input_selection: false,
        include_semantic_metadata: false,
    };
    let before = store.observed_catalog(&reader, &catalog, now).unwrap();
    assert_eq!(
        before.transcript_roots.as_slice(),
        std::slice::from_ref(&live_root.transcript_root)
    );
    let visibility = async || {
        db.query_one(
            "SELECT visibility FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2",
            &[&workspace.as_str(), &epoch],
        )
        .await
        .unwrap()
        .get::<_, i64>(0)
    };
    let version = visibility().await;
    let cleaned = store
        .cleanup_capture_storage(&reader, &owner, 2, now)
        .unwrap();
    assert!(!cleaned.cleanup_pending);
    assert_eq!(cleaned.last_cleanup_bytes, old_wire.len() as u64 + 3);
    assert_eq!(cleaned.retained_bytes, live_wire.len() as u64 + 4);
    assert_eq!(visibility().await, version + 1);
    let empty = store
        .cleanup_capture_storage(&reader, &owner, 2, now)
        .unwrap();
    assert_eq!(empty.last_cleanup_bytes, 0);
    assert_eq!(empty.last_cleanup_at_ms, Some(now));
    assert_eq!(visibility().await, version + 1);

    let page = store
        .upstream_wire_captures(&reader, &request_id, None, 4, now)
        .unwrap();
    assert_eq!(page.attempts.len(), 1);
    assert_eq!(page.attempts[0].attempt_ordinal, 2);
    assert_eq!(page.attempts[0].payload, second);
    let after = store.observed_catalog(&reader, &catalog, now).unwrap();
    assert_eq!(after.transcript_roots, before.transcript_roots);
    assert_eq!(
        after.content_completeness,
        Some(ContentCompleteness::Partial)
    );
    let content = ObservationContentQueryV2 {
        request_id: request_id.clone(),
        content_id: "live-text".into(),
        cursor: None,
        anchor_offset: None,
    };
    let page = store.observed_content_page(&reader, &content, now).unwrap();
    assert_eq!(page.chunks[0].text, "live-text");
    assert!(matches!(
        store.observed_content_page(
            &reader,
            &ObservationContentQueryV2 {
                content_id: "old-text".into(),
                ..content.clone()
            },
            now
        ),
        Err(ObservationQueryError::NotFound)
    ));
    assert!(matches!(
        pool.put_observation_transcript_root(&workspace, &epoch, &old_root, None, started)
            .await,
        Err(ObservationQueryError::StalePreview)
    ));
    let stage = db.query(
        "SELECT content_id,body FROM observation_tier2_chunk WHERE workspace=$1 AND control_epoch=$2",
        &[&workspace.as_str(), &epoch],
    ).await.unwrap();
    assert_eq!(stage.len(), 1);
    assert_eq!(stage[0].get::<_, String>(0), "live-stage");
    assert_eq!(stage[0].get::<_, Vec<u8>>(1).as_slice(), b"live");
    let captures = db
        .query(
            "SELECT fork_id,active_content,partial FROM observation_tier2_capture
         WHERE workspace=$1 AND control_epoch=$2 ORDER BY fork_id",
            &[&workspace.as_str(), &epoch],
        )
        .await
        .unwrap();
    assert_eq!(captures.len(), 3);
    assert_eq!(captures[0].get::<_, String>(0), "live");
    assert_eq!(captures[1].get::<_, String>(0), "open");
    assert_eq!(captures[1].get::<_, Option<String>>(1), None);
    assert!(captures[1].get::<_, bool>(2));
    assert_eq!(
        captures[2].get::<_, Option<String>>(1).as_deref(),
        Some("live-stage")
    );

    // The same inferred Begin INSERT can no longer recreate the old fork.
    let begin = db.execute(
        "INSERT INTO observation_tier2_capture(workspace,control_epoch,request_id,direction,
             fork_id,producer_id,producer_epoch,stream_id,begin_sequence,metadata,bundle,expires_at_ms)
         VALUES($1,$2,$3,'request_input','old','p','e','s',5,'{}',''::bytea,$4)
         ON CONFLICT DO NOTHING",
        &[&workspace.as_str(), &epoch, &id, &live_until],
    ).await.unwrap();
    assert_eq!(begin, 0);

    let deletion = SessionDeletionSpecV1 {
        workspace_id: workspace.clone(),
        session_id: SessionId::parse("capture-storage-session").unwrap(),
        data_class: DeletionDataClass::ContentOnly,
        delete_rollups: false,
    };
    let preview = store
        .preview_session_deletion_v2(&owner, &deletion, now)
        .unwrap();
    store
        .apply_session_deletion_v2(&owner, &preview, &preview.change_digest, now)
        .unwrap();
    assert_eq!(
        store
            .capture_storage_status(&reader, now)
            .unwrap()
            .retained_bytes,
        0
    );
    assert!(
        store
            .upstream_wire_captures(&reader, &request_id, None, 4, now)
            .unwrap()
            .attempts
            .is_empty()
    );
    assert!(matches!(
        store.observed_content_page(&reader, &content, now),
        Err(ObservationQueryError::NotFound)
    ));
    let deleted: bool = db
        .query_one(
            "SELECT content_only FROM observation_query_tombstone
         WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",
            &[&workspace.as_str(), &epoch, &id],
        )
        .await
        .unwrap()
        .get(0);
    assert!(deleted);
}

fn transcript(
    request: &LogicalRequestId,
    fork: &str,
    direction: &str,
) -> ObservationTranscriptRootV2 {
    ObservationTranscriptRootV2 {
        transcript_root: format!("{fork}-root"),
        request_id: request.clone(),
        fork_id: fork.into(),
        direction: direction.into(),
        state: "finish".into(),
    }
}
