use std::sync::mpsc;
use std::time::Duration;

use hiroute_gateway_core::core::execution_plan::PlanRevision;
use hiroute_gateway_core::runtime::attempt::{AttemptGeneration, AttemptId, RequestId};
use hiroute_gateway_core::runtime::driver::{AttemptBudgetGrant, AttemptFailureClass};

use super::*;

use super::super::{
    GatewayObservationSinks, ObservationAck, ObservationNack, ObservationRecord,
    ObservationRecordSink, OtelContentPolicy, accounted_acknowledgement,
};
use serde_json::Value;

fn recording_request() -> (RequestObservation, mpsc::Receiver<Value>) {
    struct Sink(mpsc::Sender<Value>);
    impl ObservationRecordSink for Sink {
        fn deliver(&self, record: &ObservationRecord) -> Result<ObservationAck, ObservationNack> {
            self.0
                .send(serde_json::from_slice(record.payload()).unwrap())
                .unwrap();
            Ok(accounted_acknowledgement(record))
        }
    }
    let (sender, receiver) = mpsc::channel();
    let observation = super::super::tests::request_with_sinks(
        OtelContentPolicy::Disabled,
        Default::default(),
        true,
        GatewayObservationSinks {
            execution_fact: Arc::new(Sink(sender)),
            ..GatewayObservationSinks::discard()
        },
    );
    (observation, receiver)
}

fn execution_facts(receiver: mpsc::Receiver<Value>) -> Vec<Value> {
    let mut facts = Vec::new();
    loop {
        let record = receiver.recv_timeout(Duration::from_secs(2)).unwrap();
        let fact = record["fact"].clone();
        let finished = fact["kind"] == "request_finished";
        facts.push(fact);
        if finished {
            return facts;
        }
    }
}

fn failure_facts(class: AttemptFailureClass, reason: &str) -> AttemptFailureFacts {
    AttemptFailureFacts {
        class,
        provider: None,
        request_committed: false,
        termination_reason: ObservationLabel::new(reason).unwrap(),
        transport: AttemptTransportFacts {
            started_at: Instant::now(),
            upstream_protocol: None,
            connect_elapsed: None,
            request_write_elapsed: None,
            upstream_ttfb: None,
            last_upstream_progress_at: None,
            local_read_suppressed: Duration::ZERO,
            upstream_body_bytes: 0,
            timeout: None,
        },
    }
}

#[test]
fn terminal_preparation_reason_is_emitted_only_for_failed_requests() {
    for outcome in ["failed", "accepted"] {
        let (observation, receiver) = recording_request();
        observation.provisional_candidate_decided(
            &failure_facts(AttemptFailureClass::Dns, "dns"),
            Disposition::Terminate,
        );
        observation.finish(outcome);
        let facts = execution_facts(receiver);
        let terminal = facts.last().unwrap();
        assert_eq!(terminal["outcome"], outcome);
        assert_eq!(terminal["attempts_started"], 0);
        assert_eq!(terminal["attempts_finished"], 0);
        if outcome == "failed" {
            assert_eq!(terminal["failure_reason"], "dns_failed");
        } else {
            assert!(terminal.get("failure_reason").is_none());
        }
    }
}

fn assert_no_attempt_promotion(class: AttemptFailureClass, reason: &str) {
    let observation = super::super::tests::request(super::super::OtelContentPolicy::Disabled);
    let binding = ResolvedTargetBindingId::new(PlanRevision(1), 1);
    let credential = CredentialRef::new("credential/none/test").unwrap();
    let now = Instant::now();
    let candidate = DecisionCandidateAuthority {
        binding,
        stable_target: ObservationLabel::new("binding:test").unwrap(),
        credential_refs: vec![credential.clone()].into(),
        candidate_id: None,
        profile_digest: None,
        reason_ledger_identity: None,
        provider_profile: None,
    };
    let inner = ProductionSelection
        .begin_authorized_session(
            DecisionSessionRequest {
                request_id: RequestId(1),
                route_binding: binding,
                candidate_bindings: vec![binding].into(),
                route_context: ProductionRouteContext {
                    ingress: crate::server::request_plan::IngressProtocol::Responses,
                    context_holds: Arc::new(crate::context_hold::ContextHoldStore::default()),
                    switch_fallback: None,
                    hold_completion: None,
                    reasoning_cleanup: Arc::new(crate::runtime::ReasoningCleanup::new(None, None)),
                    admission_preparation_failure: None,
                },
                overall_deadline: now + Duration::from_secs(10),
                max_attempts: 1,
            },
            vec![candidate].into(),
        )
        .unwrap();
    let mut session = ObservedProductionDecisionSession {
        inner,
        observation: Some(observation.clone()),
        candidates: Arc::from([]),
    };
    observation.no_credential_materialized("binding:test", credential.as_str());
    assert!(observation.lock_state().pending_attempt.is_some());
    let selected = SelectedGatewayAttempt {
        request_id: RequestId(1),
        attempt_id: AttemptId(7),
        generation: AttemptGeneration(1),
        binding,
        credential_ref: credential,
        route_decision_id: RouteDecisionId(1),
        budget: AttemptBudgetGrant {
            issued_at: now,
            allocated: Duration::from_secs(1),
            deadline: now + Duration::from_secs(1),
        },
    };
    let failure = AttemptFailureFacts {
        class,
        provider: None,
        request_committed: false,
        termination_reason: ObservationLabel::new(reason).unwrap(),
        transport: AttemptTransportFacts {
            started_at: now,
            upstream_protocol: None,
            connect_elapsed: Some(Duration::from_millis(1)),
            request_write_elapsed: None,
            upstream_ttfb: None,
            last_upstream_progress_at: None,
            local_read_suppressed: Duration::ZERO,
            upstream_body_bytes: 0,
            timeout: None,
        },
    };
    let disposition = session.decide_failure(&selected, &failure).unwrap();
    assert_eq!(disposition, Disposition::Terminate);
    session
        .observe_published(&PublishedDisposition {
            request_id: selected.request_id,
            attempt_id: selected.attempt_id,
            generation: selected.generation,
            disposition,
        })
        .unwrap();
    observation.finish("failed");
    let state = observation.lock_state();
    assert!(state.pending_attempt.is_none());
    assert!(state.current_attempt.is_none());
    assert_eq!(state.next_attempt_ordinal, 1);
    assert_eq!(state.attempts_finished, 0);
}

#[test]
fn materialization_diagnostics_keep_only_known_codes_in_terminal_facts() {
    use hiroute_diagnostics::event::ExecutionRequestShape;
    use hiroute_gateway_core::runtime::body::BudgetTree;

    let stream = BudgetTree::new(128, 64).unwrap().stream(32).unwrap();
    for (error, expected) in [
        ("proxy_dns_failed", "proxy_dns_failed"),
        (
            "runtime_state_authority_failed",
            "runtime_state_authority_failed",
        ),
        ("private provider detail", "materialization_failed"),
    ] {
        let (observation, receiver) = recording_request();
        observation.attempt_preparation_failure(
            &error.into(),
            &stream,
            ExecutionRequestShape {
                raw_body_bytes: 0,
                canonical_messages: 0,
                tools: 0,
                replay_disk_backed: false,
            },
        );
        let (class, reason) = if error == "proxy_dns_failed" {
            (AttemptFailureClass::Dns, "dns")
        } else {
            (AttemptFailureClass::Materialization, "materialization")
        };
        observation
            .provisional_candidate_decided(&failure_facts(class, reason), Disposition::Terminate);
        observation.finish("failed");
        let facts = execution_facts(receiver);
        assert_eq!(facts.last().unwrap()["failure_reason"], expected);
    }
}

#[test]
fn continue_clears_prior_candidate_hint_without_losing_exhaustion_reason() {
    use hiroute_diagnostics::event::ExecutionRequestShape;
    use hiroute_gateway_core::runtime::body::BudgetTree;

    let stream = BudgetTree::new(128, 64).unwrap().stream(32).unwrap();
    let shape = ExecutionRequestShape {
        raw_body_bytes: 0,
        canonical_messages: 0,
        tools: 0,
        replay_disk_backed: false,
    };

    // Candidate 1 fails with proxy_dns_failed (Continue), then candidate 2
    // terminates with an uncategorized materialization failure.
    let (observation, receiver) = recording_request();
    observation.attempt_preparation_failure(&"proxy_dns_failed".into(), &stream, shape.clone());
    observation.provisional_candidate_decided(
        &failure_facts(AttemptFailureClass::Dns, "dns"),
        Disposition::Continue,
    );
    observation.provisional_candidate_decided(
        &failure_facts(AttemptFailureClass::Materialization, "materialization"),
        Disposition::Terminate,
    );
    observation.finish("failed");
    let facts = execution_facts(receiver);
    assert_eq!(
        facts.last().unwrap()["failure_reason"],
        "materialization_failed"
    );

    // Candidate 1 fails with proxy_dns_failed (Continue) and selection then
    // exhausts with no second candidate.
    let (observation, receiver) = recording_request();
    observation.attempt_preparation_failure(&"proxy_dns_failed".into(), &stream, shape.clone());
    observation.provisional_candidate_decided(
        &failure_facts(AttemptFailureClass::Dns, "dns"),
        Disposition::Continue,
    );
    observation.finish("failed");
    let facts = execution_facts(receiver);
    assert_eq!(facts.last().unwrap()["failure_reason"], "proxy_dns_failed");
}

#[test]
fn a_guard_denial_after_connection_never_promotes_staged_usage_or_pricing() {
    assert_no_attempt_promotion(
        AttemptFailureClass::Credential,
        "request_send_guard_rejected",
    );
}

#[test]
fn a_durable_admission_denial_never_promotes_staged_usage_or_pricing() {
    assert_no_attempt_promotion(
        AttemptFailureClass::Materialization,
        "request_send_commit_rejected",
    );
}

#[tokio::test]
async fn deadline_completion_promotes_only_the_started_attempt_and_its_wire_capture() {
    use super::super::upstream_capture::{UploadError, UpstreamCapturePort, UpstreamCaptureQueue};
    use async_trait::async_trait;
    use hiroute_control_protocol::v1::{BundleVersion, InstanceIdentity};
    use hiroute_gateway_core::runtime::attempt::{AttemptError, AttemptRequestBodyReader};
    use hiroute_gateway_core::runtime::attempt::{AttemptTimeoutKind, CommitFence};
    use hiroute_gateway_core::runtime::body::{BudgetTree, ChargedBytes, MemoryRole};
    use hiroute_gateway_core::runtime::driver::{
        AttemptCleanupOutcome, AttemptCommitFacts, AttemptDownstreamOutcome, AttemptStreamOutcome,
        AttemptTerminationReason, ProviderClassificationFacts,
    };

    #[derive(Debug)]
    struct CapturedBody(Option<ChargedBytes>);
    impl AttemptRequestBodyReader for CapturedBody {
        fn visible_bytes(&self) -> usize {
            0
        }
        fn max_chunk_bytes(&self) -> usize {
            1
        }
        fn high_water_bytes(&self) -> usize {
            0
        }
        fn next_chunk(&mut self) -> Result<Option<ChargedBytes>, AttemptError> {
            Ok(self.0.take())
        }
        fn release(&mut self) {
            self.0.take();
        }
    }
    struct Receiver(std::sync::Mutex<Option<tokio::sync::oneshot::Sender<Vec<u8>>>>);
    #[async_trait]
    impl UpstreamCapturePort for Receiver {
        async fn upload(
            &self,
            _: &InstanceIdentity,
            _: &BundleVersion,
            _: &str,
            body: &[u8],
        ) -> Result<bool, UploadError> {
            self.0
                .lock()
                .unwrap()
                .take()
                .unwrap()
                .send(body.to_vec())
                .unwrap();
            Ok(true)
        }
    }

    let (observation, records) = recording_request();
    let budget = BudgetTree::new(128, 64).unwrap().stream(32).unwrap();
    let (queue, worker) = UpstreamCaptureQueue::new();
    let source = BundleVersion::default();
    let capture = |bytes: &[u8]| {
        let chunk =
            ChargedBytes::copy_from_opaque(&budget, MemoryRole::AttemptWire, bytes).unwrap();
        let (mut body, pending) = crate::runtime::wire_capture::wrap(
            Box::new(CapturedBody(Some(chunk))),
            queue.for_source(source.clone(), Default::default()),
            observation.logical_request_id().to_owned(),
            "responses".into(),
            "same-profile".into(),
            true,
        );
        assert!(body.next_chunk().unwrap().is_some());
        assert!(body.next_chunk().unwrap().is_none());
        (body, pending.unwrap())
    };
    // Failed materialization drops its returned state without ever registering
    // or promoting the handle, even when the body reader outlives that state.
    let (failed, pending) = capture(b"preparation failed");
    drop(pending);
    drop(failed);
    assert_eq!(queue.snapshot().queued, 0);

    // Production materializes the unauthenticated body before staging the
    // attempt. Its returned attempt state retains the handle across this gap.
    let (discarded, pending) = capture(b"never sent");
    assert!(observation.lock_state().pending_attempt.is_none());
    observation.no_credential_materialized("binding:test", "credential/none/test");
    observation.register_upstream_capture(pending);
    let now = Instant::now();
    observation.provisional_candidate_decided(
        &AttemptFailureFacts {
            class: AttemptFailureClass::Materialization,
            provider: None,
            request_committed: false,
            termination_reason: ObservationLabel::new("request_send_commit_rejected").unwrap(),
            transport: AttemptTransportFacts {
                started_at: now,
                upstream_protocol: None,
                connect_elapsed: None,
                request_write_elapsed: None,
                upstream_ttfb: None,
                last_upstream_progress_at: None,
                local_read_suppressed: Duration::ZERO,
                upstream_body_bytes: 0,
                timeout: None,
            },
        },
        Disposition::Continue,
    );
    assert_eq!(observation.lock_state().next_attempt_ordinal, 1);

    let (promoted, pending) = capture(b"sent attempt");
    assert!(observation.lock_state().pending_attempt.is_none());
    observation.no_credential_materialized("binding:test", "credential/none/test");
    observation.register_upstream_capture(pending);
    // Even if the prepared body is released before completion promotes it, its
    // pending handle retains the captured bytes until the authoritative decision.
    drop(promoted);
    assert_eq!(queue.snapshot().queued, 0);
    let mut failure = failure_facts(AttemptFailureClass::AttemptDeadline, "attempt_deadline");
    failure.request_committed = true;
    failure.transport.connect_elapsed = Some(Duration::from_millis(1));
    failure.transport.timeout = Some(AttemptTimeoutKind::AttemptDeadline);
    failure.provider = Some(ProviderClassificationFacts {
        error_class: Some(ObservationLabel::new("timeout").unwrap()),
        ..ProviderClassificationFacts::default()
    });
    observation.disposition_published(&PublishedDisposition {
        request_id: RequestId(1),
        attempt_id: AttemptId(8),
        generation: AttemptGeneration(1),
        disposition: Disposition::Terminate,
    });
    observation.completed_attempt(
        &CompletedAttemptObservation {
            route_decision_id: RouteDecisionId(1),
            attempt_id: AttemptId(8),
            generation: AttemptGeneration(1),
            binding: ResolvedTargetBindingId::new(PlanRevision(1), 1),
            credential_ref: CredentialRef::new("credential/none/test").unwrap(),
            budget: AttemptBudgetGrant {
                issued_at: now,
                allocated: Duration::from_millis(1),
                deadline: now + Duration::from_millis(1),
            },
            routing_facts: Default::default(),
            provider: failure.provider.clone(),
            transport: failure.transport.clone(),
            failure: Some(failure),
            disposition: Disposition::Terminate,
            commits: AttemptCommitFacts {
                upstream_request: CommitFence::WriteConfirmed,
                downstream_headers: CommitFence::Clear,
                downstream_semantic: CommitFence::Clear,
            },
            stream: AttemptStreamOutcome::NotStarted,
            downstream: AttemptDownstreamOutcome::Failed,
            cleanup: AttemptCleanupOutcome::Completed,
            ended_at: now + Duration::from_millis(1),
            termination_reason: AttemptTerminationReason::AttemptFailure,
        },
        Some("binding:test"),
    );
    observation.finish("failed");
    let facts = execution_facts(records);
    assert!(
        facts
            .iter()
            .any(|fact| fact["kind"] == "attempt_started" && fact["ordinal"] == 1)
    );
    let completed = facts
        .iter()
        .find(|fact| fact["kind"] == "attempt_finished")
        .unwrap();
    assert_eq!(completed["error_class"], "attempt_deadline");
    assert_eq!(completed["transport"]["timeout_kind"], "attempt_deadline");
    assert_eq!(completed["transport"]["connect_micros"], 1000);
    let terminal = facts.last().unwrap();
    assert_eq!(terminal["attempts_started"], 1);
    assert_eq!(terminal["attempts_finished"], 1);
    assert!(terminal.get("failure_reason").is_none());
    // Drop the stale reader after another attempt has acquired ordinal 1.
    drop(discarded);
    assert_eq!(queue.snapshot().queued, 1);

    let (sender, receiver) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        worker
            .run(
                &Receiver(std::sync::Mutex::new(Some(sender))),
                &InstanceIdentity::default(),
            )
            .await;
    });
    let payload = tokio::time::timeout(Duration::from_secs(1), receiver)
        .await
        .unwrap()
        .unwrap();
    let captured = hiroute_control_protocol::upstream_capture::decode_compact_upload(&payload)
        .expect("expected a compact capture upload")
        .expect("invalid capture payload");
    assert_eq!(captured.attempt_ordinal, 1);
    assert_eq!(captured.request.unwrap().bytes, b"sent attempt");
    task.abort();
}
