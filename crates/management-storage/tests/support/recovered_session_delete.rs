//! Explicitly seeded native PG slice for one current operation erasing two epochs.
use super::*;
use hiroute_domain::{
    DeletionDataClass, ObservationCapabilityV1, ObservationPrincipalV1, SessionDeletionSpecV1,
    SessionId,
};

pub(super) fn verify(
    fixture: &common::Fixture,
    workspace: &WorkspaceId,
    old: &str,
    current: &str,
    store: &mut PgObservationStore,
) {
    let work = literal(workspace.as_str());
    let old_sql = literal(old);
    let current_sql = literal(current);
    fixture.operator_sql(&format!(
        "INSERT INTO hiroute.observation_query_request \
         (workspace,control_epoch,request_id,session_id,turn_id,facts_completeness,started_at_ms,updated_at_ms,summary) \
         VALUES({work},{old_sql},'request-erase-old','session-erase','turn-old','complete',1000,1000,'{{}}'), \
               ({work},{current_sql},'request-erase-new','session-erase','turn-new','complete',1001,1001,'{{}}'); \
         INSERT INTO hiroute.tier1_stream(workspace,control_epoch,producer_epoch,stream,through_sequence) \
         VALUES({work},{old_sql},'erasure-old',1,1),({work},{current_sql},'erasure-new',1,1); \
         INSERT INTO hiroute.tier1_event(stream_id,sequence,event_id,request_id,record) \
         SELECT id,1,'event-erase-old','request-erase-old',convert_to('original-old-wire','UTF8') \
           FROM hiroute.tier1_stream WHERE workspace={work} AND control_epoch={old_sql} AND producer_epoch='erasure-old'; \
         INSERT INTO hiroute.tier1_event(stream_id,sequence,event_id,request_id,record) \
         SELECT id,1,'event-erase-new','request-erase-new',convert_to('original-new-wire','UTF8') \
           FROM hiroute.tier1_stream WHERE workspace={work} AND control_epoch={current_sql} AND producer_epoch='erasure-new';"
    ));
    // Exact restored floor authority, owned only by the fixture operator.
    fixture.operator_sql(&format!(
        "CREATE TABLE hiroute.deletion_recovery_frontier ( \
           workspace text NOT NULL,control_epoch text NOT NULL,recovery_id text NOT NULL, \
           checkpoint_control_epoch text NOT NULL,checkpoint_inventory_sha256 text NOT NULL, \
           component_head bigint NOT NULL,PRIMARY KEY(workspace,control_epoch)); \
         CREATE TABLE hiroute.deletion_recovery_generation_floor ( \
           workspace text NOT NULL,control_epoch text NOT NULL,session_id text NOT NULL, \
           generation numeric(20,0) NOT NULL,PRIMARY KEY(workspace,control_epoch,session_id)); \
         REVOKE ALL ON hiroute.deletion_recovery_frontier,hiroute.deletion_recovery_generation_floor FROM PUBLIC,hiroute_runtime; \
         GRANT SELECT ON hiroute.deletion_recovery_frontier,hiroute.deletion_recovery_generation_floor TO hiroute_runtime; \
         INSERT INTO hiroute.deletion_recovery_frontier VALUES({work},{current_sql},'read-recovery',{old_sql},repeat('a',64),0);"
    ));
    store.enable_distributed_deletions(workspace).unwrap();
    let authority = DigestAuthority::new([17; 32]);
    fixture.runtime().block_on(async {
        let pool = PgPool::open(fixture.config("runtime")).await.unwrap();
        for (epoch, request) in [(old, "request-erase-old"), (current, "request-erase-new")] {
            pool.put_observation_text(
                workspace,
                epoch,
                &LogicalRequestId::parse(request).unwrap(),
                "content-erase",
                "occurrence-erase",
                ConversationContentDirectionV2::RequestInput,
                "erase this body",
                8_000_000,
                &authority,
            )
            .await
            .unwrap();
        }
    });
    let principal = ObservationPrincipalV1 {
        workspace_id: workspace.clone(),
        capabilities: [ObservationCapabilityV1::ManageRetention]
            .into_iter()
            .collect(),
    };
    let mut spec = SessionDeletionSpecV1 {
        workspace_id: workspace.clone(),
        session_id: SessionId::parse("session-erase").unwrap(),
        data_class: DeletionDataClass::ContentOnly,
        delete_rollups: false,
    };
    let preview = store
        .preview_session_deletion_v2(&principal, &spec, 2000)
        .unwrap();
    assert_eq!(preview.session.requests, 2);
    assert_eq!(preview.session.content_instances, 2);
    let mut tampered = preview.clone();
    tampered.session.requests = 1;
    assert!(matches!(
        store.apply_session_deletion_v2(&principal, &tampered, &tampered.change_digest, 2000),
        Err(ObservationQueryError::StalePreview)
    ));
    let outcome = store
        .apply_session_deletion_v2(&principal, &preview, &preview.change_digest, 2000)
        .unwrap();
    let replay = store
        .apply_session_deletion_v2(&principal, &preview, &preview.change_digest, 2001)
        .unwrap();
    assert_eq!(
        serde_json::to_value(&outcome).unwrap(),
        serde_json::to_value(&replay).unwrap()
    );
    fixture.operator_sql(&format!(
        "DO $proof$ BEGIN \
          IF (SELECT count(*) FROM hiroute.observation_query_request WHERE workspace={work} AND session_id='session-erase')<>2 \
          OR EXISTS(SELECT 1 FROM hiroute.observation_query_content WHERE workspace={work} AND request_id IN('request-erase-old','request-erase-new')) \
          OR (SELECT count(*) FROM hiroute.observation_query_session_tombstone WHERE workspace={work} AND session_id='session-erase' AND content_only)<>2 \
          OR (SELECT count(*) FROM hiroute.observation_query_delete_job WHERE workspace={work} AND control_epoch={current_sql})<>1 \
          OR EXISTS(SELECT 1 FROM hiroute.observation_query_delete_job WHERE workspace={work} AND control_epoch={old_sql}) \
          OR (SELECT count(*) FROM hiroute.deletion_compensation WHERE workspace={work} AND control_epoch={current_sql})<>1 \
          OR EXISTS(SELECT 1 FROM hiroute.deletion_compensation WHERE workspace={work} AND control_epoch={old_sql}) \
          OR (SELECT count(*) FROM hiroute.gateway_deletion_barriers WHERE workspace_id={work} AND control_epoch={current_sql})<>1 \
          OR EXISTS(SELECT 1 FROM hiroute.gateway_deletion_barriers WHERE workspace_id={work} AND control_epoch={old_sql}) \
          OR (SELECT count(*) FROM hiroute.tier1_event e JOIN hiroute.tier1_stream s ON s.id=e.stream_id \
              WHERE s.workspace={work} AND s.producer_epoch IN('erasure-old','erasure-new') AND s.through_sequence=1 \
              AND octet_length(e.record)=0 AND e.retired_digest=sha256(convert_to(CASE s.producer_epoch WHEN 'erasure-old' THEN 'original-old-wire' ELSE 'original-new-wire' END,'UTF8')))<>2 \
          THEN RAISE EXCEPTION 'cross-epoch content erasure or replay changed scope'; END IF; END $proof$;"
    ));
    // A historical body arriving after content erasure meets the original epoch tombstone.
    fixture.runtime().block_on(async {
        let pool = PgPool::open(fixture.config("runtime")).await.unwrap();
        let late = pool
            .put_observation_text(
                workspace,
                old,
                &LogicalRequestId::parse("request-erase-old").unwrap(),
                "content-late",
                "occurrence-late",
                ConversationContentDirectionV2::RequestInput,
                "must stay erased",
                8_000_000,
                &authority,
            )
            .await;
        assert!(matches!(late, Err(ObservationQueryError::StalePreview)));
    });
    spec.data_class = DeletionDataClass::FactsAndContent;
    spec.delete_rollups = true;
    let preview = store
        .preview_session_deletion_v2(&principal, &spec, 2002)
        .unwrap();
    let full = store
        .apply_session_deletion_v2(&principal, &preview, &preview.change_digest, 2002)
        .unwrap();
    let full_replay = store
        .apply_session_deletion_v2(&principal, &preview, &preview.change_digest, 2003)
        .unwrap();
    assert_eq!(
        serde_json::to_value(&full).unwrap(),
        serde_json::to_value(&full_replay).unwrap()
    );
    fixture.operator_sql(&format!(
        "DO $proof$ BEGIN IF \
          EXISTS(SELECT 1 FROM hiroute.observation_query_request WHERE workspace={work} AND session_id='session-erase') \
          OR (SELECT count(*) FROM hiroute.observation_query_session_tombstone WHERE workspace={work} AND session_id='session-erase' AND NOT content_only AND delete_rollups)<>2 \
          OR (SELECT count(*) FROM hiroute.observation_query_delete_job WHERE workspace={work} AND control_epoch={current_sql})<>2 \
          OR EXISTS(SELECT 1 FROM hiroute.observation_query_delete_job WHERE workspace={work} AND control_epoch={old_sql}) \
          OR (SELECT count(*) FROM hiroute.deletion_compensation WHERE workspace={work} AND control_epoch={current_sql})<>2 \
          OR EXISTS(SELECT 1 FROM hiroute.deletion_compensation WHERE workspace={work} AND control_epoch={old_sql}) \
          OR (SELECT count(*) FROM hiroute.gateway_deletion_barriers WHERE workspace_id={work} AND control_epoch={current_sql})<>2 \
          OR EXISTS(SELECT 1 FROM hiroute.gateway_deletion_barriers WHERE workspace_id={work} AND control_epoch={old_sql}) \
          THEN RAISE EXCEPTION 'cross-epoch full deletion changed journal scope'; END IF; END $proof$;"
    ));
}
