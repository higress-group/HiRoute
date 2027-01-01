use super::*;
use hiroute_control_protocol::v1::UsageStream;
use serde_json::json;
use sha2::{Digest, Sha256};
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires isolated PG16.16 and retained Gateway usage"]
async fn native_turn_model_changes_match_local_before_display_filters() {
    let epoch = format!(
        "t95-native-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let (pg, config) = fixture().await;
    let original = records(&epoch);
    let source = original[0].request_id.clone();
    let base = original
        .iter()
        .map(|r| {
            project_execution_payload(&r.envelope)
                .unwrap()
                .occurred_at_ms()
                .unwrap()
        })
        .max()
        .unwrap()
        + 100;
    let first = observation_replay::new_request(&original, &source, "native-first", base);
    let end = first
        .iter()
        .map(|r| {
            project_execution_payload(&r.envelope)
                .unwrap()
                .occurred_at_ms()
                .unwrap()
        })
        .max()
        .unwrap();
    let mut second = observation_replay::new_request(&original, &source, "native-second", end + 1);
    for row in &mut second {
        let mut body: Value = serde_json::from_slice(&row.envelope).unwrap();
        if body["fact"]["kind"] == "attempt_started" || body["fact"]["kind"] == "candidate_decision"
        {
            if body["fact"]["kind"] == "attempt_started" {
                body["fact"]["request_model"] = json!("different-native-model");
            } else {
                body["fact"]["native_model"] = json!("different-native-model");
            }
            row.envelope = serde_json::to_vec(&body).unwrap();
            row.envelope_sha256 = Sha256::digest(&row.envelope).to_vec();
        }
    }
    let now = second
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
    let authority = DigestAuthority::new([81; 32]);
    let dir = tempfile::tempdir().unwrap();
    let local = LocalObservationStore::open(dir.path(), authority.clone()).unwrap();
    for row in first.iter().chain(&second) {
        let outcome = local
            .ingest_fact(&project_execution_payload(&row.envelope).unwrap(), &[])
            .unwrap();
        assert!(matches!(outcome, IngestOutcome::Ack(_)), "{outcome:?}");
    }
    let mut all = first;
    all.extend(second);
    for (index, id) in ["native-first", "native-second"].into_iter().enumerate() {
        let link = RunObservationLink {
            workspace_id: WorkspaceId::default(),
            request_id: LogicalRequestId::parse(id).unwrap(),
            task_id: "native-task".into(),
            run_id: "native-run".into(),
            producer_epoch: "native-relations".into(),
            source_event_id: format!("native-link-{index}"),
            plan_id: "legacy/enterprise-smoke".into(),
            plan_revision: "1".into(),
            publication_ref: "native-publication".into(),
            harness_id: "native-harness".into(),
            protocol_kind: "responses".into(),
            native_session_id: Some("native-session".into()),
            native_turn_id: Some(format!("native-turn-{index}")),
            parent_context_ref: None,
            continued_from_run_id: None,
        };
        local.link_observed_request(&link).unwrap();
        let envelope = serde_json::to_vec(&link).unwrap();
        all.push(UsageRecord {
            producer_epoch: link.producer_epoch.clone(),
            sequence: index as u64 + 1,
            event_id: link.source_event_id.clone(),
            request_id: id.into(),
            stream: UsageStream::RunRelation as i32,
            bundle_version: original[0].bundle_version.clone(),
            envelope_schema: "hiroute.domain.run-observation-link/v1".into(),
            envelope_sha256: Sha256::digest(&envelope).to_vec(),
            envelope,
        });
    }
    local.settle_pending_valuations(200).unwrap();
    pg.commit_direct_tier1_batch(WorkspaceId::DEFAULT, &epoch, &batch(&epoch, all))
        .await
        .unwrap();
    let store = PgObservationStore::open(config, epoch.clone(), Arc::new(authority)).unwrap();
    let r = reader(now, true);
    let mut q = query(now);
    let actual = store.list_observed_requests(&r, &q, now).unwrap();
    assert_eq!(actual, local.list_observed_requests(&r, &q, now).unwrap());
    assert_eq!(
        actual
            .requests
            .iter()
            .find(|r| r.request_id == "native-second")
            .unwrap()
            .between_turn_model_change,
        Some(true)
    );
    q.request_id = Some("native-second".into());
    q.only_model_switch = true;
    assert_eq!(
        store.list_observed_requests(&r, &q, now).unwrap(),
        local.list_observed_requests(&r, &q, now).unwrap()
    );
    q.request_id = None;
    let mut expected = local.observed_sessions(&r, &q, now).unwrap();
    for session in &mut expected.sessions {
        session.content_completeness = ContentCompleteness::Unknown;
    }
    assert_eq!(store.observed_sessions(&r, &q, now).unwrap(), expected);
    // Equal request timestamps use the released ascending request-ID tie break
    // in both chronological and reverse-chronological pagination.
    let tie_at = now + 100;
    let mut ties = observation_replay::new_request(&original, &source, "tie-a", tie_at);
    ties.extend(observation_replay::new_request(
        &original, &source, "tie-z", tie_at,
    ));
    let tie_now = ties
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
    for row in &ties {
        let outcome = local
            .ingest_fact(&project_execution_payload(&row.envelope).unwrap(), &[])
            .unwrap();
        assert!(matches!(outcome, IngestOutcome::Ack(_)), "{outcome:?}");
    }
    pg.commit_direct_tier1_batch(WorkspaceId::DEFAULT, &epoch, &batch(&epoch, ties))
        .await
        .unwrap();
    let mut page = query(tie_now);
    page.from_ms = tie_at;
    page.limit = 1;
    let mut expected = page.clone();
    for _ in 0..2 {
        let actual = store.list_observed_requests(&r, &page, tie_now).unwrap();
        let local_page = local
            .list_observed_requests(&r, &expected, tie_now)
            .unwrap();
        assert_eq!(actual.requests, local_page.requests);
        page.cursor = actual.next_cursor;
        expected.cursor = local_page.next_cursor;
    }
}
