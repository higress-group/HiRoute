use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use hiroute_gateway_core::runtime::body::{BudgetTree, StreamBudget};
use hiroute_gateway_core::transport::{
    GatewayRequestHead, GatewayResponseHead, GatewaySession, HttpProtocol, TransportError,
};
use http::{HeaderMap, Method};

use super::*;
use crate::server::core_runtime::profiles::{CandidateProtocolProfile, fixed_reasoning};

#[test]
fn cancelled_accepted_attempt_is_not_reported_as_transport_failure_or_success() {
    assert_eq!(
        classify_request_observation_outcome(true, false, true),
        "cancelled"
    );
    assert_eq!(
        classify_request_observation_outcome(true, false, false),
        "postcommit_transport_failed"
    );
    assert_eq!(
        classify_request_observation_outcome(true, true, true),
        "cancelled"
    );
    assert_eq!(
        classify_request_observation_outcome(false, false, false),
        "failed"
    );
}

struct FailSecondBodyWrite {
    writes: usize,
    accepted: Vec<Bytes>,
}

#[async_trait]
impl GatewaySession for FailSecondBodyWrite {
    fn request_head(&self) -> Result<GatewayRequestHead, TransportError> {
        Ok(request_head())
    }

    async fn read_request_body(&mut self) -> Result<Option<Bytes>, TransportError> {
        Ok(None)
    }

    async fn write_response_head(
        &mut self,
        _head: GatewayResponseHead,
    ) -> Result<(), TransportError> {
        Ok(())
    }

    async fn write_response_body(
        &mut self,
        body: Bytes,
        _end_stream: bool,
    ) -> Result<(), TransportError> {
        self.writes += 1;
        if self.writes == 2 {
            return Err(TransportError::Io("controlled downstream reset".into()));
        }
        self.accepted.push(body);
        Ok(())
    }
}

#[tokio::test]
async fn production_response_sink_keeps_only_the_tool_unit_accepted_before_reset() {
    let first_id = "native-first".to_owned();
    let second_id = "native-second".to_owned();
    let active = adapters::ActiveResponseDelivery::new(IngressProtocol::Responses, budget());
    let profile = CandidateProtocolProfile::exact_portable_path(
        IngressProtocol::Responses,
        IngressProtocol::Responses,
        "native-runtime-test",
        fixed_reasoning("fixed"),
    );
    let tool_frames = adapters::with_active_response_delivery(active.clone(), async {
        let mut frames = Vec::new();
        for id in [&first_id, &second_id] {
            let mut projector = adapters::NativeResponseProjector::new_for_attempt(
                &profile, true, "runtime-test".into(), None, budget(),
            ).unwrap();
            projector.feed(b"data: {\"type\":\"response.created\",\"response\":{\"id\":\"response\",\"model\":\"native-runtime-test\"}}\n\n", false).unwrap();
            let item = serde_json::json!({"type":"response.output_item.added","output_index":0,
                "item":{"type":"function_call","call_id":id,"id":"item","name":"weather","arguments":"","status":"in_progress"}});
            // Native whitespace and escaped IDs must not hide a delivered tool.
            let encoded = serde_json::to_string(&item).unwrap().replace(":", ": ").replace("native-f", "native-\\u0066");
            let units = projector.feed(format!("data: {encoded}\n\n").as_bytes(), false).unwrap();
            assert_eq!(units.len(), 1);
            frames.push(units[0].bytes.clone());
        }
        frames
    }).await;
    let observation = observation::accepted_request_for_runtime_test();
    let budget = budget();
    let mut downstream = FailSecondBodyWrite {
        writes: 0,
        accepted: Vec::new(),
    };
    let mut session = ReplayBodySession {
        response_deadline: Instant::now() + std::time::Duration::from_secs(5),
        shared_history: None,
        inner: &mut downstream,
        request_head: request_head(),
        request_body: None,
        budget,
        response_capture: AcceptedResponseCapture::new(observation.clone()),
        response_started: true,
        response_completed: false,
        runtime_state_authority: Default::default(),
        continuation_scanner: active.scanner(),
    };

    session
        .write_response_body(Bytes::from(tool_frames[0].clone()), false)
        .await
        .unwrap();
    assert!(observation.has_accepted_attempt());
    assert_eq!(
        observation::accepted_frame_count_for_runtime_test(&observation),
        1
    );

    let error = session
        .write_response_body(Bytes::from(tool_frames[1].clone()), true)
        .await
        .unwrap_err();
    assert!(matches!(error, TransportError::Io(_)));
    assert_eq!(
        observation::accepted_frame_count_for_runtime_test(&observation),
        1
    );
    drop(session);
    assert_eq!(active.accepted_count(), 1);
    assert_eq!(downstream.accepted.len(), 1);
}

#[tokio::test]
async fn native_reasoning_history_is_data_even_without_prior_delivery() {
    let active = adapters::ActiveResponseDelivery::new(IngressProtocol::Responses, budget());
    let profile = CandidateProtocolProfile::exact_portable_path(
        IngressProtocol::Responses,
        IngressProtocol::Responses,
        "native-state-test",
        fixed_reasoning("fixed"),
    );
    let frames = adapters::with_active_response_delivery(active.clone(), async {
        let mut projector = adapters::NativeResponseProjector::new_for_attempt(
            &profile,
            true,
            "state-test".into(),
            None,
            budget(),
        )
        .unwrap();
        let mut frames = Vec::new();
        for (index, state) in ["opaque/first", "opaque/second"].into_iter().enumerate() {
            let item = serde_json::json!({"type":"response.output_item.done","output_index":index,
                "item":{"type":"reasoning","id":format!("reasoning-{index}"),"status":"completed",
                        "summary":[],"encrypted_content":state}});
            let encoded = serde_json::to_string(&item)
                .unwrap()
                .replace(":", ": ")
                .replace("opaque", "\\u006fpaque");
            let wire = format!("data: {encoded}\n\n");
            let mut units = Vec::new();
            for chunk in wire.as_bytes().chunks(7) {
                units.extend(projector.feed(chunk, false).unwrap());
            }
            assert_eq!(units.len(), 1);
            let delivered = units.pop().unwrap().bytes;
            assert_eq!(delivered, wire.as_bytes());
            frames.push(delivered);
        }
        frames
    })
    .await;
    let request = |state| serde_json::json!({"model":"state-test","input":[{"type":"reasoning","summary":[], "encrypted_content":state}]});
    for state in ["opaque/first", "opaque/second"] {
        let decoded =
            adapters::decode_ingress_request(IngressProtocol::Responses, &request(state)).unwrap();
        let mut target = profile.clone();
        target.capability.request.provider_state = profiles::Fidelity::Exact;
        let forwarded = adapters::project_candidate_request(&decoded, &target).unwrap();
        assert_eq!(forwarded.body["input"][0]["encrypted_content"], state);
    }
    let observation = observation::accepted_request_for_runtime_test();
    let mut downstream = FailSecondBodyWrite {
        writes: 0,
        accepted: Vec::new(),
    };
    let mut session = ReplayBodySession {
        response_deadline: Instant::now() + std::time::Duration::from_secs(5),
        shared_history: None,
        inner: &mut downstream,
        request_head: request_head(),
        request_body: None,
        budget: budget(),
        response_capture: AcceptedResponseCapture::new(observation),
        response_started: true,
        response_completed: false,
        runtime_state_authority: Default::default(),
        continuation_scanner: active.scanner(),
    };
    session
        .write_response_body(Bytes::from(frames[0].clone()), false)
        .await
        .unwrap();
    assert!(
        session
            .write_response_body(Bytes::from(frames[1].clone()), false)
            .await
            .is_err()
    );
    for state in ["opaque/first", "opaque/second"] {
        let decoded =
            adapters::decode_ingress_request(IngressProtocol::Responses, &request(state)).unwrap();
        let mut target = profile.clone();
        target.capability.request.provider_state = profiles::Fidelity::Exact;
        let forwarded = adapters::project_candidate_request(&decoded, &target).unwrap();
        assert_eq!(forwarded.body["input"][0]["encrypted_content"], state);
    }
}

fn request_head() -> GatewayRequestHead {
    GatewayRequestHead {
        method: Method::POST,
        path_and_query: Arc::from("/v1/responses"),
        authority: Some(Arc::from("gateway.test")),
        headers: HeaderMap::new(),
        protocol: HttpProtocol::Http1,
    }
}

fn budget() -> StreamBudget {
    BudgetTree::new(1024 * 1024, 1024 * 1024)
        .unwrap()
        .stream(512 * 1024)
        .unwrap()
}

#[tokio::test]
async fn replay_body_reader_uses_bounded_credit_under_retained_request_pressure() {
    use crate::replay::{ReplayConfig, ReplayManager};
    use hiroute_gateway_core::runtime::body::MemoryRole;

    struct Root(std::path::PathBuf);
    impl Drop for Root {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    for threshold in [16 * 1024, 2 * 1024 * 1024] {
        let root = Root(std::env::temp_dir().join(format!(
            "hiroute-replay-read-{}-{threshold}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )));
        let tree = BudgetTree::new(16 * 1024 * 1024, 16 * 1024 * 1024).unwrap();
        let budget = tree.stream(8 * 1024 * 1024).unwrap();
        let manager = ReplayManager::open(ReplayConfig {
            root: root.0.clone(),
            memory_threshold_bytes: threshold,
            ..ReplayConfig::production_default()
        })
        .unwrap();
        let store = manager.begin_request(budget.clone()).unwrap();
        let body = b"complete native history\n".repeat(48 * 1024);
        let mut writer = store.begin_raw().unwrap();
        for chunk in body.chunks(16 * 1024) {
            writer.append(chunk).unwrap();
        }
        let raw = writer.seal().unwrap();
        let reader = store.reader(&raw).unwrap();
        let _retained = budget
            .reserve(MemoryRole::ModelIrBacking, 9 * 1024 * 1024 / 2)
            .unwrap();
        assert!(budget.snapshot().unwrap().live > 4 * 1024 * 1024);
        let active =
            adapters::ActiveResponseDelivery::new(IngressProtocol::Responses, budget.clone());
        let mut downstream = FailSecondBodyWrite {
            writes: 0,
            accepted: Vec::new(),
        };
        let mut session = ReplayBodySession {
            response_deadline: Instant::now() + std::time::Duration::from_secs(5),
            shared_history: None,
            inner: &mut downstream,
            request_head: request_head(),
            request_body: Some(reader),
            budget: budget.clone(),
            response_capture: AcceptedResponseCapture::new(
                observation::accepted_request_for_runtime_test(),
            ),
            response_started: false,
            response_completed: false,
            runtime_state_authority: Default::default(),
            continuation_scanner: active.scanner(),
        };
        let mut actual = Vec::new();
        let before = budget.snapshot().unwrap().live;
        let first = session
            .read_request_body_charged(&budget, 4 * 1024 * 1024)
            .await
            .expect("bounded Replay reads must not reserve an opaque network-sized allowance")
            .unwrap();
        assert_eq!(first.role(), MemoryRole::RawRequest);
        assert_eq!(budget.snapshot().unwrap().live - before, 16 * 1024);
        actual.extend_from_slice(first.bytes());
        drop(first);
        assert!(session.read_request_body_charged(&budget, 0).await.is_err());
        let small = session
            .read_request_body_charged(&budget, 7)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(small.bytes().len(), 7);
        actual.extend_from_slice(small.bytes());
        drop(small);
        while let Some(chunk) = session
            .read_request_body_charged(&budget, 4 * 1024 * 1024)
            .await
            .expect("bounded Replay reads must not reserve an opaque network-sized allowance")
        {
            assert!(chunk.bytes().len() <= 16 * 1024);
            actual.extend_from_slice(chunk.bytes());
        }
        assert_eq!(actual, body);
        assert!(session.request_body.is_none());
        assert_eq!(
            budget.snapshot().unwrap().role_peak[MemoryRole::TransportInflight as usize],
            0
        );
        drop(session);
        drop(active);
        drop(store);
        drop(manager);
        drop(_retained);
        assert_eq!(budget.snapshot().unwrap().live, 0);
    }
}
