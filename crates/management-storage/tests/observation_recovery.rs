//! Real-PG recovery-read component vectors with explicitly seeded checkpoint rows.
//! Full archive/epoch promotion and six-view deployment acceptance are separate.
#[allow(dead_code)]
#[path = "repository/common.rs"]
mod common;
#[path = "support/recovered_session_delete.rs"]
mod recovered_session_delete;
#[path = "support/restored_request_pages.rs"]
mod restored_request_pages;
#[path = "support/restored_retention.rs"]
mod restored_retention;
#[path = "support/restored_session_pages.rs"]
mod restored_session_pages;
use hiroute_domain::*;
use hiroute_management_storage::{
    PgPool,
    observation_query::PgObservationStore,
    snapshot::{PgGatewaySnapshots, SnapshotProtectionKey},
};
use hiroute_observation::DigestAuthority;
use std::sync::Arc;

#[path = "support/restored_input_anchor.rs"]
mod restored_input_anchor;

fn literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}
fn reader(workspace: &WorkspaceId) -> ObservationReaderContext {
    ObservationReaderContext::local_user(
        workspace.clone(),
        "recovery-reader".into(),
        1,
        9_000_000,
        true,
        true,
    )
    .unwrap()
}
fn request_row(workspace: &WorkspaceId, epoch: &str, request: &str) -> String {
    let valuation = ObservationValuationSummaryV2 {
        schema: "hiroute.observation-valuation/v2".into(),
        request_id: LogicalRequestId::parse(request).unwrap(),
        input_revision: 1,
        settled_revision: Some(1),
        pending: false,
        terminal_observed: true,
        facts_partial: false,
        unknown_attempt_count: Some(0),
        amounts: vec![],
    };
    let summary = serde_json::json!({
        "attempted_model_count": 1,
        "within_request_fallback": false,
        "final_native_model": "model-fixture",
    });
    format!(
        "INSERT INTO hiroute.observation_query_request \
         (workspace,control_epoch,request_id,session_id,turn_id,facts_completeness,started_at_ms,updated_at_ms,summary,valuation) \
         VALUES({},{},{},'session-restored','turn-restored','complete',1000,1000,{},{})",
        literal(workspace.as_str()),
        literal(epoch),
        literal(request),
        literal(&summary.to_string()),
        literal(&serde_json::to_string(&valuation).unwrap()),
    )
}

#[test]
#[ignore = "requires fresh owned PostgreSQL16 fixture; explicitly seeded checkpoint component"]
fn recovered_exact_reads_keep_epoch_tombstone_and_cursor_authority() {
    let fixture = common::Fixture::load_native();
    fixture.bootstrap();
    fixture.runtime().block_on(async {
        let pool = PgPool::open(fixture.config("migrate")).await.unwrap();
        pool.bootstrap_gateway_sync("hiroute_runtime")
            .await
            .unwrap();
        pool.install_tier1_schema().await.unwrap();
        pool.install_observation_query_schema().await.unwrap();
    });
    let workspace = common::workspace();
    let repository = fixture.repository(workspace.clone());
    let snapshots = PgGatewaySnapshots::open(
        repository,
        SnapshotProtectionKey::new(ProtectedSecret::new(vec![41; 32]).unwrap()).unwrap(),
    )
    .unwrap();
    let old = snapshots.initialize_workspace().unwrap();
    let current = format!("{old}-recovered");
    let work = literal(workspace.as_str());
    fixture.operator_sql(&format!(
        "INSERT INTO hiroute.gateway_control_epochs \
         (workspace_id,control_epoch,previous_control_epoch,recovery_id,recovery_ready) \
         VALUES({work},{},{},'read-recovery',true); \
         UPDATE hiroute.gateway_sync_workspaces SET control_epoch={} WHERE workspace_id={work}; \
         CREATE TABLE hiroute.observation_recovery_lineage ( \
           workspace text NOT NULL,control_epoch text NOT NULL,recovery_id text NOT NULL, \
           checkpoint_control_epoch text NOT NULL,checkpoint_inventory_sha256 text NOT NULL, \
           read_epochs text[] NOT NULL,PRIMARY KEY(workspace,control_epoch)); \
         REVOKE ALL ON hiroute.observation_recovery_lineage FROM PUBLIC,hiroute_runtime; \
         GRANT SELECT ON hiroute.observation_recovery_lineage TO hiroute_runtime; \
         INSERT INTO hiroute.observation_recovery_lineage VALUES \
           ({work},{},'read-recovery',{},repeat('a',64),ARRAY[{},{}]); \
         INSERT INTO hiroute.observation_query_meta(workspace,control_epoch) VALUES({work},{}),({work},{}); {}",
        literal(&current), literal(&old), literal(&current), literal(&current), literal(&old),
        literal(&old), literal(&current), literal(&old), literal(&current),
        request_row(&workspace, &old, "request-checkpoint"),
    ));
    fixture.operator_sql(&format!(
        "INSERT INTO hiroute.observation_query_legacy_session \
         (workspace,control_epoch,session_id,agent_id,correlation,started_at_ms,updated_at_ms,facts_completeness,content_completeness) \
         VALUES({work},{},'session-restored','agent-fixture','unproven',1000,1000,'complete','complete')",
        literal(&old),
    ));
    let fact = ObservationSafeFactV2 {
        pre_applicability_schema_digest: None,
        decision_protocol: None,
        routing_observation: None,
        event_id: "event-checkpoint".into(),
        sequence: 1,
        original_digest: CanonicalDigest::of_bytes(b"checkpoint-fact").to_string(),
        routing_context: None,
        occurred_at_ms: Some(1000),
        event_kind: "request_accepted".into(),
        attempt_ordinal: None,
        native_model: None,
        input_tokens: None,
        output_tokens: None,
        cache_read_tokens: None,
        cache_write_tokens: None,
        reasoning_tokens: None,
        outcome: None,
        failure_reason: None,
        attempt_failure: None,
        sensitive_fields_deleted: false,
    };
    fixture.operator_sql(&format!(
        "INSERT INTO hiroute.tier1_stream(workspace,control_epoch,producer_epoch,stream,through_sequence) \
         VALUES({work},{},'checkpoint-original',1,1); \
         INSERT INTO hiroute.tier1_event(stream_id,sequence,event_id,request_id,record) \
         SELECT id,1,'event-checkpoint','request-checkpoint',convert_to('checkpoint-fact','UTF8') \
         FROM hiroute.tier1_stream WHERE workspace={work} AND control_epoch={} AND producer_epoch='checkpoint-original'; \
         INSERT INTO hiroute.observation_query_fact \
         (workspace,control_epoch,request_id,stream_id,sequence,safe_fact) \
         SELECT {work},{},'request-checkpoint',id,1,{} FROM hiroute.tier1_stream \
         WHERE workspace={work} AND control_epoch={} AND producer_epoch='checkpoint-original'",
        literal(&old), literal(&old), literal(&old),
        literal(&serde_json::to_string(&fact).unwrap()), literal(&old),
    ));
    let authority = Arc::new(DigestAuthority::new([17; 32]));
    fixture.runtime().block_on(async {
        let pool = PgPool::open(fixture.config("runtime")).await.unwrap();
        pool.put_observation_text(
            &workspace,
            &old,
            &LogicalRequestId::parse("request-checkpoint").unwrap(),
            "content-checkpoint",
            "occurrence-checkpoint",
            ConversationContentDirectionV2::RequestInput,
            "checkpoint body",
            8_000_000,
            &authority,
        )
        .await
        .unwrap();
        let request = LogicalRequestId::parse("request-checkpoint").unwrap();
        pool.put_observation_catalog_entry(
            &workspace,
            &old,
            &ObservationCatalogEntryV2 {
                request_id: request.clone(),
                content_id: "content-checkpoint".into(),
                message_occurrence_id: "occurrence-checkpoint".into(),
                message_ordinal: 0,
                part_ordinal: 0,
                role: "user".into(),
                kind: "text".into(),
                direction: "request_input".into(),
                fork_id: "fork-checkpoint".into(),
                media_type: "text/plain".into(),
                byte_count: "checkpoint body".len() as u64,
                state: "complete".into(),
                downstream_delivery: None,
                attempt_id: None,
                capture: None,
            },
        )
        .await
        .unwrap();
        pool.put_observation_transcript_root(
            &workspace,
            &old,
            &ObservationTranscriptRootV2 {
                transcript_root: "root-checkpoint".into(),
                request_id: request,
                fork_id: "fork-checkpoint".into(),
                direction: "request_input".into(),
                state: "finish".into(),
            },
            None,
            1000,
        )
        .await
        .unwrap();
        let db = pool.get().await.unwrap();
        let denied = db
            .execute("DELETE FROM observation_recovery_lineage", &[])
            .await
            .unwrap_err();
        assert_eq!(denied.code().unwrap().code(), "42501");
    });
    let mut store =
        PgObservationStore::open(fixture.config("runtime"), current.clone(), authority).unwrap();
    store.bind_recovery_reads(&workspace).unwrap();
    let r = reader(&workspace);
    restored_request_pages::assert_pages(&fixture, &store, &r, &workspace, &old, &current);
    restored_session_pages::assert_pages(&fixture, &store, &r, &workspace, &old, &current);
    let request = LogicalRequestId::parse("request-checkpoint").unwrap();
    assert_eq!(
        store
            .observed_valuation(&r, &request, 2000)
            .unwrap()
            .request_id,
        request
    );
    let query = ObservationFactsQueryV2 {
        include_routing_observations: false,
        include_failure_evidence: false,
        request_id: request.clone(),
        limit: 1,
        cursor: None,
    };
    assert_eq!(
        store.observed_facts(&r, &query, 2000).unwrap().facts.len(),
        1
    );
    let content = ObservationContentQueryV2 {
        anchor_offset: None,
        request_id: request.clone(),
        content_id: "content-checkpoint".into(),
        cursor: None,
    };
    assert_eq!(
        store
            .observed_content_page(&r, &content, 2000)
            .unwrap()
            .chunks[0]
            .text,
        "checkpoint body"
    );
    let catalog = ObservationCatalogQueryV2 {
        request_id: request.clone(),
        limit: 1,
        cursor: None,
        include_input_selection: false,
        include_semantic_metadata: true,
    };
    assert_eq!(
        store
            .observed_catalog(&r, &catalog, 2000)
            .unwrap()
            .contents
            .len(),
        1
    );
    let ancestry = ObservationAncestryQueryV2 {
        request_id: request.clone(),
        transcript_root: "root-checkpoint".into(),
    };
    assert_eq!(
        store
            .observed_ancestry(&r, &ancestry, 2000)
            .unwrap()
            .roots
            .len(),
        1
    );
    restored_input_anchor::verify(&fixture, &store, &r, &workspace, &old, &current);
    // The restored request keeps the deadline of the original content row.
    let expired = store.observed_catalog(&r, &catalog, 8_000_000).unwrap();
    assert_eq!(
        expired.content_completeness,
        Some(ContentCompleteness::Expired)
    );
    assert!(expired.contents.is_empty());
    assert_eq!(
        store
            .observed_facts(&r, &query, 8_000_000)
            .unwrap()
            .facts
            .len(),
        1
    );
    recovered_session_delete::verify(&fixture, &workspace, &old, &current, &mut store);
    fixture.operator_sql(&format!(
        "INSERT INTO hiroute.observation_query_session_tombstone \
         (workspace,control_epoch,session_id,content_only,delete_rollups,deleted_at_ms,through_ms) \
         VALUES({work},{},'session-restored',true,false,2000,2000); \
         UPDATE hiroute.observation_query_meta SET visibility=visibility+1 WHERE workspace={work} AND control_epoch={}",
        literal(&current), literal(&current),
    ));
    assert!(matches!(
        store.observed_content_page(&r, &content, 2000),
        Err(ObservationQueryError::NotFound)
    ));
    assert!(store.observed_facts(&r, &query, 2000).unwrap().facts[0].sensitive_fields_deleted);
    assert!(store.observed_valuation(&r, &request, 2000).is_ok());
    fixture.operator_sql(&format!(
        "UPDATE hiroute.observation_query_session_tombstone SET content_only=false WHERE workspace={work}; \
         UPDATE hiroute.observation_query_meta SET visibility=visibility+1 WHERE workspace={work} AND control_epoch={}", literal(&current),
    ));
    assert!(matches!(
        store.observed_facts(&r, &query, 2000),
        Err(ObservationQueryError::NotFound)
    ));
    fixture.operator_sql(&request_row(&workspace, &current, request.as_str()));
    assert!(matches!(
        store.observed_valuation(&r, &request, 2000),
        Err(ObservationQueryError::Corrupt)
    ));
    restored_retention::verify(&fixture);
    fixture.operator_sql("GRANT UPDATE ON hiroute.observation_recovery_lineage TO hiroute_runtime");
    assert!(matches!(
        store.bind_recovery_reads(&workspace),
        Err(ObservationQueryError::Unauthorized)
    ));
    fixture.operator_sql(&format!(
        "REVOKE UPDATE ON hiroute.observation_recovery_lineage FROM hiroute_runtime; \
         UPDATE hiroute.gateway_control_epochs SET recovery_ready=false WHERE workspace_id={work} AND control_epoch={}", literal(&current),
    ));
    assert!(matches!(
        store.bind_recovery_reads(&workspace),
        Err(ObservationQueryError::Unavailable)
    ));
    fixture.evidence("observation-recovery-component.json", &serde_json::json!({
        "scope":"seeded native PG component", "old_epoch":old, "current_epoch":current,
        "request":request, "read_before_publication":true, "current_tombstone_hides_old_body":true,
        "content_only_keeps_safe_facts_and_valuation":true, "duplicate_id_refused":true,
        "runtime_cannot_modify_lineage":true, "cross_epoch_deletion_current_journal":true,
    }));
}
