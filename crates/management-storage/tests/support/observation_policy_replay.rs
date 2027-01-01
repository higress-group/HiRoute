//! Replay synthetic request variants derived from the direct usage fixture.
use super::{batch, fixture, observation_replay, query, reader, records};
use hiroute_domain::{ContentCompleteness, LogicalRequestId, ObservationQueryPort, WorkspaceId};
use hiroute_integrations::gateway::project_execution_payload;
use hiroute_management_storage::observation_query::PgObservationStore;
use hiroute_observation::DigestAuthority;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::Arc;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires isolated PG16.16 and the direct Gateway usage input"]
async fn terminal_capture_policy_is_projected_and_survives_identical_replay() {
    // Frozen digest of the evidence-bearing Gateway RequestFinished format.
    const CAPTURE_DIGEST: &str =
        "sha256:b2e4f829ebe34c6352764e5d300173b65f2930fab95d0c1b4f8f2f6158a86575";
    let epoch = format!(
        "capture-policy-replay-{}",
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
    let cases = [
        ("policy-legacy", None, ContentCompleteness::Unknown),
        (
            "policy-disabled",
            Some(false),
            ContentCompleteness::NotCaptured,
        ),
        ("policy-enabled", Some(true), ContentCompleteness::Unknown),
    ];
    let mut reports = Vec::new();
    for (id, enabled, _) in cases {
        let mut request =
            observation_replay::new_request(&original, &terminal.request_id, id, start);
        if let Some(enabled) = enabled {
            let row = request
                .iter_mut()
                .find(|row| {
                    let body: Value = serde_json::from_slice(&row.envelope).unwrap();
                    body["fact"]["kind"] == "request_finished"
                })
                .unwrap();
            let mut body: Value = serde_json::from_slice(&row.envelope).unwrap();
            body["schema_digest"] = json!(CAPTURE_DIGEST);
            body["fact"]["content_capture_enabled"] = json!(enabled);
            row.envelope = serde_json::to_vec(&body).unwrap();
            row.envelope_sha256 = Sha256::digest(&row.envelope).to_vec();
        }
        reports.extend(request);
    }
    let now = reports
        .iter()
        .map(|row| {
            project_execution_payload(&row.envelope)
                .unwrap()
                .occurred_at_ms()
                .unwrap()
        })
        .max()
        .unwrap()
        + 1;
    let batch = batch(&epoch, reports);
    let first = pg
        .commit_direct_tier1_batch(WorkspaceId::DEFAULT, &epoch, &batch)
        .await
        .unwrap();
    assert_eq!(first.committed.len(), cases.len());
    let replay = pg
        .commit_direct_tier1_batch(WorkspaceId::DEFAULT, &epoch, &batch)
        .await
        .unwrap();
    assert!(
        replay.committed == first.committed,
        "direct retry changed the receipt"
    );

    let store =
        PgObservationStore::open(config, epoch, Arc::new(DigestAuthority::new([52; 32]))).unwrap();
    let reader = reader(now, true);
    let mut reference_amounts = None;
    for (id, _, expected) in cases {
        let mut query = query(now);
        query.request_id = Some(id.into());
        let sessions = store
            .observed_sessions(&reader, &query, now)
            .unwrap()
            .sessions;
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].content_completeness, expected, "{id}");
        let valuation = store
            .observed_valuation(&reader, &LogicalRequestId::parse(id).unwrap(), now)
            .unwrap();
        assert!(valuation.terminal_observed);
        if let Some(reference) = &reference_amounts {
            assert_eq!(reference, &valuation.amounts);
        } else {
            reference_amounts = Some(valuation.amounts);
        }
    }
}
