//! Public PG analysis/search must fence content before physical cleanup.
#[allow(dead_code)]
#[path = "repository/common.rs"]
mod common;
#[allow(dead_code)]
#[path = "support/analysis_content_rows.rs"]
mod rows;
use hiroute_domain::*;
use hiroute_management_storage::{
    PgPool,
    observation_query::PgObservationStore,
    snapshot::{PgGatewaySnapshots, SnapshotProtectionKey},
};
use hiroute_observation::DigestAuthority;
use std::sync::Arc;

const DAY: i64 = 86_400_000;
const NOW: i64 = 3 * DAY;

struct Case {
    fixture: common::Fixture,
    workspace: WorkspaceId,
    source: String,
    store: PgObservationStore,
    source_store: PgObservationStore,
    reader: ObservationReaderContext,
}
impl Case {
    fn open(expiry: i64) -> Self {
        let f = common::Fixture::load_native();
        f.bootstrap();
        f.runtime().block_on(async {
            let p = PgPool::open(f.config("migrate")).await.unwrap();
            p.bootstrap_gateway_sync("hiroute_runtime").await.unwrap();
            p.install_tier1_schema().await.unwrap();
            p.install_observation_query_schema().await.unwrap();
        });
        let w = common::workspace();
        let snapshots = PgGatewaySnapshots::open(
            f.repository(w.clone()),
            SnapshotProtectionKey::new(ProtectedSecret::new(vec![91; 32]).unwrap()).unwrap(),
        )
        .unwrap();
        let old = snapshots.initialize_workspace().unwrap();
        f.operator_sql(&format!(
            "INSERT INTO hiroute.observation_query_meta(workspace,control_epoch) VALUES({},{})",
            rows::literal(w.as_str()),
            rows::literal(&old)
        ));
        let current = old.clone();
        let authority = Arc::new(DigestAuthority::new([92; 32]));
        for (epoch, id, session, at, deadline) in [
            (&old, "old-a", "old-session", NOW - 2 * DAY, expiry),
            (&current, "current-a", "live-session", NOW - 1000, NOW + DAY),
        ] {
            rows::request(&f, &w, epoch, id, at, 37, 10, 0, "model-a", 1);
            f.operator_sql(&format!(
                "INSERT INTO hiroute.observation_query_legacy_session(workspace,control_epoch,session_id,agent_id,correlation,started_at_ms,updated_at_ms,facts_completeness,content_completeness) VALUES({},{},{},'analysis-agent','agent_supplied',{at},{at},'complete','unknown'); UPDATE hiroute.observation_query_request SET session_id={} WHERE workspace={} AND control_epoch={} AND request_id={}",
                rows::literal(w.as_str()),rows::literal(epoch),rows::literal(session),
                rows::literal(session),rows::literal(w.as_str()),rows::literal(epoch),rows::literal(id)
            ));
            // The amount fixture's placeholder relation is sufficient for thin
            // accounting reads, but text anchors decode the full public link.
            let link = RunObservationLink {
                workspace_id: w.clone(),
                request_id: LogicalRequestId::parse(id).unwrap(),
                task_id: "content-visibility-task".into(),
                run_id: "analysis-run".into(),
                producer_epoch: format!("producer-{epoch}"),
                source_event_id: format!("relation-{id}"),
                plan_id: "value-plan".into(),
                plan_revision: "1".into(),
                publication_ref: "seeded-pinned-v1".into(),
                harness_id: "content-visibility-harness".into(),
                protocol_kind: "responses".into(),
                native_session_id: Some(session.into()),
                native_turn_id: Some(format!("turn-{id}")),
                parent_context_ref: None,
                continued_from_run_id: None,
            };
            let scope = CanonicalDigest::of(&(
                &link.task_id,
                &link.run_id,
                &link.plan_id,
                &link.plan_revision,
                &link.publication_ref,
                &link.harness_id,
                &link.protocol_kind,
                &link.native_session_id,
                &link.native_turn_id,
                &link.parent_context_ref,
                &link.continued_from_run_id,
            ))
            .unwrap();
            f.operator_sql(&format!(
                "UPDATE hiroute.observation_query_relation SET body={},scope_digest={} WHERE workspace={} AND control_epoch={} AND request_id={}",
                rows::literal(&serde_json::to_string(&link).unwrap()),
                rows::literal(scope.as_str()), rows::literal(w.as_str()),
                rows::literal(epoch), rows::literal(id)
            ));
            f.runtime().block_on(async {
                let p = PgPool::open(f.config("runtime")).await.unwrap();
                let request = LogicalRequestId::parse(id).unwrap();
                p.put_observation_text(
                    &w,
                    epoch,
                    &request,
                    "body",
                    "occurrence",
                    ConversationContentDirectionV2::RequestInput,
                    "searchable needle",
                    deadline,
                    &authority,
                )
                .await
                .unwrap();
                p.put_observation_catalog_entry(
                    &w,
                    epoch,
                    &ObservationCatalogEntryV2 {
                        request_id: request,
                        content_id: "body".into(),
                        message_occurrence_id: "occurrence".into(),
                        message_ordinal: 0,
                        part_ordinal: 0,
                        role: "user".into(),
                        kind: "text".into(),
                        direction: "request_input".into(),
                        fork_id: "fork".into(),
                        media_type: "text/plain".into(),
                        byte_count: 17,
                        state: "complete".into(),
                        downstream_delivery: None,
                        attempt_id: None,
                        capture: None,
                    },
                )
                .await
                .unwrap();
            });
        }
        let source_store =
            PgObservationStore::open(f.config("runtime"), old.clone(), authority.clone()).unwrap();
        source_store
            .run_retention(&ObservationPrincipalV1::local_user(w.clone()), NOW)
            .unwrap();
        let store = PgObservationStore::open(f.config("runtime"), current, authority).unwrap();
        store
            .run_retention(&ObservationPrincipalV1::local_user(w.clone()), NOW)
            .unwrap();
        let reader = ObservationReaderContext::local_user(
            w.clone(),
            "content-visibility".into(),
            1,
            NOW + 10 * DAY,
            true,
            true,
        )
        .unwrap();
        let case = Self {
            fixture: f,
            workspace: w,
            source: old,
            store,
            source_store,
            reader,
        };
        // Establish valid ordinary-search anchors before introducing any
        // policy, expiry or erasure change in the regression itself.
        let query = Self::search_query();
        for hits in [
            case.store
                .search_observed_text(&case.reader, &query, NOW)
                .unwrap()
                .hits,
            case.store
                .search_observed_sessions(&case.reader, &query, NOW)
                .unwrap()
                .hits,
        ] {
            assert_eq!(hits.len(), 2);
            for hit in &hits {
                assert_eq!(hit.native_turn_id, Some(format!("turn-{}", hit.request_id)));
            }
            assert_eq!(
                hits.into_iter()
                    .map(|hit| hit.request_id)
                    .collect::<std::collections::BTreeSet<_>>(),
                std::collections::BTreeSet::from(["old-a".into(), "current-a".into()]),
            );
        }
        case
    }
    fn read(
        &self,
        q: &ObservationAnalysisQueryV1,
        now: i64,
    ) -> Result<ObservationAnalysisPageV1, ObservationQueryError> {
        let range = AnalysisTimeRangeV1 {
            requested_from_ms: 0,
            requested_to_ms: NOW,
            effective_from_ms: 0,
            effective_to_ms: NOW,
            from_utc_offset_seconds: 0,
            to_utc_offset_seconds: 0,
            clipped_for_retention: false,
        };
        self.store.observation_analysis(
            &self.reader,
            q,
            (q.analysis_scope.is_none() && q.cursor.is_none()).then_some(&range),
            None,
            now,
        )
    }
    fn keyword(&self, now: i64) -> ObservationAnalysisPageV1 {
        let mut q = ObservationAnalysisQueryV1::new(AnalysisViewV1::Conversations);
        q.query = Some("needle".into());
        q.limit = 1;
        let page = self.read(&q, now).unwrap();
        if let Some(cursor) = &page.next_cursor {
            // A continuation binds the original keyword as well as its limit.
            // Prove this exact request succeeds before testing invalidation.
            q.cursor = Some(cursor.clone());
            let next = self.read(&q, now).unwrap();
            assert_eq!(next.conversations.len(), 1);
            assert!(next.next_cursor.is_none());
        }
        page
    }
    fn stale(&self, page: &ObservationAnalysisPageV1, now: i64) {
        let mut q = ObservationAnalysisQueryV1::new(AnalysisViewV1::Conversations);
        q.analysis_scope = page.analysis_scope.clone();
        q.limit = 1;
        assert_eq!(
            self.read(&q, now).unwrap_err(),
            ObservationQueryError::StalePreview
        );
        q.analysis_scope = None;
        q.query = Some("needle".into());
        q.cursor = page.next_cursor.clone();
        assert!(
            q.cursor.is_some(),
            "two keyword groups must exercise a retained page cursor"
        );
        assert_eq!(
            self.read(&q, now).unwrap_err(),
            ObservationQueryError::StalePreview
        );
    }
    fn search_query() -> ObservationSearchQueryV2 {
        ObservationSearchQueryV2 {
            from_ms: 0,
            to_ms: NOW,
            session_id: None,
            keyword: "needle".into(),
            limit: 200,
            cursor: None,
            agent_id: None,
            plan_id: None,
            native_model: None,
            outcome: None,
            only_model_switch: false,
        }
    }
    fn old_not_searchable(&self, now: i64) {
        let q = Self::search_query();
        for hits in [
            self.store
                .search_observed_text(&self.reader, &q, now)
                .unwrap()
                .hits,
            self.store
                .search_observed_sessions(&self.reader, &q, now)
                .unwrap()
                .hits,
        ] {
            assert!(!hits.is_empty(), "a live sibling body remains searchable");
            assert!(hits.iter().all(|hit| hit.request_id == "current-a"));
        }
        let fresh = self.keyword(now);
        assert_eq!(fresh.conversations.len(), 1);
        assert_eq!(fresh.conversations[0].first_at_ms, NOW - 1000);
        assert!(fresh.next_cursor.is_none());
    }
    fn policy(&self, days: u32) {
        let principal = ObservationPrincipalV1::local_user(self.workspace.clone());
        let revision = self
            .source_store
            .capture_storage_status(&self.reader, NOW)
            .unwrap()
            .revision;
        self.source_store
            .set_capture_storage_policy(
                &self.reader,
                &principal,
                revision,
                512 * 1024 * 1024,
                days,
                NOW,
            )
            .unwrap();
    }
}

#[test]
#[ignore = "requires fresh exclusive owned PostgreSQL16 fixture; current content visibility"]
fn keyword_scopes_and_hydration_observe_retention_before_gc_and_never_revive() {
    let c = Case::open(NOW + DAY);
    let keyword = c.keyword(NOW);
    assert!(keyword.next_cursor.is_some());
    let all = c
        .read(
            &ObservationAnalysisQueryV1::new(AnalysisViewV1::Conversations),
            NOW,
        )
        .unwrap();
    let old = all
        .conversations
        .iter()
        .find(|g| g.first_at_ms == NOW - 2 * DAY)
        .unwrap();
    let mut money = ObservationAnalysisQueryV1::new(AnalysisViewV1::CostRanking);
    money.basis = Some(AnalysisCostBasisV1::Recorded);
    money.currency = Some("USD".into());
    money.valuation_kind = Some(PriceValuationKindV1::UsageEstimate);
    let frozen = c.read(&money, NOW).unwrap();
    assert!(!frozen.costs.is_empty());
    assert!(frozen.numeric_watermark.is_some());
    money.analysis_scope = frozen.analysis_scope.clone();
    c.policy(1);
    // No cleanup: old page and searchable chunks are still physically retained.
    c.fixture.runtime().block_on(async {
        let p=PgPool::open(c.fixture.config("runtime")).await.unwrap();
        let db=p.get().await.unwrap();
        assert!(db.query_one("SELECT EXISTS(SELECT 1 FROM observation_query_content WHERE workspace=$1 AND control_epoch=$2 AND request_id='old-a')",&[&c.workspace.as_str(),&c.source]).await.unwrap().get::<_,bool>(0));
    });
    c.stale(&keyword, NOW);
    c.old_not_searchable(NOW);
    assert_eq!(
        c.store
            .observed_content_page(
                &c.reader,
                &ObservationContentQueryV2 {
                    request_id: LogicalRequestId::parse("old-a").unwrap(),
                    content_id: "body".into(),
                    cursor: None,
                    anchor_offset: None,
                },
                NOW
            )
            .unwrap_err(),
        ObservationQueryError::NotFound,
    );
    let mut detail = ObservationAnalysisQueryV1::new(AnalysisViewV1::Conversation);
    detail.analysis_scope = all.analysis_scope;
    detail.session_id = Some(old.analysis_session_id.clone());
    let page = c.read(&detail, NOW).unwrap();
    assert_eq!(page.requests.len(), 1);
    assert!(
        page.requests[0].content.is_empty(),
        "expired content must not produce even a reference"
    );
    let after = c.read(&money, NOW).unwrap();
    assert_eq!(
        serde_json::to_value(&after.costs).unwrap(),
        serde_json::to_value(&frozen.costs).unwrap()
    );
    assert_eq!(after.numeric_watermark, frozen.numeric_watermark);
    assert_eq!(after.price_capture_ref, frozen.price_capture_ref);
    c.policy(7);
    c.old_not_searchable(NOW);
}

#[test]
#[ignore = "requires fresh exclusive owned PostgreSQL16 fixture; no-GC original deadline"]
fn keyword_scope_expires_with_its_matching_body_without_cleanup_or_visibility_write() {
    let c = Case::open(NOW + 1000);
    let page = c.keyword(NOW);
    c.stale(&page, NOW + 1000);
    c.old_not_searchable(NOW + 1000);
}

#[test]
#[ignore = "requires fresh exclusive owned PostgreSQL16 fixture; independent erasure writer"]
fn current_keyword_scope_and_cursor_are_stale_after_content_only_deletion() {
    let c = Case::open(NOW + DAY);
    let page = c.keyword(NOW);
    let principal = ObservationPrincipalV1::local_user(c.workspace.clone());
    let spec = SessionDeletionSpecV1 {
        workspace_id: c.workspace.clone(),
        session_id: SessionId::parse("old-session").unwrap(),
        data_class: DeletionDataClass::ContentOnly,
        delete_rollups: false,
    };
    let preview = c
        .source_store
        .preview_session_deletion_v2(&principal, &spec, NOW)
        .unwrap();
    c.source_store
        .apply_session_deletion_v2(&principal, &preview, &preview.change_digest, NOW)
        .unwrap();
    c.stale(&page, NOW);
    c.old_not_searchable(NOW);
}

#[test]
#[ignore = "requires fresh exclusive owned PostgreSQL16 fixture; retained scope upgrade"]
fn legacy_keyword_scope_without_visibility_lease_requires_a_fresh_search() {
    let c = Case::open(NOW + DAY);
    let keyword = c.keyword(NOW);
    let plain = c
        .read(
            &ObservationAnalysisQueryV1::new(AnalysisViewV1::Conversations),
            NOW,
        )
        .unwrap();
    c.fixture.operator_sql(&format!(
        "UPDATE hiroute.observation_analysis_scope SET body=(body::jsonb-'keyword_visibility'-'keyword_expires_ms')::text WHERE workspace={}",
        rows::literal(c.workspace.as_str())
    ));
    c.stale(&keyword, NOW);
    let mut q = ObservationAnalysisQueryV1::new(AnalysisViewV1::Conversations);
    q.analysis_scope = plain.analysis_scope;
    assert_eq!(c.read(&q, NOW).unwrap().conversations.len(), 2);
}

#[test]
#[ignore = "requires fresh exclusive owned PostgreSQL16 fixture; expired partial index"]
fn expired_unindexed_body_does_not_mark_a_fresh_keyword_population_partial() {
    let c = Case::open(NOW + DAY);
    c.fixture.operator_sql(&format!(
        "DELETE FROM hiroute.observation_query_content_chunk WHERE workspace={} AND control_epoch={} AND request_id='old-a'",
        rows::literal(c.workspace.as_str()), rows::literal(&c.source)
    ));
    assert!(
        c.keyword(NOW)
            .gaps
            .iter()
            .any(|gap| gap == "index_unavailable")
    );
    c.policy(1);
    assert!(
        !c.keyword(NOW)
            .gaps
            .iter()
            .any(|gap| gap == "index_unavailable")
    );
    c.old_not_searchable(NOW);
}
