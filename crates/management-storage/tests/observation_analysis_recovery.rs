//! Six public PG analysis queries over explicitly seeded checkpoint/current inputs.
//! No archive restore, epoch-owner receipts or provider calls are fabricated here.
#[allow(dead_code)]
#[path = "repository/common.rs"]
mod common;
#[path = "support/restored_analysis_erasure.rs"]
mod erasure;
#[path = "support/restored_analysis_rows.rs"]
mod rows;
#[allow(dead_code)]
#[path = "support/restored_value_rows.rs"]
mod value_rows;
use hiroute_domain::*;
use hiroute_management_storage::{
    PgPool,
    observation_query::PgObservationStore,
    snapshot::{PgGatewaySnapshots, SnapshotProtectionKey},
};
use hiroute_observation::DigestAuthority;
use std::sync::Arc;
const SESSION: &str = "same-physical-session";
const NOW: i64 = 5000;
fn reader(w: &WorkspaceId) -> ObservationReaderContext {
    ObservationReaderContext::local_user(
        w.clone(),
        "analysis-recovery".into(),
        1,
        NOW + 8_000_000,
        true,
        true,
    )
    .unwrap()
}
fn range() -> AnalysisTimeRangeV1 {
    AnalysisTimeRangeV1 {
        requested_from_ms: 0,
        requested_to_ms: 4000,
        effective_from_ms: 0,
        effective_to_ms: 4000,
        from_utc_offset_seconds: 0,
        to_utc_offset_seconds: 0,
        clipped_for_retention: false,
    }
}
fn q(view: AnalysisViewV1) -> ObservationAnalysisQueryV1 {
    let mut q = ObservationAnalysisQueryV1::new(view);
    q.limit = 200;
    q
}
fn sum(page: &ObservationAnalysisPageV1) -> u64 {
    page.costs.iter().filter_map(|r| r.known_sum_micros).sum()
}

#[test]
#[ignore = "requires fresh exclusive owned PostgreSQL16 fixture; seeded six-view component"]
fn recovered_six_views_pin_each_source_epoch_without_crossing_deletion_or_cursor_authority() {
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
        SnapshotProtectionKey::new(ProtectedSecret::new(vec![56; 32]).unwrap()).unwrap(),
    )
    .unwrap();
    let old = snapshots.initialize_workspace().unwrap();
    let current = format!("{old}-analysis-current");
    f.operator_sql(&format!(
        "INSERT INTO hiroute.observation_query_meta(workspace,control_epoch) VALUES({},{})",
        rows::literal(w.as_str()),
        rows::literal(&old)
    ));
    rows::request(&f, &w, &old, "old-a", 1000, 37, 10, 5, "model-a", 1);
    rows::request(&f, &w, &old, "old-b", 1200, 13, 11, 0, "model-b", 2);
    rows::reason(&f, &w, &old);
    let authority = Arc::new(DigestAuthority::new([87; 32]));
    let old_store =
        PgObservationStore::open(f.config("runtime"), old.clone(), authority.clone()).unwrap();
    old_store
        .run_retention(&ObservationPrincipalV1::local_user(w.clone()), NOW)
        .unwrap();
    let admitted = reader(&w);
    let old_page = old_store
        .observation_analysis(
            &admitted,
            &q(AnalysisViewV1::Conversations),
            Some(&range()),
            None,
            NOW,
        )
        .unwrap();
    let old_token = old_page.analysis_scope.unwrap();
    f.runtime().block_on(async {
        let p = PgPool::open(f.config("runtime")).await.unwrap();
        let request = LogicalRequestId::parse("old-a").unwrap();
        p.put_observation_text(
            &w,
            &old,
            &request,
            "old-content",
            "old-occurrence",
            ConversationContentDirectionV2::RequestInput,
            "checkpoint searchable body",
            8_000_000,
            &authority,
        )
        .await
        .unwrap();
        p.put_observation_catalog_entry(
            &w,
            &old,
            &ObservationCatalogEntryV2 {
                request_id: request,
                content_id: "old-content".into(),
                message_occurrence_id: "old-occurrence".into(),
                message_ordinal: 0,
                part_ordinal: 0,
                role: "user".into(),
                kind: "text".into(),
                direction: "request_input".into(),
                fork_id: "old-fork".into(),
                media_type: "text/plain".into(),
                byte_count: 26,
                state: "complete".into(),
                downstream_delivery: None,
                attempt_id: None,
                capture: None,
            },
        )
        .await
        .unwrap();
    });
    rows::activate(&f, &w, &old, &current);
    rows::request(
        &f,
        &w,
        &current,
        "current-a",
        3000,
        23,
        20,
        10,
        "model-a",
        1,
    );
    rows::request(&f, &w, &current, "current-b", 3200, 17, 15, 0, "model-b", 2);
    let mut store =
        PgObservationStore::open(f.config("runtime"), current.clone(), authority).unwrap();
    store.bind_recovery_reads(&w).unwrap();
    store
        .run_retention(&ObservationPrincipalV1::local_user(w.clone()), NOW)
        .unwrap();
    let checkpoint = rows::fingerprint(&f, &w, &old);
    let mut stale = q(AnalysisViewV1::Conversations);
    stale.analysis_scope = Some(old_token);
    assert!(matches!(
        store.observation_analysis(&admitted, &stale, None, None, NOW),
        Err(ObservationQueryError::StalePreview)
    ));
    let limited = ObservationReaderContext::run_scoped(
        w.clone(),
        "analysis-recovery".into(),
        1,
        NOW + 8_000_000,
        std::collections::BTreeSet::from(["analysis-run".into()]),
        true,
        true,
    )
    .unwrap();
    assert!(matches!(
        store.observation_analysis(
            &limited,
            &q(AnalysisViewV1::Conversations),
            Some(&range()),
            None,
            NOW
        ),
        Err(ObservationQueryError::Unauthorized)
    ));
    let no_content = ObservationReaderContext::local_user(
        w.clone(),
        "analysis-recovery".into(),
        1,
        NOW + 8_000_000,
        false,
        false,
    )
    .unwrap();
    assert!(matches!(
        store.observation_analysis(
            &no_content,
            &q(AnalysisViewV1::Conversation),
            Some(&range()),
            None,
            NOW
        ),
        Err(ObservationQueryError::Unauthorized)
    ));
    let mut search = q(AnalysisViewV1::Conversations);
    search.query = Some("searchable".into());
    assert!(matches!(
        store.observation_analysis(&no_content, &search, Some(&range()), None, NOW),
        Err(ObservationQueryError::Unauthorized)
    ));
    let mut page_query = q(AnalysisViewV1::Conversations);
    page_query.limit = 1;
    let first = store
        .observation_analysis(&admitted, &page_query, Some(&range()), None, NOW)
        .unwrap();
    assert_eq!(first.conversations.len(), 1);
    assert_eq!(first.conversations[0].request_count, 2);
    let mut next = q(AnalysisViewV1::Conversations);
    next.limit = 1;
    next.cursor = first.next_cursor.clone();
    let second = store
        .observation_analysis(&admitted, &next, None, None, NOW)
        .unwrap();
    assert_eq!(second.conversations.len(), 1);
    assert_eq!(second.conversations[0].request_count, 2);
    assert_ne!(
        first.conversations[0].analysis_session_id, second.conversations[0].analysis_session_id,
        "same raw session IDs do not prove cross-epoch native continuation"
    );
    let mut all = q(AnalysisViewV1::Conversations);
    all.analysis_scope = first.analysis_scope.clone();
    let groups = store
        .observation_analysis(&admitted, &all, None, None, NOW)
        .unwrap();
    assert_eq!(groups.conversations.len(), 2);
    let old_anchor = groups
        .conversations
        .iter()
        .find(|v| v.analysis_session_id != SESSION)
        .unwrap()
        .analysis_session_id
        .clone();
    let mut ambiguous = q(AnalysisViewV1::Conversation);
    ambiguous.analysis_scope = first.analysis_scope.clone();
    ambiguous.session_id = Some(SESSION.into());
    assert!(matches!(
        store.observation_analysis(&admitted, &ambiguous, None, None, NOW),
        Err(ObservationQueryError::InvalidQuery)
    ));
    let mut conversation = q(AnalysisViewV1::Conversation);
    conversation.analysis_scope = first.analysis_scope.clone();
    conversation.session_id = Some(old_anchor.clone());
    let detail = store
        .observation_analysis(&admitted, &conversation, None, None, NOW)
        .unwrap();
    assert_eq!(detail.requests.len(), 2);
    assert!(
        detail
            .requests
            .iter()
            .all(|r| r.request.request_id.starts_with("old-"))
    );
    assert_eq!(
        detail
            .requests
            .iter()
            .find(|r| r.request.request_id == "old-a")
            .unwrap()
            .content[0]
            .text
            .as_deref(),
        Some("checkpoint searchable body")
    );
    for view in [AnalysisViewV1::Routing, AnalysisViewV1::Switches] {
        let mut query = q(view);
        query.analysis_scope = first.analysis_scope.clone();
        query.include_decision_failure = true;
        let result = store
            .observation_analysis(&admitted, &query, None, None, NOW)
            .unwrap();
        let changes = result
            .transitions
            .iter()
            .filter(|v| v.kind == AnalysisTransitionKindV1::BetweenTurnChange)
            .collect::<Vec<_>>();
        assert_eq!(changes.len(), 2);
        assert!(
            result
                .transitions
                .iter()
                .filter(|t| t.request_id == "old-b")
                .any(|t| t.decision_failure.is_some())
        );
        assert!(changes.iter().all(|v| {
            v.previous_request_id
                .as_ref()
                .is_some_and(|p| p.starts_with("old-") == v.request_id.starts_with("old-"))
        }));
        if view == AnalysisViewV1::Routing {
            assert!(
                result
                    .transitions
                    .iter()
                    .filter(|v| v.request_id == "current-a")
                    .all(|v| v.previous_request_id.is_none())
            );
        }
    }
    let mut cost = q(AnalysisViewV1::CostRanking);
    cost.analysis_scope = first.analysis_scope.clone();
    cost.basis = Some(AnalysisCostBasisV1::Recorded);
    cost.currency = Some("USD".into());
    cost.valuation_kind = Some(PriceValuationKindV1::UsageEstimate);
    let cost_page = store
        .observation_analysis(&admitted, &cost, None, None, NOW)
        .unwrap();
    assert_eq!(sum(&cost_page), 90);
    assert!(cost_page.numeric_watermark.is_some());
    let mut saving = q(AnalysisViewV1::SavingsSummary);
    saving.currency = Some("USD".into());
    let prices = rows::prices(&w, NOW);
    let savings = store
        .observation_analysis(&admitted, &saving, Some(&range()), Some(&prices), NOW)
        .unwrap();
    assert_eq!(savings.savings.as_ref().unwrap().compared_request_count, 4);
    let mut frozen = saving.clone();
    frozen.analysis_scope = savings.analysis_scope.clone();
    let mut changed = prices.clone();
    changed.prices.clear();
    changed.evaluated_at_ms = NOW + 100;
    let repeat = store
        .observation_analysis(&admitted, &frozen, None, Some(&changed), NOW)
        .unwrap();
    assert_eq!(
        serde_json::to_value(&repeat.savings).unwrap(),
        serde_json::to_value(&savings.savings).unwrap()
    );
    assert_eq!(repeat.price_capture_ref, savings.price_capture_ref);
    // A later reported-usage settlement advances only the serving E. Existing
    // scopes keep both their old per-source inputs and the originally captured P.
    rows::advance_usage(&f, &w, &current);
    store
        .run_retention(&ObservationPrincipalV1::local_user(w.clone()), NOW)
        .unwrap();
    assert_eq!(
        sum(&store
            .observation_analysis(&admitted, &cost, None, None, NOW)
            .unwrap()),
        90
    );
    let mut fresh = cost.clone();
    fresh.analysis_scope = None;
    assert_eq!(
        sum(&store
            .observation_analysis(&admitted, &fresh, Some(&range()), None, NOW)
            .unwrap()),
        967
    );
    let repeat = store
        .observation_analysis(&admitted, &frozen, None, Some(&changed), NOW)
        .unwrap();
    assert_eq!(
        serde_json::to_value(&repeat.savings).unwrap(),
        serde_json::to_value(&savings.savings).unwrap()
    );
    // SessionId has no analysis-prefix reservation. A valid current physical
    // identifier can equal the old synthetic anchor and must not merge groups.
    rows::collision(&f, &w, &current, &old);
    assert!(matches!(
        store.observation_analysis(
            &admitted,
            &q(AnalysisViewV1::Conversations),
            Some(&range()),
            None,
            NOW
        ),
        Err(ObservationQueryError::Corrupt)
    ));
    rows::remove_projection(&f, &w, &current, "anchor-collision");
    // Deliberate duplicate-projection negative, then remove that seeded row.
    rows::request(&f, &w, &current, "old-a", 3500, 37, 10, 5, "model-a", 3);
    f.operator_sql(&format!("UPDATE hiroute.observation_query_meta SET revision=revision+1 WHERE workspace={} AND control_epoch={}",rows::literal(w.as_str()),rows::literal(&current)));
    assert!(matches!(
        store.observation_analysis(
            &admitted,
            &q(AnalysisViewV1::CostRanking),
            Some(&range()),
            None,
            NOW
        ),
        Err(ObservationQueryError::Corrupt)
    ));
    rows::remove_projection(&f, &w, &current, "old-a");
    let mut keyword = q(AnalysisViewV1::Conversations);
    keyword.query = Some("searchable".into());
    let found = store
        .observation_analysis(&admitted, &keyword, Some(&range()), None, NOW)
        .unwrap();
    assert_eq!(found.conversations.len(), 1);
    let spec = SessionDeletionSpecV1 {
        workspace_id: w.clone(),
        session_id: SessionId::parse(SESSION).unwrap(),
        data_class: DeletionDataClass::ContentOnly,
        delete_rollups: false,
    };
    let principal = ObservationPrincipalV1::local_user(w.clone());
    let preview = store
        .preview_session_deletion_v2(&principal, &spec, NOW)
        .unwrap();
    assert_eq!(
        rows::fingerprint(&f, &w, &old),
        checkpoint,
        "all serving reads, current settlement and negative queries preserve old projections"
    );
    let before_old = erasure::snapshot(&f, &w, &old);
    let before_current = erasure::snapshot(&f, &w, &current);
    assert_eq!(before_old["content"].as_array().unwrap().len(), 1);
    assert!(!before_old["chunks"].as_array().unwrap().is_empty());
    assert_eq!(before_old["reason"].as_array().unwrap().len(), 1);
    store
        .apply_session_deletion_v2(&principal, &preview, &preview.change_digest, NOW)
        .unwrap();
    let erased_old = erasure::snapshot(&f, &w, &old);
    let erased_current = erasure::snapshot(&f, &w, &current);
    erasure::assert_content_only(&before_old, &erased_old, &w, &old, preview.through_ms);
    erasure::assert_content_only(
        &before_current,
        &erased_current,
        &w,
        &current,
        preview.through_ms,
    );
    let after_content_erase = rows::fingerprint(&f, &w, &old);
    let redacted = store
        .observation_analysis(&admitted, &conversation, None, None, NOW)
        .unwrap();
    assert!(
        redacted
            .requests
            .iter()
            .all(|r| r.content.is_empty() && r.content_state == "deleted")
    );
    let mut hidden_reason = q(AnalysisViewV1::Routing);
    hidden_reason.analysis_scope = first.analysis_scope.clone();
    hidden_reason.include_decision_failure = true;
    let hidden_reason = store
        .observation_analysis(&admitted, &hidden_reason, None, None, NOW)
        .unwrap();
    assert!(
        hidden_reason
            .transitions
            .iter()
            .filter(|t| t.request_id.starts_with("old-"))
            .all(|t| t.decision_failure.is_none())
    );
    keyword.analysis_scope = found.analysis_scope;
    assert!(matches!(
        store.observation_analysis(&admitted, &keyword, None, None, NOW),
        Err(ObservationQueryError::StalePreview)
    ));
    assert_eq!(
        sum(&store
            .observation_analysis(&admitted, &cost, None, None, NOW)
            .unwrap()),
        90
    );
    assert_eq!(
        rows::fingerprint(&f, &w, &old),
        after_content_erase,
        "serving redacted reads do not perform further historical mutation"
    );
    let mut full = spec;
    full.data_class = DeletionDataClass::FactsAndContent;
    full.delete_rollups = true;
    let preview = store
        .preview_session_deletion_v2(&principal, &full, NOW)
        .unwrap();
    store
        .apply_session_deletion_v2(&principal, &preview, &preview.change_digest, NOW)
        .unwrap();
    let fully_erased_old = erasure::snapshot(&f, &w, &old);
    let fully_erased_current = erasure::snapshot(&f, &w, &current);
    erasure::assert_full(&erased_old, &fully_erased_old, &w, &old, preview.through_ms);
    erasure::assert_full(
        &erased_current,
        &fully_erased_current,
        &w,
        &current,
        preview.through_ms,
    );
    let after_full_erase = rows::fingerprint(&f, &w, &old);
    assert!(matches!(
        store.observation_analysis(&admitted, &conversation, None, None, NOW),
        Err(ObservationQueryError::StalePreview)
    ));
    let empty = store
        .observation_analysis(
            &admitted,
            &q(AnalysisViewV1::Conversations),
            Some(&range()),
            None,
            NOW,
        )
        .unwrap();
    assert!(empty.conversations.is_empty());
    assert_eq!(
        rows::fingerprint(&f, &w, &old),
        after_full_erase,
        "reads after authorized full erasure do not mutate historical projections"
    );
    f.evidence("analysis-six-view-recovery-component.json",&serde_json::json!({"scope":"seeded real PostgreSQL component; no actual archive promotion or model calls","old_epoch":old,"current_epoch":current,"six_public_views":true,"recorded_known_micros":90,"same_raw_session_namespaces_not_joined":true,"old_cursor_stale":true,"original_numeric_and_current_P_pinned":true,"current_tombstones_mask_old_content_and_keyword_scopes":true,"pure_reads_preserve_old_rows":true,"content_only_erasure_verified_in_both_epochs":true,"full_erasure_verified_in_both_epochs":true,"old_table_sha256":{"before":erasure::table_digests(&before_old),"content_only":erasure::table_digests(&erased_old),"full":erasure::table_digests(&fully_erased_old)},"current_table_sha256":{"before":erasure::table_digests(&before_current),"content_only":erasure::table_digests(&erased_current),"full":erasure::table_digests(&fully_erased_current)}}));
}
