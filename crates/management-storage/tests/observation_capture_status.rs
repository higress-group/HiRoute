//! Synthetic evidence in an owned PG fixture, read through the production
//! Sessions, legacy CLI and catalog query ports.
#[allow(dead_code)]
#[path = "repository/common.rs"]
mod common;

use hiroute_domain::*;
use hiroute_management_storage::{PgPool, observation_query::PgObservationStore};
use hiroute_observation::DigestAuthority;
use std::{collections::BTreeMap, sync::Arc};

const DAY: i64 = 86_400_000;

fn now_ms() -> i64 {
    i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

async fn setup() -> (common::Fixture, PgPool, WorkspaceId, String) {
    let fixture = common::Fixture::load_native();
    fixture.control("start");
    let migrate = PgPool::open(fixture.config("migrate")).await.unwrap();
    migrate.bootstrap("hiroute_runtime").await.unwrap();
    migrate.install_tier1_schema().await.unwrap();
    migrate.install_observation_query_schema().await.unwrap();
    let workspace = common::workspace();
    let epoch = format!(
        "capture-status-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let pool = PgPool::open(fixture.config("runtime")).await.unwrap();
    (fixture, pool, workspace, epoch)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an exclusive owned native PostgreSQL fixture"]
async fn management_sessions_classify_retained_capture_evidence() {
    let (fixture, pool, workspace, epoch) = setup().await;
    let now = now_ms();
    fixture.operator_sql(&format!(
        include_str!("support/observation_capture_status.sql"),
        workspace = workspace,
        epoch = epoch,
        started = now - 1000,
        finished = now - 900,
        expires = now + DAY,
    ));

    let store = PgObservationStore::from_pool(
        pool.clone(),
        epoch.clone(),
        Arc::new(DigestAuthority::new([61; 32])),
    )
    .unwrap();
    let reader = ObservationReaderContext::local_user(
        workspace.clone(),
        "reader-capture-status".into(),
        1,
        now + 10_000,
        true,
        false,
    )
    .unwrap();
    let query = ObservationRequestQuery {
        from_ms: 0,
        to_ms: now,
        session_id: None,
        request_id: None,
        limit: 3,
        cursor: None,
        agent_id: None,
        plan_id: None,
        native_model: None,
        outcome: None,
        only_model_switch: false,
    };
    let mut paged = query.clone();
    let mut observed = BTreeMap::new();
    let mut historical_requests = 0;
    loop {
        let page = store.observed_sessions(&reader, &paged, now).unwrap();
        for session in page.sessions {
            if session.session_id.starts_with("legacy-") {
                historical_requests += session.request_count;
            }
            let old = observed.insert(session.session_id, session.content_completeness);
            assert!(old.is_none());
        }
        let Some(cursor) = page.next_cursor else {
            break;
        };
        paged.cursor = Some(cursor);
    }
    let legacy = store
        .list_sessions(
            &workspace,
            &SessionListQueryV1 {
                include_unlinked: true,
                ..Default::default()
            },
        )
        .unwrap();
    let legacy: BTreeMap<_, _> = legacy
        .sessions
        .into_iter()
        .map(|row| (row.session_id.to_string(), row.content_completeness))
        .collect();
    assert_eq!(observed, legacy);
    let legacy_rows = observed.iter().filter(|(id, _)| id.starts_with("legacy-"));
    assert_eq!(legacy_rows.clone().count(), 9);
    assert_eq!(historical_requests, 11);
    assert!(
        legacy_rows
            .into_iter()
            .all(|(_, state)| *state == ContentCompleteness::Unknown)
    );

    use ContentCompleteness::*;
    for (id, expected, roots_partial) in [
        ("disabled", NotCaptured, false),
        ("enabled-empty", Unknown, false),
        ("contradiction", Unknown, false),
        ("pending", Unknown, false),
        ("open-fork", Unknown, false),
        ("aborted", Partial, true),
        ("lost", Partial, true),
        ("missing-root", Partial, true),
        ("interrupted", Partial, true),
        ("complete", Complete, false),
        ("input-only", Complete, false),
        ("expired", Expired, false),
        ("deleted", Deleted, false),
    ] {
        assert_eq!(observed[id], expected, "{id}");
        assert_eq!(
            store
                .get_session(
                    &workspace,
                    &SessionId::parse(id).unwrap(),
                    ContentMode::None
                )
                .unwrap()
                .summary
                .content_completeness,
            expected,
            "{id}"
        );
        let catalog = store
            .observed_catalog(&reader, &catalog_query(id), now)
            .unwrap();
        assert_eq!(catalog.roots_partial, roots_partial, "{id}");
        assert_eq!(catalog.content_completeness, Some(expected), "{id}");
    }
    assert_eq!(observed["mixed"], Unknown);
    assert_eq!(observed["sibling-loss"], Partial);

    // An accepted request can get the expected response root after the Tier 1
    // terminal. The same evidence replay must preserve the resulting state.
    let late = ObservationTranscriptRootV2 {
        transcript_root: "pending-response".into(),
        request_id: LogicalRequestId::parse("pending").unwrap(),
        fork_id: "response".into(),
        direction: "response_delivered".into(),
        state: "finish".into(),
    };
    for _ in 0..2 {
        pool.put_observation_transcript_root(&workspace, &epoch, &late, None, now)
            .await
            .unwrap();
        let mut exact = query.clone();
        exact.session_id = Some("pending".into());
        let result = store.observed_sessions(&reader, &exact, now).unwrap();
        assert_eq!(result.sessions[0].content_completeness, Complete);
    }
}

fn catalog_query(request_id: &str) -> ObservationCatalogQueryV2 {
    ObservationCatalogQueryV2 {
        request_id: LogicalRequestId::parse(request_id).unwrap(),
        limit: 1,
        cursor: None,
        include_input_selection: false,
        include_semantic_metadata: false,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an exclusive owned native PostgreSQL fixture"]
async fn management_capture_status_follows_cutoff_and_original_deadlines_before_cleanup() {
    use ContentCompleteness::*;

    let (fixture, pool, workspace, epoch) = setup().await;
    let now = now_ms();
    let shorten = now - DAY / 4;
    let extend = now - DAY / 8;
    fixture.operator_sql(&format!(
        include_str!("support/observation_capture_expiry.sql"),
        workspace = workspace,
        epoch = epoch,
        old = shorten - DAY,
        original_start = now - DAY,
        recent = now - DAY / 2,
        shorten = shorten,
        deadline = now,
    ));
    let authority = Arc::new(DigestAuthority::new([61; 32]));
    let store =
        PgObservationStore::from_pool(pool.clone(), epoch.clone(), authority.clone()).unwrap();
    for (request, deadline) in [
        ("cutoff", now + 5 * DAY),
        ("content-deadline", now),
        ("live-sibling", now + DAY / 2),
    ] {
        let request_id = LogicalRequestId::parse(request).unwrap();
        pool.put_observation_text(
            &workspace,
            &epoch,
            &request_id,
            "body",
            "message",
            ConversationContentDirectionV2::RequestInput,
            request,
            deadline,
            &authority,
        )
        .await
        .unwrap();
        pool.put_observation_catalog_entry(
            &workspace,
            &epoch,
            &ObservationCatalogEntryV2 {
                request_id,
                content_id: "body".into(),
                message_occurrence_id: "message".into(),
                message_ordinal: 0,
                part_ordinal: 0,
                role: "user".into(),
                kind: "text".into(),
                direction: "request_input".into(),
                fork_id: "input".into(),
                media_type: "text/plain".into(),
                byte_count: request.len() as u64,
                state: "complete".into(),
                downstream_delivery: None,
                attempt_id: None,
                capture: None,
            },
        )
        .await
        .unwrap();
    }

    let reader = ObservationReaderContext::local_user(
        workspace.clone(),
        "capture-expiry-owner".into(),
        1,
        now + DAY,
        true,
        false,
    )
    .unwrap();
    let owner = ObservationPrincipalV1::local_user(workspace.clone());
    let catalog = |id, at, state, count| {
        let page = store
            .observed_catalog(&reader, &catalog_query(id), at)
            .unwrap();
        assert_eq!(page.content_completeness, Some(state), "{id}");
        assert_eq!(page.contents.len(), count, "{id}");
        page
    };
    catalog("cutoff", shorten, Complete, 1);
    assert!(
        store
            .set_capture_storage_policy(&reader, &owner, 0, 1_048_576, 1, shorten)
            .unwrap()
            .cleanup_pending
    );
    assert!(
        catalog("cutoff", shorten, Expired, 0)
            .transcript_roots
            .is_empty()
    );

    store
        .set_capture_storage_policy(&reader, &owner, 1, 1_048_576, 7, extend)
        .unwrap();
    catalog("cutoff", extend, Expired, 0);
    catalog("content-deadline", now - 1, Complete, 1);
    catalog("capture-deadline", now - 1, Complete, 0);
    catalog("content-deadline", now, Expired, 0);
    catalog("capture-deadline", now, Expired, 0);
    catalog("live-sibling", now, Complete, 1);
    catalog("old-disabled", now, NotCaptured, 0);
    catalog("old-missing", now, Unknown, 0);
    catalog("explicit-delete", now, Deleted, 0);
    let absent = store
        .observed_catalog(&reader, &catalog_query("absent"), now)
        .unwrap();
    assert_eq!(absent.content_completeness, None);

    let mut query = ObservationRequestQuery {
        from_ms: shorten - 2 * DAY,
        to_ms: now,
        session_id: Some("mixed-age".into()),
        request_id: None,
        limit: 10,
        cursor: None,
        agent_id: None,
        plan_id: None,
        native_model: None,
        outcome: None,
        only_model_switch: false,
    };
    let page = store.observed_sessions(&reader, &query, now).unwrap();
    assert_eq!(page.sessions[0].content_completeness, Partial);
    assert_eq!(page.sessions[0].request_count, 4);
    query.request_id = Some("live-sibling".into());
    let page = store.observed_sessions(&reader, &query, now).unwrap();
    assert_eq!(page.sessions[0].content_completeness, Complete);
    let session = SessionId::parse("mixed-age").unwrap();
    let detail = store
        .get_session(&workspace, &session, ContentMode::None)
        .unwrap();
    assert_eq!(detail.summary.content_completeness, Partial);
    assert_eq!(
        detail.summary.facts_completeness,
        FactsCompleteness::Complete
    );
    assert_eq!(detail.summary.request_count, 4);
    for (term, count) in [("cutoff", 0), ("live-sibling", 1)] {
        let list = store
            .list_sessions(
                &workspace,
                &SessionListQueryV1 {
                    query: Some(term.into()),
                    include_unlinked: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(list.sessions.len(), count, "{term}");
    }
    let fact_query = ObservationFactsQueryV2 {
        request_id: LogicalRequestId::parse("cutoff").unwrap(),
        include_routing_observations: false,
        include_failure_evidence: false,
        limit: 10,
        cursor: None,
    };
    let facts = store
        .observed_facts(&reader, &fact_query, now)
        .unwrap()
        .facts;
    assert_eq!(facts[0].input_tokens, Some(42));
    assert!(!facts[0].sensitive_fields_deleted);
    let db = pool.get().await.unwrap();
    let stored: String = db.query_one(
        "SELECT r.content_completeness FROM observation_query_request r
         JOIN observation_query_content c USING(workspace,control_epoch,request_id)
         WHERE r.workspace=$1 AND r.control_epoch=$2 AND r.request_id='cutoff' AND c.content_id='body'",
        &[&workspace.as_str(), &epoch],
    ).await.unwrap().get(0);
    assert_eq!(
        stored, "complete",
        "reads leave the stored status and body intact"
    );
    drop(db);

    let cleaned = store
        .cleanup_capture_storage(&reader, &owner, 2, now)
        .unwrap();
    assert!(!cleaned.cleanup_pending);
    catalog("capture-deadline", now, Expired, 0);
    let after = store.observed_facts(&reader, &fact_query, now).unwrap();
    assert_eq!(after.facts, facts);
    catalog("cutoff", now, Expired, 0);
    catalog("content-deadline", now, Expired, 0);
    catalog("explicit-delete", now, Deleted, 0);
    catalog("live-sibling", now, Complete, 1);
}
