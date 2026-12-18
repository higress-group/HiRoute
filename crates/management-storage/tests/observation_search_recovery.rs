//! Native PostgreSQL search vectors over an explicit operator-owned restore lineage.
//! This is a seeded component regression, not a complete archive/epoch restore drill.
#[allow(dead_code)]
#[path = "repository/common.rs"]
mod common;
use hiroute_domain::*;
use hiroute_management_storage::{
    PgPool,
    observation_query::PgObservationStore,
    snapshot::{PgGatewaySnapshots, SnapshotProtectionKey},
};
use hiroute_observation::DigestAuthority;
use std::sync::Arc;

fn literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}
fn query() -> ObservationSearchQueryV2 {
    ObservationSearchQueryV2 {
        from_ms: 1000,
        to_ms: 5000,
        session_id: None,
        keyword: "needle".into(),
        limit: 1,
        cursor: None,
        agent_id: None,
        plan_id: None,
        native_model: None,
        outcome: None,
        only_model_switch: false,
    }
}
fn reader(workspace: &WorkspaceId) -> ObservationReaderContext {
    ObservationReaderContext::local_user(
        workspace.clone(),
        "restored-search".into(),
        1,
        1_000_000,
        true,
        true,
    )
    .unwrap()
}
fn seed(f: &common::Fixture, w: &WorkspaceId, epoch: &str, request: &str, session: &str, at: i64) {
    let value = ObservationValuationSummaryV2 {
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
    f.operator_sql(&format!(
        "INSERT INTO hiroute.observation_query_request(workspace,control_epoch,request_id,session_id,turn_id,agent_id,plan_id,outcome,facts_completeness,started_at_ms,updated_at_ms,summary,valuation)
         VALUES({},{},{},{},'search-turn','search-agent','search-plan','accepted','complete',{at},{at},'{{\"attempted_model_count\":1,\"within_request_fallback\":false,\"final_native_model\":\"model-fixture\"}}',{});
         INSERT INTO hiroute.observation_query_attempt_model VALUES({},{},{},'model-fixture');",
        literal(w.as_str()),literal(epoch),literal(request),literal(session),literal(&serde_json::to_string(&value).unwrap()),
        literal(w.as_str()),literal(epoch),literal(request),
    ));
}
fn body(
    f: &common::Fixture,
    w: &WorkspaceId,
    epoch: &str,
    request: &str,
    text: &str,
    authority: &Arc<DigestAuthority>,
    content: (&str, &str, i64),
) {
    let (kind, state, expiry) = content;
    f.runtime().block_on(async {
        let pool = PgPool::open(f.config("runtime")).await.unwrap();
        let id = LogicalRequestId::parse(request).unwrap();
        pool.put_observation_text(
            w,
            epoch,
            &id,
            "search-content",
            "search-occurrence",
            ConversationContentDirectionV2::RequestInput,
            text,
            expiry,
            authority,
        )
        .await
        .unwrap();
        pool.put_observation_catalog_entry(
            w,
            epoch,
            &ObservationCatalogEntryV2 {
                request_id: id,
                content_id: "search-content".into(),
                message_occurrence_id: "search-occurrence".into(),
                message_ordinal: 0,
                part_ordinal: 0,
                role: "user".into(),
                kind: kind.into(),
                direction: "request_input".into(),
                fork_id: "search-fork".into(),
                media_type: "text/plain".into(),
                byte_count: text.len() as u64,
                state: "complete".into(),
                downstream_delivery: None,
                attempt_id: None,
                capture: None,
            },
        )
        .await
        .unwrap();
    });
    if state != "complete" {
        // Negative checkpoint vector: both retained page and catalog agree that
        // these already indexed bytes are incomplete and must stay unsearchable.
        f.operator_sql(&format!(
            "UPDATE hiroute.observation_query_content SET page=jsonb_set(page::jsonb,'{{state}}',to_jsonb({}::text))::text,
             catalog=jsonb_set(catalog::jsonb,'{{state}}',to_jsonb({}::text))::text
             WHERE workspace={} AND control_epoch={} AND request_id={}",
            literal(state),literal(state),literal(w.as_str()),literal(epoch),literal(request),
        ));
    }
}
#[test]
#[ignore = "requires fresh owned native PG16 fixture; seeded recovery-search component"]
fn real_pg_restored_text_and_session_search_keep_scope_cursor_and_content_fences() {
    let f = common::Fixture::load_native();
    f.bootstrap();
    f.runtime().block_on(async {
        let pool = PgPool::open(f.config("migrate")).await.unwrap();
        pool.bootstrap_gateway_sync("hiroute_runtime")
            .await
            .unwrap();
        pool.install_tier1_schema().await.unwrap();
        pool.install_observation_query_schema().await.unwrap();
    });
    let w = common::workspace();
    let snapshots = PgGatewaySnapshots::open(
        f.repository(w.clone()),
        SnapshotProtectionKey::new(ProtectedSecret::new(vec![63; 32]).unwrap()).unwrap(),
    )
    .unwrap();
    let old = snapshots.initialize_workspace().unwrap();
    let current = format!("{old}-search-recovered");
    let ws = literal(w.as_str());
    let o = literal(&old);
    let c = literal(&current);
    f.operator_sql(&format!(
        "INSERT INTO hiroute.gateway_control_epochs(workspace_id,control_epoch,previous_control_epoch,recovery_id,recovery_ready)
         VALUES({ws},{c},{o},'search-recovery',true);
         UPDATE hiroute.gateway_sync_workspaces SET control_epoch={c} WHERE workspace_id={ws};
         CREATE TABLE IF NOT EXISTS hiroute.observation_recovery_lineage(workspace text NOT NULL,control_epoch text NOT NULL,recovery_id text NOT NULL,
          checkpoint_control_epoch text NOT NULL,checkpoint_inventory_sha256 text NOT NULL,read_epochs text[] NOT NULL,PRIMARY KEY(workspace,control_epoch));
         REVOKE ALL ON hiroute.observation_recovery_lineage FROM PUBLIC,hiroute_runtime;
         GRANT SELECT ON hiroute.observation_recovery_lineage TO hiroute_runtime;
         INSERT INTO hiroute.observation_recovery_lineage VALUES({ws},{c},'search-recovery',{o},repeat('c',64),ARRAY[{o},{c}]);
         INSERT INTO hiroute.observation_query_meta(workspace,control_epoch) VALUES({ws},{o}),({ws},{c});"
    ));
    let authority = Arc::new(DigestAuthority::new([42; 32]));
    seed(&f, &w, &old, "old-request", "session-a", 2000);
    seed(&f, &w, &current, "current-request", "session-b", 2100);
    let old_body = "甲İ乙 needle needle";
    body(
        &f,
        &w,
        &old,
        "old-request",
        old_body,
        &authority,
        ("text", "complete", 100_000),
    );
    body(
        &f,
        &w,
        &current,
        "current-request",
        "current needle",
        &authority,
        ("text", "complete", 100_000),
    );
    for (request, kind, state, expiry) in [
        ("opaque-request", "provider_state", "complete", 100_000),
        ("partial-request", "text", "partial", 100_000),
        ("expired-request", "text", "complete", 9000),
    ] {
        seed(&f, &w, &old, request, request, 2200);
        body(
            &f,
            &w,
            &old,
            request,
            "private needle",
            &authority,
            (kind, state, expiry),
        );
    }
    let mut store =
        PgObservationStore::open(f.config("runtime"), current.clone(), authority.clone()).unwrap();
    store.bind_recovery_reads(&w).unwrap();
    let r = reader(&w);
    let q = query();
    let first = store.search_observed_text(&r, &q, 10_000).unwrap();
    assert_eq!(first.hits.len(), 1);
    assert_eq!(first.hits[0].request_id, "old-request");
    assert_eq!(
        first.hits[0].original_text_offset,
        old_body.find("needle").unwrap() as u64
    );
    let sessions = store.search_observed_sessions(&r, &q, 10_000).unwrap();
    assert_eq!(sessions.hits[0].request_id, "current-request");
    let original_cursor = first.next_cursor.clone().unwrap();
    let original_session_cursor = sessions.next_cursor.clone().unwrap();
    // A new eligible older timestamp may not enter an already pinned restored page.
    seed(&f, &w, &current, "late-request", "session-c", 2050);
    body(
        &f,
        &w,
        &current,
        "late-request",
        "late needle",
        &authority,
        ("text", "complete", 100_000),
    );
    let next = ObservationSearchQueryV2 {
        cursor: Some(original_session_cursor.clone()),
        ..q.clone()
    };
    let second = store.search_observed_sessions(&r, &next, 10_000).unwrap();
    assert_eq!(second.hits.len(), 1);
    assert_eq!(second.hits[0].request_id, "old-request");
    assert!(second.next_cursor.is_none());
    let mut hits = first.hits;
    let mut cursor = Some(original_cursor.clone());
    let mut pages = 0;
    while let Some(value) = cursor {
        pages += 1;
        assert!(pages < 20);
        let page = store
            .search_observed_text(
                &r,
                &ObservationSearchQueryV2 {
                    cursor: Some(value),
                    ..q.clone()
                },
                10_000,
            )
            .unwrap();
        hits.extend(page.hits);
        cursor = page.next_cursor;
    }
    assert_eq!(hits.len(), 3);
    assert!(
        hits.iter()
            .all(|hit| ["old-request", "current-request"].contains(&hit.request_id.as_str()))
    );
    for restricted in [
        ObservationReaderContext::local_user(
            w.clone(),
            "facts-only".into(),
            1,
            1_000_000,
            false,
            false,
        )
        .unwrap(),
        reader(&WorkspaceId::parse("foreign-search-workspace").unwrap()),
    ] {
        assert!(matches!(
            store.search_observed_text(&restricted, &q, 10_000),
            Err(ObservationQueryError::Unauthorized)
        ));
        assert!(matches!(
            store.search_observed_sessions(&restricted, &q, 10_000),
            Err(ObservationQueryError::Unauthorized)
        ));
    }
    let runs = ObservationReaderContext::run_scoped(
        w.clone(),
        "run-search".into(),
        1,
        1_000_000,
        ["unrelated-run".into()].into_iter().collect(),
        true,
        true,
    )
    .unwrap();
    assert!(
        store
            .search_observed_text(&runs, &q, 10_000)
            .unwrap()
            .hits
            .is_empty()
    );
    assert!(
        store
            .search_observed_sessions(&runs, &q, 10_000)
            .unwrap()
            .hits
            .is_empty()
    );
    for changed in [
        ObservationSearchQueryV2 {
            keyword: "other".into(),
            cursor: Some(original_cursor.clone()),
            ..q.clone()
        },
        ObservationSearchQueryV2 {
            session_id: Some("session-b".into()),
            cursor: Some(original_cursor.clone()),
            ..q.clone()
        },
    ] {
        assert!(matches!(
            store.search_observed_text(&r, &changed, 10_000),
            Err(ObservationQueryError::StalePreview)
        ));
    }
    let filtered = ObservationSearchQueryV2 {
        agent_id: Some("search-agent".into()),
        plan_id: Some("search-plan".into()),
        native_model: Some("model-fixture".into()),
        outcome: Some("accepted".into()),
        limit: 200,
        ..q.clone()
    };
    assert_eq!(
        store
            .search_observed_sessions(&r, &filtered, 10_000)
            .unwrap()
            .hits
            .len(),
        3
    );
    let old_only = ObservationSearchQueryV2 {
        session_id: Some("session-a".into()),
        limit: 200,
        ..q.clone()
    };
    f.operator_sql(&format!("INSERT INTO hiroute.observation_query_session_tombstone(workspace,control_epoch,session_id,content_only,delete_rollups,deleted_at_ms,through_ms) VALUES({ws},{c},'session-a',true,false,10_000,2500); UPDATE hiroute.observation_query_meta SET visibility=visibility+1 WHERE workspace={ws} AND control_epoch={c}"));
    assert!(
        store
            .search_observed_text(&r, &old_only, 10_000)
            .unwrap()
            .hits
            .is_empty()
    );
    assert!(
        store
            .search_observed_sessions(&r, &old_only, 10_000)
            .unwrap()
            .hits
            .is_empty()
    );
    assert!(matches!(
        store.search_observed_text(
            &r,
            &ObservationSearchQueryV2 {
                cursor: Some(original_cursor),
                ..q.clone()
            },
            10_000
        ),
        Err(ObservationQueryError::StalePreview)
    ));
    assert!(matches!(
        store.search_observed_sessions(
            &r,
            &ObservationSearchQueryV2 {
                cursor: Some(original_session_cursor),
                ..q.clone()
            },
            10_000
        ),
        Err(ObservationQueryError::StalePreview)
    ));
    f.operator_sql(&format!("UPDATE hiroute.observation_query_session_tombstone SET content_only=false WHERE workspace={ws} AND control_epoch={c} AND session_id='session-a'"));
    assert!(
        store
            .search_observed_sessions(&r, &old_only, 10_000)
            .unwrap()
            .hits
            .is_empty()
    );
    seed(&f, &w, &current, "old-request", "duplicate-session", 2300);
    assert!(matches!(
        store.search_observed_text(&r, &q, 10_000),
        Err(ObservationQueryError::Corrupt)
    ));
    assert!(matches!(
        store.search_observed_sessions(&r, &q, 10_000),
        Err(ObservationQueryError::Corrupt)
    ));
    f.evidence("restored-v2-search.json",&serde_json::json!({"scope":"seeded native PostgreSQL component","old_epoch":old,"current_epoch":current,"unicode_original_offsets":true,"restored_page_watermarks":true,"deletion_cursor_invalidation":true,"content_permissions_and_run_scope":true,"incomplete_expired_and_provider_state_excluded":true,"ambiguous_request_refused":true,"archive_restore_acceptance_claimed":false}));
}
