//! Exercise safe facts through Tier 1 ingestion and the real PG reader.
use super::{batch, fixture, observation_replay, reader, records};
use hiroute_domain::{
    LogicalRequestId, ObservationFactsQueryV2, ObservationQueryError, ObservationQueryPort,
    ObservationReaderContext, ObservationRequestFailureReasonV1, WorkspaceId,
};
use hiroute_integrations::gateway::project_execution_payload;
use hiroute_management_storage::observation_query::PgObservationStore;
use hiroute_observation::DigestAuthority;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::Arc;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires isolated PG16.16 and the direct Gateway usage input"]
async fn pg_safe_facts_opt_in_reads_failure_evidence_without_content_authority() {
    // Gateway descriptors at 1bee49d07. Both terminal fact shapes are admitted.
    const CURRENT_DIGEST: &str =
        "sha256:86d855f344896fec0a77da3961f6ef0e48fbfafbe9a466991a8b3616b1dcdc5d";
    const PRE_FAILURE_DIGEST: &str =
        "sha256:b2e4f829ebe34c6352764e5d300173b65f2930fab95d0c1b4f8f2f6158a86575";
    let epoch = format!(
        "safe-failure-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let (pg, config) = fixture().await;
    let original = records(&epoch);
    let terminal = original
        .iter()
        .find(|row| {
            let body: Value = serde_json::from_slice(&row.envelope).unwrap();
            body["fact"]["kind"] == "request_finished"
        })
        .unwrap();
    let start = project_execution_payload(&terminal.envelope)
        .unwrap()
        .occurred_at_ms()
        .unwrap();
    let template = original
        .iter()
        .filter(|row| {
            let body: Value = serde_json::from_slice(&row.envelope).unwrap();
            row.request_id == terminal.request_id
                && matches!(
                    body["fact"]["kind"].as_str(),
                    Some("route_decision" | "request_finished")
                )
        })
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        template.len(),
        2,
        "fixture lacks the matching route and terminal event"
    );
    let cases = [
        ("safe-failure-legacy", None),
        (
            "safe-failure-proxy-dns",
            Some(ObservationRequestFailureReasonV1::ProxyDnsFailed),
        ),
    ];
    let mut reports = Vec::new();
    for (id, expected) in cases {
        let mut request =
            observation_replay::new_request(&template, &terminal.request_id, id, start);
        let row = request.last_mut().unwrap();
        let mut body: Value = serde_json::from_slice(&row.envelope).unwrap();
        assert_eq!(body["fact"]["kind"], "request_finished");
        body["schema_digest"] = json!(if expected.is_some() {
            CURRENT_DIGEST
        } else {
            PRE_FAILURE_DIGEST
        });
        body["fact"] = json!({
            "kind":"request_finished", "outcome":"failed", "attempts_started":0,
            "attempts_finished":0, "accepted_attempt_ordinal":null, "facts_completeness":"complete"
        });
        if let Some(reason) = expected {
            body["fact"]["failure_reason"] = json!(reason);
        }
        row.envelope = serde_json::to_vec(&body).unwrap();
        row.envelope_sha256 = Sha256::digest(&row.envelope).to_vec();
        reports.extend(request);
    }
    let committed = pg
        .commit_direct_tier1_batch(WorkspaceId::DEFAULT, &epoch, &batch(&epoch, reports))
        .await
        .unwrap();
    assert_eq!(committed.committed.len(), cases.len());
    assert!(
        committed
            .committed
            .iter()
            .all(|prefix| prefix.through_sequence == 2)
    );

    let store =
        PgObservationStore::open(config, epoch, Arc::new(DigestAuthority::new([53; 32]))).unwrap();
    let now = start + 1;
    let reader = reader(now, false);
    let unauthorized = ObservationReaderContext::local_user(
        WorkspaceId::default(),
        "expired-reader".into(),
        1,
        now,
        false,
        false,
    )
    .unwrap();
    for (id, expected) in cases {
        let mut query = ObservationFactsQueryV2 {
            request_id: LogicalRequestId::parse(id).unwrap(),
            limit: 1,
            cursor: None,
            include_routing_observations: false,
            include_failure_evidence: true,
        };
        assert!(matches!(
            store.observed_facts(&unauthorized, &query, now),
            Err(ObservationQueryError::Unauthorized)
        ));
        let first = store.observed_facts(&reader, &query, now).unwrap();
        assert_eq!(first.facts[0].event_kind, "route_decision");
        query.cursor = Some(first.next_cursor.unwrap());
        let page = store.observed_facts(&reader, &query, now).unwrap();
        assert!(page.next_cursor.is_none());
        let terminal = &page.facts[0];
        assert_eq!(terminal.event_kind, "request_finished");
        assert_eq!(terminal.outcome.as_deref(), Some("failed"));
        assert_eq!(terminal.failure_reason, expected);
        assert!(terminal.attempt_failure.is_none());
        let json = serde_json::to_value(terminal).unwrap();
        assert_eq!(json.get("failure_reason").is_some(), expected.is_some());
        assert!(json.get("trust").is_none());
        query.include_failure_evidence = false;
        assert!(matches!(
            store.observed_facts(&reader, &query, now),
            Err(ObservationQueryError::StalePreview)
        ));
        query.cursor = None;
        query.limit = 10;
        let released = store.observed_facts(&reader, &query, now).unwrap();
        assert!(
            released
                .facts
                .iter()
                .all(|fact| fact.failure_reason.is_none())
        );
    }
}
