//! Native PG automatic expiry over a trusted historical read domain.
use super::*;
use hiroute_domain::{ObservationCapabilityV1, ObservationPrincipalV1};

pub(super) fn verify(fixture: &common::Fixture) {
    let workspace = common::workspace();
    let snapshots = PgGatewaySnapshots::open(
        fixture.repository(workspace.clone()),
        SnapshotProtectionKey::new(ProtectedSecret::new(vec![41; 32]).unwrap()).unwrap(),
    )
    .unwrap();
    let old = snapshots.initialize_workspace().unwrap();
    let shortened = format!("{old}-shortened");
    let watermark = format!("{old}-watermark");
    let empty = format!("{old}-empty");
    let current = format!("{old}-retention");
    let work = literal(workspace.as_str());
    let old_sql = literal(&old);
    let shortened_sql = literal(&shortened);
    let watermark_sql = literal(&watermark);
    let empty_sql = literal(&empty);
    let current_sql = literal(&current);
    let now = hiroute_observation::managed_text::RETENTION_MS + 10_000;
    fixture.operator_sql(&format!(
        "INSERT INTO hiroute.gateway_control_epochs \
         (workspace_id,control_epoch,previous_control_epoch,recovery_id,recovery_ready) \
         VALUES({work},{shortened_sql},{old_sql},'shortened-restore',true), \
               ({work},{watermark_sql},{shortened_sql},'watermark-restore',true), \
               ({work},{empty_sql},{watermark_sql},'empty-restore',true), \
               ({work},{current_sql},{empty_sql},'retention-restore',true); \
         UPDATE hiroute.gateway_sync_workspaces SET control_epoch={current_sql} WHERE workspace_id={work}; \
         INSERT INTO hiroute.observation_recovery_lineage VALUES \
         ({work},{current_sql},'retention-restore',{empty_sql},repeat('b',64), \
          ARRAY[{old_sql},{shortened_sql},{watermark_sql},{empty_sql},{current_sql}]);"
    ));
    let row = |epoch: &str, request: &str, started: i64| {
        let value = ObservationValuationSummaryV2 {
            schema: "hiroute.observation.valuation-summary/v2".into(),
            request_id: LogicalRequestId::parse(request).unwrap(),
            input_revision: 1,
            settled_revision: Some(1),
            pending: false,
            terminal_observed: true,
            facts_partial: false,
            unknown_attempt_count: Some(0),
            amounts: vec![],
        };
        // Numeric maintenance consumes the committed request/session pair that
        // normal ingest projects together in the same transaction.
        format!(
            "INSERT INTO hiroute.observation_query_legacy_session \
             (workspace,control_epoch,session_id,agent_id,correlation,started_at_ms,updated_at_ms,facts_completeness,content_completeness) \
             VALUES({work},{},'retention-session','','unproven',{started},{started},'complete','unknown') \
             ON CONFLICT(workspace,control_epoch,session_id) DO UPDATE \
               SET started_at_ms=least(observation_query_legacy_session.started_at_ms,excluded.started_at_ms), \
                   updated_at_ms=greatest(observation_query_legacy_session.updated_at_ms,excluded.updated_at_ms); \
             INSERT INTO hiroute.observation_query_request \
             (workspace,control_epoch,request_id,session_id,turn_id,facts_completeness,started_at_ms,updated_at_ms,summary,valuation,billing,traffic_kind) \
             VALUES({work},{},{},'retention-session','retention-turn','complete',{started},{started},'{{}}',{},'[]','normal');",
            literal(epoch),
            literal(epoch),
            literal(request),
            literal(&serde_json::to_string(&value).unwrap()),
        )
    };
    fixture.operator_sql(&row(&old, "request-expired", 0));
    fixture.operator_sql(&row(&old, "request-live-old", now - 2000));
    fixture.operator_sql(&row(&current, "request-live-current", now - 1000));
    fixture.operator_sql(&row("outside-read-lineage", "request-outside", 0));
    fixture.operator_sql(&format!(
        "INSERT INTO hiroute.tier1_stream(workspace,control_epoch,producer_epoch,stream,through_sequence) \
         VALUES({work},{old_sql},'retention-original',1,1); \
         INSERT INTO hiroute.tier1_event(stream_id,sequence,event_id,request_id,record) \
         SELECT id,1,'retention-event','request-expired',convert_to('retention-original-wire','UTF8') \
         FROM hiroute.tier1_stream WHERE workspace={work} AND control_epoch={old_sql} AND producer_epoch='retention-original';"
    ));
    let authority = Arc::new(DigestAuthority::new([17; 32]));
    fixture.runtime().block_on(async {
        let pool = PgPool::open(fixture.config("runtime")).await.unwrap();
        for (epoch, request, deadline) in [
            (old.as_str(), "request-expired", now + 1000),
            (old.as_str(), "request-live-old", now - 1),
            (current.as_str(), "request-live-current", now + 1000),
            ("outside-read-lineage", "request-outside", now - 1),
        ] {
            pool.put_observation_text(
                &workspace,
                epoch,
                &LogicalRequestId::parse(request).unwrap(),
                "retention-content",
                "retention-occurrence",
                ConversationContentDirectionV2::RequestInput,
                "retention body",
                deadline,
                &authority,
            )
            .await
            .unwrap();
        }
    });
    let mut store = PgObservationStore::open(
        fixture.config("runtime"),
        current.clone(),
        authority.clone(),
    )
    .unwrap();
    store.bind_recovery_reads(&workspace).unwrap();
    seed_v1_receipts(fixture, &work, &old_sql, &shortened_sql);
    let principal = ObservationPrincipalV1 {
        workspace_id: workspace.clone(),
        capabilities: [ObservationCapabilityV1::ManageRetention]
            .into_iter()
            .collect(),
    };
    let foreign = ObservationPrincipalV1 {
        workspace_id: WorkspaceId::default(),
        capabilities: principal.capabilities.clone(),
    };
    assert!(matches!(
        store.run_retention(&foreign, now),
        Err(ObservationQueryError::Unauthorized)
    ));
    let first = store.run_retention(&principal, now);
    fixture.evidence("recovered-retention-first-result.json", &serde_json::json!({
        "stage":"first_retention", "actual_result":format!("{first:?}"), "expected_retired_requests":1,
    }));
    assert_eq!(first.unwrap(), 1);
    let repeated = store.run_retention(&principal, now);
    fixture.evidence("recovered-retention-repeat-result.json", &serde_json::json!({
        "stage":"repeated_retention", "actual_result":format!("{repeated:?}"), "expected_retired_requests":0,
    }));
    assert_eq!(repeated.unwrap(), 0);
    let mut receipt_store = PgObservationStore::open(
        fixture.config("runtime"),
        current.clone(),
        authority.clone(),
    )
    .unwrap();
    receipt_store.bind_recovery_reads(&workspace).unwrap();
    verify_receipt_compaction(
        fixture,
        &receipt_store,
        &principal,
        &old_sql,
        &shortened_sql,
        now,
    );
    fixture.operator_sql(&format!(
        "DO $proof$ BEGIN IF \
          EXISTS(SELECT 1 FROM hiroute.observation_query_request WHERE workspace={work} AND control_epoch={old_sql} AND request_id='request-expired') \
          OR (SELECT count(*) FROM hiroute.observation_query_request WHERE workspace={work} AND request_id IN('request-live-old','request-live-current','request-outside'))<>3 \
          OR (SELECT count(*) FROM hiroute.observation_query_content WHERE workspace={work} AND request_id IN('request-expired','request-live-old'))<>0 \
          OR (SELECT count(*) FROM hiroute.observation_query_content WHERE workspace={work} AND request_id IN('request-live-current','request-outside'))<>2 \
          OR (SELECT count(*) FROM hiroute.observation_query_archive WHERE workspace={work} AND control_epoch={old_sql})<>1 \
          OR (SELECT count(*) FROM hiroute.observation_query_content_tombstone WHERE workspace={work} AND control_epoch={old_sql} AND request_id='request-live-old')<>1 \
          OR NOT EXISTS(SELECT 1 FROM hiroute.tier1_event e JOIN hiroute.tier1_stream s ON s.id=e.stream_id \
              WHERE s.workspace={work} AND s.control_epoch={old_sql} AND s.producer_epoch='retention-original' \
                AND s.through_sequence=1 AND octet_length(e.record)=0 \
                AND e.retired_digest=sha256(convert_to('retention-original-wire','UTF8'))) \
          OR NOT EXISTS(SELECT 1 FROM hiroute.observation_query_meta WHERE workspace={work} AND control_epoch={current_sql} AND visibility>0) \
          OR EXISTS(SELECT 1 FROM hiroute.observation_query_delete_job WHERE workspace={work}) \
          OR EXISTS(SELECT 1 FROM hiroute.deletion_compensation WHERE workspace={work}) \
          THEN RAISE EXCEPTION 'historical retention lost scope, immutable coordinates, or replay protection'; END IF; END $proof$;"
    ));
    fixture.runtime().block_on(async {
        let pool = PgPool::open(fixture.config("runtime")).await.unwrap();
        let late = pool
            .put_observation_text(
                &workspace,
                &old,
                &LogicalRequestId::parse("request-expired").unwrap(),
                "late-retention-content",
                "late-retention-occurrence",
                ConversationContentDirectionV2::RequestInput,
                "must stay expired",
                now + 1000,
                &DigestAuthority::new([17; 32]),
            )
            .await;
        assert!(matches!(late, Err(ObservationQueryError::StalePreview)));
    });
    fixture.operator_sql(&row(&shortened, "capture-shortened", now - 86_400_000));
    fixture.operator_sql(&row(&watermark, "capture-watermark", now - 2000));
    // Start at the first historical epoch for the capture-only maintenance case.
    let mut capture_store =
        PgObservationStore::open(fixture.config("runtime"), current.clone(), authority).unwrap();
    capture_store.bind_recovery_reads(&workspace).unwrap();
    verify_capture_expiry(
        fixture,
        &capture_store,
        &principal,
        [&old, &shortened, &watermark, &empty, &current],
        now,
    );
    fixture.operator_sql(&row(&old, "request-unready", 0));
    fixture.operator_sql(&format!(
        "UPDATE hiroute.observation_upstream_wire SET expires_at_ms={now} \
         WHERE workspace={work} AND control_epoch={old_sql} AND capture_id='live-sibling';"
    ));
    fixture.operator_sql(&format!(
        "UPDATE hiroute.gateway_control_epochs SET recovery_ready=false WHERE workspace_id={work} AND control_epoch={current_sql}"
    ));
    assert!(matches!(
        capture_store.run_retention(&principal, now),
        Err(ObservationQueryError::Unavailable)
    ));
    fixture.operator_sql(&format!(
        "DO $proof$ BEGIN IF NOT EXISTS(SELECT 1 FROM hiroute.observation_query_request WHERE workspace={work} AND control_epoch={old_sql} AND request_id='request-unready') \
         OR NOT EXISTS(SELECT 1 FROM hiroute.observation_upstream_wire WHERE workspace={work} AND control_epoch={old_sql} AND capture_id='live-sibling') \
         THEN RAISE EXCEPTION 'unready historical retention changed checkpoint data'; END IF; END $proof$;"
    ));
    fixture.evidence("recovered-retention-component.json", &serde_json::json!({
        "scope":"seeded native PostgreSQL component", "workspace":workspace,
        "old_epoch":old, "current_epoch":current, "historical_retired_requests":1,
        "repeat_retired_requests":0, "unbound_epoch_untouched":true,
        "current_and_historical_live_details_preserved":true, "current_visibility_advanced":true,
        "original_wire_digest_and_watermark_preserved":true, "late_body_refused":true,
        "historical_capture_batches_rotated":true, "capture_only_visibility_advanced":true,
        "historical_receipt_batches_bounded_and_scope_preserved":true,
        "shortened_policy_and_watermark_reclaimed_staging":true,
        "unready_restore_refused_before_mutation":true,
    }));
}

fn seed_v1_receipts(fixture: &common::Fixture, work: &str, old: &str, shortened: &str) {
    fixture.operator_sql(&format!(
        "BEGIN;
         ALTER TABLE hiroute.observation_tier2_event DISABLE TRIGGER observation_tier2_legacy_receipts_read_only;
         INSERT INTO hiroute.observation_tier2_stream
           (workspace,control_epoch,channel,producer_id,producer_epoch,stream_id,accounted)
         SELECT {work},epoch,'lifecycle','receipt-producer','receipt-generation','receipt-stream',
             CASE WHEN epoch={shortened} THEN 18446744073709551615::numeric ELSE n END
           FROM (VALUES ({old},130),({shortened},1),('outside-read-lineage',1)) AS scope(epoch,n);
         INSERT INTO hiroute.observation_tier2_event
         SELECT {work},epoch,'lifecycle','receipt-producer','receipt-generation','receipt-stream',
             sequence,'history-receipt-'||n,'sha256:'||repeat('1',64),convert_to(epoch,'UTF8'),NULL,NULL,
             jsonb_build_object('schema_version','hiroute.observation.ack/v2','identity',
                  jsonb_build_object('channel','lifecycle','producer_id','receipt-producer',
                     'producer_epoch','receipt-generation','stream_id','receipt-stream'),
                  'highest_contiguous_sequence',0,'highest_accounted_sequence',sequence,
                  'content_acknowledgement',NULL::text)::text,false
         FROM (VALUES ({old},130),({shortened},1),('outside-read-lineage',1)) AS scope(epoch,last)
         CROSS JOIN LATERAL generate_series(1,last) AS seq(n)
         CROSS JOIN LATERAL (SELECT CASE WHEN epoch={shortened}
             THEN 18446744073709551615::numeric ELSE n END AS sequence) AS watermark;
         ALTER TABLE hiroute.observation_tier2_event ENABLE TRIGGER observation_tier2_legacy_receipts_read_only;
         COMMIT;"
    ));
}

fn verify_receipt_compaction(
    fixture: &common::Fixture,
    store: &PgObservationStore,
    owner: &ObservationPrincipalV1,
    old: &str,
    shortened: &str,
    now: i64,
) {
    let work = literal(owner.workspace_id.as_str());
    // The preceding passes allocated the two historical stream keys. A fresh
    // store starts again at the first historical epoch, with the cursor in PG.
    assert_eq!(store.run_retention(owner, now).unwrap(), 0);
    fixture.operator_sql(&format!(
        "DO $$ BEGIN IF
          (SELECT count(*) FROM hiroute.observation_tier2_event WHERE workspace={work} AND control_epoch={old})<>2
          OR (SELECT moved FROM hiroute.observation_tier2_receipt_compaction WHERE workspace={work} AND control_epoch={old}) IS DISTINCT FROM 128::bigint
          OR (SELECT count(*) FROM hiroute.observation_tier2_event WHERE workspace={work} AND control_epoch={shortened})<>1
         THEN RAISE EXCEPTION 'historical receipt compaction did not take one bounded batch'; END IF; END $$;"
    ));
    for _ in 0..8 {
        assert_eq!(store.run_retention(owner, now).unwrap(), 0);
    }
    fixture.operator_sql(&format!(
        "DO $$ BEGIN IF
          EXISTS(SELECT 1 FROM hiroute.observation_tier2_event WHERE workspace={work} AND control_epoch IN ({old},{shortened}))
          OR NOT EXISTS(SELECT 1 FROM hiroute.observation_tier2_event WHERE workspace={work} AND control_epoch='outside-read-lineage')
          OR (SELECT count(*) FROM hiroute.observation_tier2_receipt r
             JOIN hiroute.observation_tier2_receipt_stream s ON s.id=r.receipt_stream_id
             WHERE s.workspace={work} AND s.control_epoch IN ({old},{shortened})
             AND r.bundle=convert_to(s.control_epoch,'UTF8') AND r.contiguous=0 AND NOT r.data_record)<>131
          OR NOT EXISTS(SELECT 1 FROM hiroute.observation_tier2_receipt r
             JOIN hiroute.observation_tier2_receipt_stream s ON s.id=r.receipt_stream_id
             WHERE s.workspace={work} AND s.control_epoch={shortened} AND r.sequence=18446744073709551615)
          OR (SELECT accounted FROM hiroute.observation_tier2_stream
             WHERE workspace={work} AND control_epoch={old} AND producer_id='receipt-producer') IS DISTINCT FROM 130::numeric
          OR NOT EXISTS(SELECT 1 FROM hiroute.observation_tier2_receipt_compaction
             WHERE workspace={work} AND control_epoch={old} AND sequence=130 AND moved=130 AND drained)
         THEN RAISE EXCEPTION 'historical receipt compaction lost a checkpoint or escaped lineage'; END IF; END $$;"
    ));
}

fn verify_capture_expiry(
    fixture: &common::Fixture,
    store: &PgObservationStore,
    principal: &ObservationPrincipalV1,
    epochs: [&str; 5],
    now: i64,
) {
    let [old, shortened, watermark, empty, current] = epochs.map(literal);
    let work = literal(principal.workspace_id.as_str());
    let future = now + 1000;
    let watermark_ms = now - 2000;
    fixture.operator_sql(&format!(
        "INSERT INTO hiroute.observation_query_request \
           (workspace,control_epoch,request_id,session_id,turn_id,started_at_ms,updated_at_ms,facts_completeness,summary) \
         SELECT {work},{old},'capture-backlog-'||n,'retention-session','retention-turn',{now}-1000,{now}-1000,'complete','{{}}' \
         FROM generate_series(1,70) n; \
         INSERT INTO hiroute.observation_upstream_wire \
           (workspace,control_epoch,request_id,attempt_ordinal,capture_id,digest,source_bundle,body,expires_at_ms) \
         SELECT {work},{old},'capture-backlog-'||n,0,'expired-'||n,'fixture',''::bytea,'x'::bytea,{now} \
         FROM generate_series(1,70) n \
         UNION ALL VALUES \
           ({work},{old},'capture-backlog-1',1,'live-sibling','fixture',''::bytea,'y'::bytea,{future}), \
           ({work},{current},'request-live-current',0,'current-live','fixture',''::bytea,'c'::bytea,{future}), \
           ({work},'outside-read-lineage','request-outside',0,'outside-capture','fixture',''::bytea,'z'::bytea,{now}); \
         INSERT INTO hiroute.observation_tier2_usage(workspace,control_epoch,retention_days,expired_before_ms) VALUES \
           ({work},{shortened},1,-1),({work},{watermark},7,{watermark_ms}); \
         INSERT INTO hiroute.observation_tier2_capture \
           (workspace,control_epoch,request_id,direction,fork_id,producer_id,producer_epoch,stream_id,begin_sequence,metadata,bundle,active_content,expires_at_ms) \
         SELECT workspace,control_epoch,request_id,'request_input','capture-fork','producer','capture-epoch','stream',1,'{{}}',''::bytea,'staged',{future} \
         FROM hiroute.observation_query_request WHERE workspace={work} AND request_id IN ('capture-shortened','capture-watermark'); \
         INSERT INTO hiroute.observation_tier2_part(workspace,control_epoch,request_id,content_id,metadata,byte_count,expires_at_ms) \
         SELECT workspace,control_epoch,request_id,active_content, \
           '{{\"direction\":\"request_input\",\"fork_id\":\"capture-fork\",\"message_ordinal\":0,\"part_ordinal\":0}}',1,{future} \
         FROM hiroute.observation_tier2_capture WHERE workspace={work}; \
         INSERT INTO hiroute.observation_tier2_chunk(workspace,control_epoch,request_id,content_id,ordinal,body,sha256) \
         SELECT workspace,control_epoch,request_id,content_id,0,'s'::bytea,encode(sha256('s'::bytea),'hex') \
         FROM hiroute.observation_tier2_part WHERE workspace={work};"
    ));
    let versions = || {
        fixture.runtime().block_on(async {
            let pool = PgPool::open(fixture.config("runtime")).await.unwrap();
            let db = pool.get().await.unwrap();
            db.query(
                "SELECT revision,visibility FROM observation_query_meta \
                 WHERE workspace=$1 AND control_epoch IN ($2,$3) ORDER BY control_epoch",
                &[&principal.workspace_id.as_str(), &epochs[0], &epochs[4]],
            )
            .await
            .unwrap()
            .into_iter()
            .map(|row| (row.get::<_, i64>(0), row.get::<_, i64>(1)))
            .collect::<Vec<_>>()
        })
    };
    // Seeding request-outside via put_observation_text already took the
    // write fence and created its meta row. Compare that original row.
    let outside_version = || {
        fixture.runtime().block_on(async {
            let pool = PgPool::open(fixture.config("runtime")).await.unwrap();
            let db = pool.get().await.unwrap();
            let row = db
                .query_one(
                    "SELECT revision, visibility FROM observation_query_meta
                 WHERE workspace=$1 AND control_epoch='outside-read-lineage'",
                    &[&principal.workspace_id.as_str()],
                )
                .await
                .unwrap();
            (row.get::<_, i64>(0), row.get::<_, i64>(1))
        })
    };
    let outside_before = outside_version();
    let before = versions();
    assert_eq!(before.len(), 2);
    assert_eq!(store.run_retention(principal, now).unwrap(), 0);
    for ((revision, visibility), (previous_revision, previous_visibility)) in
        versions().into_iter().zip(before)
    {
        assert!(revision > previous_revision && visibility > previous_visibility);
    }
    fixture.operator_sql(&format!(
        "DO $proof$ BEGIN IF \
           (SELECT count(*) FROM hiroute.observation_upstream_wire WHERE workspace={work} AND control_epoch={old} AND expires_at_ms={now}) NOT BETWEEN 1 AND 69 \
           OR (SELECT count(*) FROM hiroute.observation_tier2_chunk WHERE workspace={work})<>2 \
         THEN RAISE EXCEPTION 'historical capture maintenance exceeded its per-pass budget or made no progress'; END IF; END $proof$;"
    ));
    // The policy-bound stages must drain even while the first epoch has backlog.
    for _ in 0..2 {
        assert_eq!(store.run_retention(principal, now).unwrap(), 0);
    }
    fixture.operator_sql(&format!(
        "DO $proof$ BEGIN IF \
           NOT EXISTS(SELECT 1 FROM hiroute.observation_upstream_wire WHERE workspace={work} AND control_epoch={old} AND expires_at_ms={now}) \
           OR EXISTS(SELECT 1 FROM hiroute.observation_tier2_capture WHERE workspace={work}) \
           OR EXISTS(SELECT 1 FROM hiroute.observation_tier2_part WHERE workspace={work}) \
           OR EXISTS(SELECT 1 FROM hiroute.observation_tier2_chunk WHERE workspace={work}) \
           OR (SELECT count(*) FROM hiroute.observation_tier2_usage WHERE workspace={work} AND control_epoch IN ({shortened},{watermark}) AND retained_bytes=0)<>2 \
         THEN RAISE EXCEPTION 'shortened policy or watermark failed to reclaim historical Tier2 staging fairly'; END IF; END $proof$;"
    ));
    let before_empty = versions();
    assert_eq!(store.run_retention(principal, now).unwrap(), 0);
    assert_eq!(versions(), before_empty);
    assert_eq!(store.run_retention(principal, now).unwrap(), 0);
    fixture.operator_sql(&format!(
        "DO $proof$ BEGIN IF \
           (SELECT count(*) FROM hiroute.observation_upstream_wire WHERE workspace={work})<>3 \
           OR NOT EXISTS(SELECT 1 FROM hiroute.observation_upstream_wire WHERE workspace={work} AND control_epoch={old} AND capture_id='live-sibling') \
           OR NOT EXISTS(SELECT 1 FROM hiroute.observation_upstream_wire WHERE workspace={work} AND control_epoch={current} AND capture_id='current-live') \
           OR NOT EXISTS(SELECT 1 FROM hiroute.observation_upstream_wire WHERE workspace={work} AND control_epoch='outside-read-lineage' AND capture_id='outside-capture') \
           OR NOT EXISTS(SELECT 1 FROM hiroute.observation_tier2_usage WHERE workspace={work} AND control_epoch={old} AND retained_bytes=1) \
           OR EXISTS(SELECT 1 FROM hiroute.observation_tier2_usage WHERE workspace={work} AND control_epoch={empty}) \
           OR EXISTS(SELECT 1 FROM hiroute.observation_query_meta WHERE workspace={work} AND control_epoch={empty}) \
           OR (SELECT count(*) FROM hiroute.observation_query_request WHERE workspace={work} AND request_id LIKE 'capture-%')<>72 \
           OR (SELECT count(*) FROM hiroute.observation_query_archive WHERE workspace={work})<>1 \
         THEN RAISE EXCEPTION 'historical capture expiry lost live data, accounting, or scope'; END IF; END $proof$;"
    ));
    let after_drain = versions();
    // Rotate back through all epochs at the same timestamp to verify idempotence.
    for _ in 0..4 {
        assert_eq!(store.run_retention(principal, now).unwrap(), 0);
    }
    assert_eq!(versions(), after_drain);
    assert_eq!(outside_version(), outside_before);
}
