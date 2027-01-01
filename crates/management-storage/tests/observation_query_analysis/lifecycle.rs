//! Lease boundaries and evidence invalidation through the public query port.
use super::{
    Trace,
    fixture::{Backend, Fixture, TEXT},
};
use hiroute_control_protocol::v1::{ReportUsageBatchRequest, UsageRecord, UsageStream};
use hiroute_domain::*;
use sha2::{Digest, Sha256};

const LEASE_MS: i64 = 3_600_000;

fn count(page: &ObservationAnalysisPageV1) -> u64 {
    page.conversations.iter().map(|c| c.request_count).sum()
}

fn conversations(f: &Fixture, range: &AnalysisTimeRangeV1, now: i64) -> ObservationAnalysisPageV1 {
    let q = ObservationAnalysisQueryV1::new(AnalysisViewV1::Conversations);
    let page = f
        .port()
        .observation_analysis(&f.reader, &q, Some(range), None, now)
        .unwrap();
    assert!(
        matches!(
            page.status,
            AnalysisStatusV1::Ready | AnalysisStatusV1::Partial
        ),
        "{page:?}"
    );
    assert!(page.next_cursor.is_none());
    page
}

fn stale_all_views(f: &Fixture, scope: &str, now: i64) {
    for view in [
        AnalysisViewV1::Conversations,
        AnalysisViewV1::Conversation,
        AnalysisViewV1::Routing,
        AnalysisViewV1::Switches,
        AnalysisViewV1::CostRanking,
        AnalysisViewV1::SavingsSummary,
    ] {
        let mut q = ObservationAnalysisQueryV1::new(view);
        q.analysis_scope = Some(scope.into());
        assert_eq!(
            f.port()
                .observation_analysis(&f.reader, &q, None, None, now)
                .unwrap_err(),
            ObservationQueryError::StalePreview,
            "{view:?}"
        );
    }
}

fn expire(f: &Fixture, now: i64) -> u64 {
    match &f.backend {
        Backend::Local(store) => {
            let expired = store.expire_request_details(now, 200).unwrap();
            store.reconcile_analysis_batch(now).unwrap();
            expired as u64
        }
        Backend::Pg { store, .. } => store
            .run_retention(
                &ObservationPrincipalV1::local_user(WorkspaceId::default()),
                now,
            )
            .unwrap(),
        Backend::Closed => unreachable!("fixture is reopening"),
    }
}

pub(super) fn run_lease(f: &mut Fixture, trace: &mut Trace) {
    let first_at = f.requests.iter().map(|r| r.started_at_ms).min().unwrap();
    let now = first_at + hiroute_observation::managed_text::RETENTION_MS - LEASE_MS - 1;
    assert!(now > f.now);
    let mut range = f.range.clone();
    range.requested_from_ms = 0;
    range.effective_from_ms = 0;
    let first = conversations(f, &range, now);
    assert_eq!(count(&first), f.requests.len() as u64);
    assert_eq!(first.time.as_ref().unwrap().effective_from_ms, first_at);
    assert!(first.time.as_ref().unwrap().clipped_for_retention);
    assert_eq!(first.status, AnalysisStatusV1::Partial);
    assert!(
        first
            .gaps
            .iter()
            .any(|gap| gap == "retention_prefix_clipped")
    );
    assert_eq!(first.expires_at_ms, Some(now + LEASE_MS));
    trace.page("retention_boundary_inclusive", &first);

    let second = conversations(f, &range, now + 1);
    let expected = f
        .requests
        .iter()
        .filter(|r| r.started_at_ms > first_at)
        .count() as u64;
    assert!(expected < f.requests.len() as u64);
    assert_eq!(count(&second), expected);
    assert_eq!(
        second.time.as_ref().unwrap().effective_from_ms,
        first_at + 1
    );
    trace.page("retention_boundary_exclusive", &second);

    let mut q = ObservationAnalysisQueryV1::new(AnalysisViewV1::Conversations);
    q.analysis_scope = first.analysis_scope.clone();
    let last = f
        .port()
        .observation_analysis(&f.reader, &q, None, None, now + LEASE_MS - 1)
        .unwrap();
    assert_eq!(last.expires_at_ms, first.expires_at_ms);
    assert_eq!(last.analysis_scope, first.analysis_scope);
    assert_eq!(count(&last), count(&first));
    trace.page("lease_last_millisecond", &last);
    f.reopen();
    let reopened = f
        .port()
        .observation_analysis(&f.reader, &q, None, None, now + LEASE_MS - 1)
        .unwrap();
    assert_eq!(reopened.expires_at_ms, first.expires_at_ms);
    assert_eq!(count(&reopened), count(&first));
    trace.page("lease_reopened_without_renewal", &reopened);
    let expiry = now + LEASE_MS;
    stale_all_views(f, first.analysis_scope.as_deref().unwrap(), expiry);
    assert_eq!(
        expire(f, expiry),
        0,
        "first request still has one millisecond of retention"
    );
    q.analysis_scope = second.analysis_scope.clone();
    let surviving = f
        .port()
        .observation_analysis(&f.reader, &q, None, None, expiry)
        .unwrap();
    assert_eq!(count(&surviving), expected);
    assert_eq!(surviving.expires_at_ms, Some(expiry + 1));
    trace.page("younger_lease_survives_cleanup", &surviving);
    assert_eq!(expire(f, expiry + 1), 1, "first request reaches seven days");
    stale_all_views(f, second.analysis_scope.as_deref().unwrap(), expiry + 1);
}

fn native_event(f: &Fixture, sessions: Vec<String>, sequence: u64) -> NativeContinuationEvidenceV1 {
    let current = sessions.last().unwrap().clone();
    let request = f.requests.iter().find(|r| r.session_id == current).unwrap();
    NativeContinuationEvidenceV1 {
        schema_version: NATIVE_CONTINUATION_SCHEMA_V1.into(),
        workspace_id: WorkspaceId::DEFAULT.into(),
        request_id: request.request_id.clone(),
        current_session_id: current,
        ids: sessions,
        complete: true,
        proof_observation: Some(NativeProofObservationV1 {
            observer_id: "sixviews-native-observer".into(),
            sequence,
            observed_at_ms: f.now + sequence as i64,
            age_ms: 0,
        }),
        current_state: None,
        invalid_edges: None,
        ingress_at_ms: f.now + sequence as i64,
        producer_id: "sixviews-native-producer".into(),
        producer_epoch: "sixviews-native-epoch".into(),
        stream_id: "sixviews-native-stream".into(),
        sequence,
        event_id: format!("sixviews-native-{sequence}"),
    }
}

async fn ingest_native(f: &Fixture, event: &NativeContinuationEvidenceV1) {
    match &f.backend {
        Backend::Local(store) => store.ingest_native_continuation(event).unwrap(),
        Backend::Closed => unreachable!("fixture is reopening"),
        Backend::Pg { pool, epoch, .. } => {
            let envelope = serde_json::to_vec(event).unwrap();
            let mut version = f.records[0].bundle_version.clone().unwrap();
            version.control_epoch = epoch.clone();
            let record = UsageRecord {
                producer_epoch: event.producer_epoch.clone(),
                sequence: event.sequence,
                event_id: event.event_id.clone(),
                request_id: event.request_id.clone(),
                stream: UsageStream::NativeContinuation as i32,
                bundle_version: Some(version),
                envelope_schema: NATIVE_CONTINUATION_SCHEMA_V1.into(),
                envelope_sha256: Sha256::digest(&envelope).to_vec(),
                envelope,
            };
            let ack = pool
                .commit_direct_tier1_batch(
                    WorkspaceId::DEFAULT,
                    epoch,
                    &ReportUsageBatchRequest {
                        instance: None,
                        control_epoch: epoch.clone(),
                        batch_id: hiroute_management_storage::tier1::content_addressed_batch_id(
                            WorkspaceId::DEFAULT,
                            epoch,
                            std::slice::from_ref(&record),
                        ),
                        records: vec![record],
                    },
                )
                .await
                .unwrap();
            assert!(
                ack.committed
                    .iter()
                    .any(|w| w.producer_epoch == event.producer_epoch
                        && w.stream == UsageStream::NativeContinuation as i32
                        && w.through_sequence >= event.sequence)
            );
        }
    }
}

pub(super) async fn run(f: &mut Fixture, trace: &mut Trace) {
    let mut requests = f.requests.iter().collect::<Vec<_>>();
    requests.sort_by_key(|r| (r.started_at_ms, r.request_id.as_str()));
    let sessions = requests
        .iter()
        .map(|r| r.session_id.clone())
        .collect::<Vec<_>>();
    assert_eq!(
        sessions.len(),
        3,
        "retain the three original physical sessions"
    );
    assert_eq!(
        sessions
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        3
    );
    let proof = native_event(f, sessions[1..].to_vec(), 1);
    ingest_native(f, &proof).await;
    let mut now = proof.ingress_at_ms;
    let pinned = conversations(f, &f.range, now);
    let joined = pinned
        .conversations
        .iter()
        .find(|c| c.analysis_session_id == sessions[1])
        .unwrap();
    assert_eq!(joined.member_count, 2);
    assert_eq!(joined.request_count, 2);
    assert_eq!(joined.members.len(), 2);
    assert!(
        joined.members.iter().any(|m| m.session_id == sessions[2]
            && m.predecessor_session_id.as_ref() == Some(&sessions[1]))
    );
    assert!(!joined.lineage_partial);
    assert_eq!(pinned.conversations.len(), 2);
    trace.page("native_admitted", &pinned);

    let mut switches = ObservationAnalysisQueryV1::new(AnalysisViewV1::Switches);
    switches.limit = 200;
    switches.analysis_scope = pinned.analysis_scope.clone();
    let switched = f
        .port()
        .observation_analysis(&f.reader, &switches, None, None, now)
        .unwrap();
    assert!(matches!(
        switched.status,
        AnalysisStatusV1::Ready | AnalysisStatusV1::Partial
    ));
    let boundary = switched
        .transitions
        .iter()
        .find(|t| t.kind == AnalysisTransitionKindV1::ContinuationBoundary)
        .expect("admitted native edge is a switch boundary");
    assert_eq!(boundary.session_id, sessions[2]);
    assert_eq!(boundary.previous_session_id.as_ref(), Some(&sessions[1]));
    assert_eq!(boundary.request_id, requests[2].request_id);
    assert_eq!(
        boundary.previous_request_id.as_ref(),
        Some(&requests[1].request_id)
    );
    assert_eq!(
        switched.transition_counts.get("continuation_boundary"),
        Some(&1)
    );
    trace.page("native_switch_boundary", &switched);

    // Only the latest physical member contains the seeded body. Keyword
    // selection must retain both physical members of its native conversation.
    assert_eq!(requests[2].request_id, f.requests[0].request_id);
    let mut keyword = ObservationAnalysisQueryV1::new(AnalysisViewV1::Conversations);
    keyword.query = Some("NeEdLe".into());
    let selected = f
        .port()
        .observation_analysis(&f.reader, &keyword, Some(&f.range), None, now)
        .unwrap();
    assert_eq!(selected.status, AnalysisStatusV1::Ready);
    assert_eq!(selected.conversations.len(), 1);
    assert_eq!(selected.conversations[0].analysis_session_id, sessions[1]);
    assert_eq!(selected.conversations[0].member_count, 2);
    assert_eq!(selected.conversations[0].request_count, 2);
    trace.page("native_keyword_whole_group", &selected);
    let mut detail = ObservationAnalysisQueryV1::new(AnalysisViewV1::Conversation);
    detail.analysis_scope = selected.analysis_scope.clone();
    detail.session_id = Some(sessions[1].clone());
    let drilled = f
        .port()
        .observation_analysis(&f.reader, &detail, None, None, now)
        .unwrap();
    assert_eq!(drilled.requests.len(), 2);
    assert_eq!(
        drilled.requests[0].request.request_id,
        requests[1].request_id
    );
    assert_eq!(
        drilled.requests[1].request.request_id,
        requests[2].request_id
    );
    assert!(drilled.requests[0].content.is_empty());
    assert_eq!(drilled.requests[1].content.len(), 1);
    assert_eq!(drilled.requests[1].content[0].text.as_deref(), Some(TEXT));
    assert_eq!(drilled.analysis_scope, selected.analysis_scope);
    trace.page("native_keyword_group_drilldown", &drilled);
    drop(requests);

    let mut paginated = ObservationAnalysisQueryV1::new(AnalysisViewV1::Conversations);
    paginated.analysis_scope = pinned.analysis_scope.clone();
    paginated.limit = 1;
    let probe = f
        .port()
        .observation_analysis(&f.reader, &paginated, None, None, now)
        .unwrap();
    assert_eq!(probe.conversations.len(), 1);
    paginated.cursor = Some(
        probe
            .next_cursor
            .expect("two native groups need a second page"),
    );

    let mut revoked = native_event(f, vec![sessions[2].clone()], 2);
    revoked.complete = false;
    revoked.invalid_edges = Some(NativeInvalidEdgesV1 {
        edges: vec![[sessions[1].clone(), sessions[2].clone()]],
        observation: revoked.proof_observation.clone().unwrap(),
    });
    ingest_native(f, &revoked).await;
    now = revoked.ingress_at_ms;
    f.now = now;
    stale_all_views(f, pinned.analysis_scope.as_deref().unwrap(), now);
    stale_all_views(f, selected.analysis_scope.as_deref().unwrap(), now);
    assert_eq!(
        f.port()
            .observation_analysis(&f.reader, &paginated, None, None, now)
            .unwrap_err(),
        ObservationQueryError::StalePreview
    );
    f.reopen();
    stale_all_views(f, pinned.analysis_scope.as_deref().unwrap(), now);
    stale_all_views(f, selected.analysis_scope.as_deref().unwrap(), now);

    // Replaying the older proof cannot revive its withdrawn scope or edge.
    ingest_native(f, &proof).await;
    stale_all_views(f, pinned.analysis_scope.as_deref().unwrap(), now);
    let after = f
        .port()
        .observation_analysis(
            &f.reader,
            &ObservationAnalysisQueryV1::new(AnalysisViewV1::Conversations),
            Some(&f.range),
            None,
            now,
        )
        .unwrap();
    assert_eq!(after.conversations.len(), 3);
    assert_eq!(count(&after), 3);
    assert!(after.conversations.iter().all(|c| c.member_count == 1));
    trace.page("native_withdrawn_fresh_scope", &after);

    paginated.cursor = None;
    paginated.analysis_scope = after.analysis_scope.clone();
    let probe = f
        .port()
        .observation_analysis(&f.reader, &paginated, None, None, now)
        .unwrap();
    paginated.cursor = Some(
        probe
            .next_cursor
            .expect("three physical groups need another page"),
    );

    let principal = ObservationPrincipalV1::local_user(WorkspaceId::default());
    let spec = SessionDeletionSpecV1 {
        workspace_id: WorkspaceId::default(),
        session_id: SessionId::parse(sessions[0].clone()).unwrap(),
        data_class: DeletionDataClass::FactsAndContent,
        delete_rollups: true,
    };
    let preview = f
        .port()
        .preview_session_deletion_v2(&principal, &spec, now)
        .unwrap();
    f.port()
        .apply_session_deletion_v2(&principal, &preview, &preview.change_digest, now)
        .unwrap();
    stale_all_views(f, after.analysis_scope.as_deref().unwrap(), now);
    assert_eq!(
        f.port()
            .observation_analysis(&f.reader, &paginated, None, None, now)
            .unwrap_err(),
        ObservationQueryError::StalePreview
    );
    f.reconcile().await;
    stale_all_views(f, after.analysis_scope.as_deref().unwrap(), now);
    f.reopen();
    stale_all_views(f, after.analysis_scope.as_deref().unwrap(), now);
    let remaining = f
        .port()
        .observation_analysis(
            &f.reader,
            &ObservationAnalysisQueryV1::new(AnalysisViewV1::Conversations),
            Some(&f.range),
            None,
            now,
        )
        .unwrap();
    assert_eq!(count(&remaining), 2);
    assert!(
        remaining
            .conversations
            .iter()
            .flat_map(|c| &c.members)
            .all(|m| m.session_id != sessions[0])
    );
    assert!(
        remaining
            .conversations
            .iter()
            .flat_map(|c| &c.members)
            .any(|m| m.session_id == sessions[1])
    );
    trace.page("full_delete_remaining", &remaining);
}
