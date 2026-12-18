//! Real PostgreSQL reads, erasure and replay fences. SQLite is an independent
//! oracle only; the production adapter has no local database/body root.
use hiroute_control_protocol::v1::{
    BundleVersion, ReportUsageBatchRequest, UsageRecord, UsageStream,
};
use hiroute_domain::*;
use hiroute_integrations::gateway::project_execution_payload;
use hiroute_management_storage::{PgConfig, PgPool, observation_query::PgObservationStore};
use hiroute_observation::{
    DigestAuthority, LocalObservationStore,
    writer::{IngestOutcome, ObservationCommitPort},
};
use serde_json::Value;
#[path = "support/observation_content.rs"]
mod observation_content;
#[path = "support/observation_failure_replay.rs"]
mod observation_failure_replay;
#[path = "support/observation_native.rs"]
mod observation_native;
#[path = "support/observation_policy_replay.rs"]
mod observation_policy_replay;
#[path = "support/observation_replay.rs"]
mod observation_replay;
use std::{collections::BTreeSet, sync::Arc};

#[derive(serde::Deserialize)]
struct Captured {
    epoch: String,
    sequence: u64,
    id: String,
    request: String,
    version: Version,
    schema: String,
    digest: Vec<u8>,
    body: Vec<u8>,
}
#[derive(serde::Deserialize)]
struct Version {
    workspace_id: String,
    control_epoch: String,
    bundle_revision: u64,
    bundle_sha256: Vec<u8>,
}
fn records(epoch: &str) -> Vec<UsageRecord> {
    let input: Vec<Captured> = serde_json::from_slice(
        &std::fs::read(std::env::var("HIROUTE_WAL_CAPTURE").unwrap()).unwrap(),
    )
    .unwrap();
    input
        .into_iter()
        .map(|r| {
            assert!(!r.version.control_epoch.is_empty());
            UsageRecord {
                producer_epoch: r.epoch,
                sequence: r.sequence,
                event_id: r.id,
                request_id: r.request,
                stream: UsageStream::ExecutionFact as i32,
                bundle_version: Some(BundleVersion {
                    workspace_id: r.version.workspace_id,
                    control_epoch: epoch.into(),
                    bundle_revision: r.version.bundle_revision,
                    bundle_sha256: r.version.bundle_sha256,
                }),
                envelope_schema: r.schema,
                envelope_sha256: r.digest,
                envelope: r.body,
            }
        })
        .collect()
}
async fn fixture() -> (PgPool, PgConfig) {
    let m: Value = serde_json::from_slice(
        &std::fs::read(std::env::var("HIROUTE_PG_FIXTURE_MANIFEST").unwrap()).unwrap(),
    )
    .unwrap();
    let config = |role: &str| {
        serde_json::from_slice::<PgConfig>(
            &std::fs::read(m["configs"][role].as_str().unwrap()).unwrap(),
        )
        .unwrap()
    };
    let migration = PgPool::open(config("migrate")).await.unwrap();
    migration.bootstrap("hiroute_runtime").await.unwrap();
    migration.install_tier1_schema().await.unwrap();
    migration.install_observation_query_schema().await.unwrap();
    let c = config("runtime");
    (PgPool::open(c.clone()).await.unwrap(), c)
}
fn batch(epoch: &str, records: Vec<UsageRecord>) -> ReportUsageBatchRequest {
    ReportUsageBatchRequest {
        instance: None,
        control_epoch: epoch.into(),
        batch_id: "query-case".into(),
        records,
    }
}
fn reader(now: i64, content: bool) -> ObservationReaderContext {
    ObservationReaderContext::local_user(
        WorkspaceId::default(),
        "management-user".into(),
        1,
        now + 1_000_000,
        content,
        content,
    )
    .unwrap()
}
fn query(now: i64) -> ObservationRequestQuery {
    ObservationRequestQuery {
        from_ms: 0,
        to_ms: now + 1,
        session_id: None,
        request_id: None,
        limit: 200,
        cursor: None,
        agent_id: None,
        plan_id: None,
        native_model: None,
        outcome: None,
        only_model_switch: false,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires isolated PG16.16 and the retained Gateway WAL input"]
async fn pg_read_scope_pagination_content_and_retired_replay() {
    let epoch = format!(
        "t95-read-retention-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let epoch = epoch.as_str();
    let (pg, config) = fixture().await;
    let records = records(epoch);
    let now = records
        .iter()
        .map(|r| {
            project_execution_payload(&r.envelope)
                .unwrap()
                .occurred_at_ms()
                .unwrap()
        })
        .max()
        .unwrap()
        + 1;
    let authority = Arc::new(DigestAuthority::new([31; 32]));
    let store = PgObservationStore::open(config.clone(), epoch.into(), authority.clone()).unwrap();
    let oracle_dir = tempfile::tempdir().unwrap();
    let local =
        LocalObservationStore::open(oracle_dir.path(), DigestAuthority::new([31; 32])).unwrap();
    let committed = pg
        .commit_tier1_batch("personal/default", epoch, &batch(epoch, records.clone()))
        .await
        .unwrap();
    let visible = records
        .iter()
        .filter(|row| {
            committed.committed.iter().any(|w| {
                w.producer_epoch == row.producer_epoch
                    && w.stream == row.stream
                    && row.sequence <= w.through_sequence
            })
        })
        .collect::<Vec<_>>();
    assert_eq!(
        visible.len(),
        48,
        "do not fabricate the missing sequence 33"
    );
    for row in visible {
        let fact = project_execution_payload(&row.envelope).unwrap();
        let outcome = local.ingest_fact(&fact, &[]).unwrap();
        assert!(
            matches!(outcome, IngestOutcome::Ack(_)),
            "request={} sequence={} outcome={outcome:?}",
            row.request_id,
            row.sequence
        );
    }
    local.settle_pending_valuations(200).unwrap();
    let r = reader(now, true);
    let q = query(now);
    let actual = store.list_observed_requests(&r, &q, now).unwrap();
    let expected = local.list_observed_requests(&r, &q, now).unwrap();
    assert_eq!(actual, expected);
    for session in actual
        .requests
        .iter()
        .map(|r| r.session_id.clone())
        .collect::<BTreeSet<_>>()
    {
        let timeline = RoutingTimelineQueryV1 {
            session_id: session,
            after_watermark: None,
            limit: 200,
            include_presentation: true,
            include_decision_failure: true,
        };
        let pg_view = store.observed_routing_timeline(&r, &timeline, now).unwrap();
        let local_view = local.observed_routing_timeline(&r, &timeline, now).unwrap();
        assert_eq!(
            serde_json::to_value(pg_view.turns).unwrap(),
            serde_json::to_value(local_view.turns).unwrap()
        );
    }
    let mut page_query = q.clone();
    page_query.limit = 1;
    let first = store.list_observed_requests(&r, &page_query, now).unwrap();
    assert_eq!(first.requests.len(), 1);
    let saved = first.next_cursor.clone().unwrap();
    page_query.cursor = Some(saved.clone());
    let second = store.list_observed_requests(&r, &page_query, now).unwrap();
    assert_ne!(first.requests[0].request_id, second.requests[0].request_id);
    let mut forged: Value = serde_json::from_str(&saved).unwrap();
    forged[0] = Value::String("forged".into());
    page_query.cursor = Some(serde_json::to_string(&forged).unwrap());
    assert_eq!(
        store
            .list_observed_requests(&r, &page_query, now)
            .unwrap_err(),
        ObservationQueryError::StalePreview
    );
    let denied = ObservationReaderContext::run_scoped(
        WorkspaceId::default(),
        "worker".into(),
        1,
        now + 10000,
        BTreeSet::from(["unrelated-run".into()]),
        true,
        true,
    )
    .unwrap();
    assert!(
        store
            .list_observed_requests(&denied, &q, now)
            .unwrap()
            .requests
            .is_empty()
    );
    let request = LogicalRequestId::parse(actual.requests[0].request_id.clone()).unwrap();
    assert_eq!(
        store
            .observed_valuation(&denied, &request, now)
            .unwrap_err(),
        ObservationQueryError::Unauthorized
    );
    let text = format!(
        "{}NeEdLe 甲İ乙 {} needle private-tail",
        "x".repeat(64 * 1024 - 3),
        "界".repeat(50_000)
    );
    pg.put_observation_text(
        &WorkspaceId::default(),
        epoch,
        &request,
        "content-example",
        "message-example",
        ConversationContentDirectionV2::RequestInput,
        &text,
        now + 10000,
        &authority,
    )
    .await
    .unwrap();
    let fact = project_execution_payload(
        &records
            .iter()
            .find(|row| row.request_id == request.as_str())
            .unwrap()
            .envelope,
    )
    .unwrap();
    let transcript = observation_content::ingest_local(&local, &authority, &fact, &text, now);
    let catalog_entry = ObservationCatalogEntryV2 {
        request_id: request.clone(),
        content_id: "content-example".into(),
        message_occurrence_id: "message-example".into(),
        message_ordinal: 0,
        part_ordinal: 0,
        role: "user".into(),
        kind: "text".into(),
        direction: "request_input".into(),
        fork_id: "fork-request".into(),
        media_type: "text/plain".into(),
        byte_count: text.len() as u64,
        state: "complete".into(),
        downstream_delivery: None,
        attempt_id: None,
        capture: None,
    };
    pg.put_observation_catalog_entry(&WorkspaceId::default(), epoch, &catalog_entry)
        .await
        .unwrap();
    pg.put_observation_transcript_root(
        &WorkspaceId::default(),
        epoch,
        &ObservationTranscriptRootV2 {
            transcript_root: transcript.clone(),
            request_id: request.clone(),
            fork_id: "fork-request".into(),
            direction: "request_input".into(),
            state: "finish".into(),
        },
        None,
        now,
    )
    .await
    .unwrap();
    let catalog_query = ObservationCatalogQueryV2 {
        request_id: request.clone(),
        limit: 1,
        cursor: None,
        include_input_selection: true,
        include_semantic_metadata: true,
    };
    let pg_catalog = store.observed_catalog(&r, &catalog_query, now).unwrap();
    let local_catalog = local.observed_catalog(&r, &catalog_query, now).unwrap();
    assert_eq!(pg_catalog.contents, local_catalog.contents);
    assert_eq!(pg_catalog.input_selection, local_catalog.input_selection);
    assert_eq!(pg_catalog.transcript_roots, local_catalog.transcript_roots);
    assert!(
        !pg_catalog.roots_partial,
        "missing response evidence and an unavailable input anchor are not proven transcript loss"
    );
    assert!(pg_catalog.input_anchor.is_none());
    let ancestry_query = ObservationAncestryQueryV2 {
        request_id: request.clone(),
        transcript_root: transcript,
    };
    assert_eq!(
        store.observed_ancestry(&r, &ancestry_query, now).unwrap(),
        local.observed_ancestry(&r, &ancestry_query, now).unwrap()
    );
    let mut search = ObservationSearchQueryV2 {
        agent_id: None,
        plan_id: None,
        native_model: None,
        outcome: None,
        only_model_switch: false,
        from_ms: 0,
        to_ms: now + 1,
        session_id: None,
        keyword: "needle".into(),
        limit: 1,
        cursor: None,
    };
    // An unpublished old body gets a new directory identity when catalog
    // publication completes, so it cannot enter an already-started snapshot.
    pg.put_observation_text(
        &WorkspaceId::default(),
        epoch,
        &request,
        "content-later",
        "message-later",
        ConversationContentDirectionV2::RequestInput,
        "needle",
        now + 10000,
        &authority,
    )
    .await
    .unwrap();
    let mut publish_later = true;
    let mut pg_offsets = Vec::new();
    let mut stale_search = None;
    for _ in 0..10 {
        let page = store.search_observed_text(&r, &search, now).unwrap();
        pg_offsets.extend(page.hits.iter().map(|h| h.original_text_offset));
        search.cursor = page.next_cursor;
        if publish_later {
            let mut later_entry = catalog_entry.clone();
            later_entry.content_id = "content-later".into();
            later_entry.message_occurrence_id = "message-later".into();
            later_entry.message_ordinal = 1;
            later_entry.byte_count = 6;
            pg.put_observation_catalog_entry(&WorkspaceId::default(), epoch, &later_entry)
                .await
                .unwrap();
            publish_later = false;
        }
        if stale_search.is_none() {
            stale_search = search.cursor.clone();
        }
        if search.cursor.is_none() {
            break;
        }
    }
    let mut local_offsets = Vec::new();
    search.cursor = None;
    for _ in 0..10 {
        let page = local.search_observed_text(&r, &search, now).unwrap();
        local_offsets.extend(page.hits.iter().map(|h| h.original_text_offset));
        search.cursor = page.next_cursor;
        if search.cursor.is_none() {
            break;
        }
    }
    assert_eq!(pg_offsets, local_offsets);
    assert_eq!(pg_offsets.len(), 2);
    search.cursor = None;
    search.keyword = "乙".into();
    assert_eq!(
        store.search_observed_text(&r, &search, now).unwrap().hits,
        local.search_observed_text(&r, &search, now).unwrap().hits
    );
    search.keyword = "needle".into();
    assert_eq!(
        store
            .search_observed_sessions(&r, &search, now)
            .unwrap()
            .hits,
        local
            .search_observed_sessions(&r, &search, now)
            .unwrap()
            .hits
    );
    let cq = ObservationContentQueryV2 {
        anchor_offset: None,
        request_id: request.clone(),
        content_id: "content-example".into(),
        cursor: None,
    };
    let page = store.observed_content_page(&r, &cq, now).unwrap();
    assert_eq!(page.chunks.len(), 2);
    assert!(page.chunks.iter().all(|c| c.text.len() <= 64 * 1024));
    let mut next = cq.clone();
    next.cursor = page.next_cursor.clone();
    assert!(next.cursor.is_some());
    let tail = store.observed_content_page(&r, &next, now).unwrap();
    let combined = page
        .chunks
        .iter()
        .chain(&tail.chunks)
        .map(|c| c.text.as_str())
        .collect::<String>();
    assert_eq!(combined, text);
    assert_eq!(
        store
            .observed_content_page(&reader(now, false), &cq, now)
            .unwrap_err(),
        ObservationQueryError::Unauthorized
    );
    let spec = SessionDeletionSpecV1 {
        workspace_id: WorkspaceId::default(),
        session_id: SessionId::parse(actual.requests[0].session_id.clone()).unwrap(),
        data_class: DeletionDataClass::ContentOnly,
        delete_rollups: false,
    };
    let principal = ObservationPrincipalV1::local_user(WorkspaceId::default());
    let preview = store
        .preview_session_deletion_v2(&principal, &spec, now)
        .unwrap();
    let before = store.observed_valuation(&r, &request, now).unwrap();
    let deleted = store
        .apply_session_deletion_v2(&principal, &preview, &preview.change_digest, now)
        .unwrap();
    assert_eq!(
        store
            .apply_session_deletion_v2(&principal, &preview, &preview.change_digest, now)
            .unwrap(),
        deleted
    );
    assert_eq!(
        store.observed_content_page(&r, &cq, now).unwrap_err(),
        ObservationQueryError::NotFound
    );
    assert_eq!(store.observed_valuation(&r, &request, now).unwrap(), before);
    pg.commit_tier1_batch("personal/default", epoch, &batch(epoch, records.clone()))
        .await
        .unwrap();
    assert_eq!(
        store.observed_content_page(&r, &cq, now).unwrap_err(),
        ObservationQueryError::NotFound
    );
    search.cursor = stale_search;
    assert_eq!(
        store.search_observed_text(&r, &search, now).unwrap_err(),
        ObservationQueryError::StalePreview
    );
    assert!(
        store
            .observed_catalog(&r, &catalog_query, now)
            .unwrap()
            .contents
            .is_empty()
    );
    let original = records
        .iter()
        .find(|row| row.request_id == request.as_str())
        .unwrap();
    let mut bad = original.clone();
    bad.bundle_version.as_mut().unwrap().bundle_revision += 1;
    assert!(matches!(
        pg.commit_tier1_batch("personal/default", epoch, &batch(epoch, vec![bad]))
            .await,
        Err(hiroute_management_storage::tier1::ReportError::DataLoss)
    ));
    let db = pg.get().await.unwrap();
    let bytes:i64=db.query_one("SELECT COALESCE(sum(octet_length(e.record)),0)::bigint FROM tier1_event e JOIN tier1_stream s ON s.id=e.stream_id WHERE s.workspace=$1 AND s.control_epoch=$2 AND e.request_id=$3",&[&"personal/default",&epoch,&request.as_str()]).await.unwrap().get(0);
    assert_eq!(bytes, 0);
    drop(store);
    let reopened = PgObservationStore::open(config, epoch.into(), authority).unwrap();
    assert_eq!(
        reopened
            .apply_session_deletion_v2(&principal, &preview, &preview.change_digest, now)
            .unwrap(),
        deleted
    );
    assert_eq!(
        reopened.observed_valuation(&r, &request, now).unwrap(),
        before
    );
    assert_eq!(
        reopened.observed_content_page(&r, &cq, now).unwrap_err(),
        ObservationQueryError::NotFound
    );
    // A reviewed time barrier blocks late unseen old requests while allowing
    // fresh execution in the same physical session after the cutoff.
    let late_old =
        observation_replay::new_request(&records, request.as_str(), "late-before-delete", now - 1);
    pg.commit_tier1_batch(WorkspaceId::DEFAULT, epoch, &batch(epoch, late_old))
        .await
        .unwrap();
    let fresh =
        observation_replay::new_request(&records, request.as_str(), "fresh-after-delete", now + 1);
    let fresh_now = fresh
        .iter()
        .map(|r| {
            project_execution_payload(&r.envelope)
                .unwrap()
                .occurred_at_ms()
                .unwrap()
        })
        .max()
        .unwrap()
        + 1;
    pg.commit_tier1_batch(WorkspaceId::DEFAULT, epoch, &batch(epoch, fresh))
        .await
        .unwrap();
    let current = reopened
        .list_observed_requests(&r, &query(fresh_now), fresh_now)
        .unwrap();
    assert!(
        current
            .requests
            .iter()
            .any(|r| r.request_id == "fresh-after-delete")
    );
    assert!(
        !current
            .requests
            .iter()
            .any(|r| r.request_id == "late-before-delete")
    );
    let facts = ObservationFactsQueryV2 {
        include_routing_observations: false,
        include_failure_evidence: false,
        request_id: request,
        limit: 200,
        cursor: None,
    };
    assert!(
        reopened
            .observed_facts(&r, &facts, now)
            .unwrap()
            .facts
            .iter()
            .all(|f| f.sensitive_fields_deleted)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires isolated PG16.16 and the retained Gateway WAL input"]
async fn pg_retention_archives_values_and_delete_rollups_removes_them() {
    let epoch = format!(
        "t95-expiry-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let (pg, config) = fixture().await;
    let records = records(&epoch);
    let now = records
        .iter()
        .map(|r| {
            project_execution_payload(&r.envelope)
                .unwrap()
                .occurred_at_ms()
                .unwrap()
        })
        .max()
        .unwrap()
        + 1;
    pg.commit_tier1_batch(
        WorkspaceId::DEFAULT,
        &epoch,
        &batch(&epoch, records.clone()),
    )
    .await
    .unwrap();
    let authority = Arc::new(DigestAuthority::new([62; 32]));
    let store = PgObservationStore::open(config.clone(), epoch.clone(), authority.clone()).unwrap();
    let reader = reader(now, true);
    let principal = ObservationPrincipalV1::local_user(WorkspaceId::default());
    let requests = store
        .list_observed_requests(&reader, &query(now), now)
        .unwrap()
        .requests;
    assert_eq!(requests.len(), 3);
    let day = 86_400_000;
    let value_query = ObservationValueQueryV2 {
        from_ms: 0,
        to_ms: (now / day + 1) * day,
        session_id: None,
        plan_id: None,
        currency: None,
    };
    let before = store
        .observed_value_totals(&reader, &value_query, now)
        .unwrap();
    let late = now + hiroute_observation::managed_text::RETENTION_MS + 1;
    let later = ObservationReaderContext::local_user(
        WorkspaceId::default(),
        "after-retention".into(),
        1,
        late + 100000,
        true,
        true,
    )
    .unwrap();
    assert_eq!(store.run_retention(&principal, late).unwrap(), 3);
    assert!(
        store
            .list_observed_requests(&later, &query(late), late)
            .unwrap()
            .requests
            .is_empty()
    );
    let after = store
        .observed_value_totals(&later, &value_query, late)
        .unwrap();
    assert_eq!(after.amounts, before.amounts);
    assert_eq!(after.usage, before.usage);
    assert_eq!(after.input_cache_hit, before.input_cache_hit);
    pg.commit_tier1_batch(
        WorkspaceId::DEFAULT,
        &epoch,
        &batch(&epoch, records.clone()),
    )
    .await
    .unwrap();
    assert!(
        store
            .list_observed_requests(&later, &query(late), late)
            .unwrap()
            .requests
            .is_empty()
    );
    // Rollups remain removable after their final retained request is gone.
    for session in requests
        .iter()
        .map(|r| r.session_id.clone())
        .collect::<BTreeSet<_>>()
    {
        let spec = SessionDeletionSpecV1 {
            workspace_id: WorkspaceId::default(),
            session_id: SessionId::parse(session).unwrap(),
            data_class: DeletionDataClass::FactsAndContent,
            delete_rollups: true,
        };
        let preview = store
            .preview_session_deletion_v2(&principal, &spec, late)
            .unwrap();
        store
            .apply_session_deletion_v2(&principal, &preview, &preview.change_digest, late)
            .unwrap();
    }
    assert!(
        store
            .observed_value_totals(&later, &value_query, late)
            .unwrap()
            .amounts
            .is_empty()
    );
    drop(store);
    let reopened = PgObservationStore::open(config, epoch, authority).unwrap();
    assert!(
        reopened
            .observed_value_totals(&later, &value_query, late)
            .unwrap()
            .amounts
            .is_empty()
    );
}
