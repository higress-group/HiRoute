use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use bytes::Bytes;
use hiroute_diagnostics::runtime::DiagnosticsPort;
use hiroute_gateway_core::runtime::attempt::{
    AttemptGeneration, AttemptId, Disposition, PublishedDisposition, RequestId,
};
use serde_json::Value;

use super::super::super::{
    AcceptedResponseCapture, GatewayObservation, GatewayObservationSinks, ObservationAck,
    ObservationNack, ObservationRecord, ObservationRecordSink, OtelContentPolicy,
    accounted_acknowledgement, pricing,
    request::{RequestObservation, RequestObservationCapture, RequestObservationMetadata},
    wal::WalBundleVersion,
};

struct Records {
    first_release: Option<Mutex<mpsc::Receiver<()>>>,
    records: Mutex<Vec<Value>>,
}

impl ObservationRecordSink for Records {
    fn deliver(&self, record: &ObservationRecord) -> Result<ObservationAck, ObservationNack> {
        if record.stamp().sequence == 1
            && let Some(release) = &self.first_release
        {
            let _ = release.lock().unwrap().recv();
        }
        let value = serde_json::from_slice(record.payload()).unwrap();
        self.records.lock().unwrap().push(value);
        Ok(accounted_acknowledgement(record))
    }
}

#[test]
fn streaming_pressure_preserves_zero_byte_end_stream_and_request_completion() {
    let (release, hold) = mpsc::channel();
    let lifecycle = Arc::new(Records {
        first_release: Some(Mutex::new(hold)),
        records: Mutex::default(),
    });
    let execution = Arc::new(Records {
        first_release: None,
        records: Mutex::default(),
    });
    let mut sinks = GatewayObservationSinks::discard();
    sinks.lifecycle = lifecycle.clone();
    sinks.execution_fact = execution.clone();
    let gateway = GatewayObservation::with_sinks(64 * 1024, sinks);
    assert!(
        gateway
            .channels
            .lifecycle
            .bind_tier2_scope("workspace", "epoch")
    );
    let mut channels = gateway.channels.clone();
    channels.lifecycle = channels
        .lifecycle
        .in_bundle(Some(Arc::new(WalBundleVersion {
            workspace_id: "workspace".into(),
            control_epoch: "epoch".into(),
            bundle_revision: 1,
            bundle_sha256: vec![1; 32],
        })));
    let request = RequestObservation::new(
        RequestObservationCapture {
            enabled: true,
            content: false,
            report_content_capture: false,
        },
        gateway.key,
        channels,
        OtelContentPolicy::Disabled,
        pricing::capture(None, "workspace", &[], 0),
        RequestObservationMetadata {
            workspace_id: "workspace".into(),
            conversation_id: "session".into(),
            session_scope: "request_scoped".into(),
            correlation_provenance: "unproven".into(),
            turn_id: "turn".into(),
            request_id: "request".into(),
            authority_id: "authority".into(),
            authority_epoch: 1,
            publication_revision: 1,
            publication_digest: "sha256:publication".into(),
            agent_plan_id: None,
            route: hiroute_domain::ModelRequestRouteV2::Plan {
                revision: 1,
                semantic_digest: hiroute_domain::CanonicalDigest::of_bytes(b"plan"),
            },
            plan_display_name: None,
            served_model_id: "model".into(),
            grant_id: "grant".into(),
            grant_generation: 1,
            ingress_protocol: "responses".into(),
        },
        DiagnosticsPort::default(),
    );
    request.no_credential_materialized("binding:test", "credential/none/test");
    request.disposition_published(&PublishedDisposition {
        request_id: RequestId(1),
        attempt_id: AttemptId(1),
        generation: AttemptGeneration(1),
        disposition: Disposition::Accept,
    });
    let mut capture = AcceptedResponseCapture::new(request.clone());
    capture.accepted_frame(&Bytes::from_static(b"first"), false);
    for _ in 0..256 {
        capture.accepted_frame(&Bytes::from_static(b"more"), false);
    }
    capture.accepted_frame(&Bytes::new(), true);
    request.finish("accepted");
    gateway
        .channels
        .execution
        .drain(Duration::from_secs(5))
        .unwrap();
    assert!(execution.records.lock().unwrap().iter().any(|value| {
        value["fact"]["kind"] == "request_finished" && value["fact"]["outcome"] == "accepted"
    }));

    let stats = gateway
        .channels
        .lifecycle
        .lifecycle_queue_snapshot()
        .unwrap();
    assert!(stats.frame_pressure_dropped > 0);
    assert_eq!(stats.publish_dropped, stats.frame_pressure_dropped);
    release.send(()).unwrap();
    gateway
        .channels
        .lifecycle
        .drain(Duration::from_secs(5))
        .unwrap();
    let records = lifecycle.records.lock().unwrap();
    let first = records
        .iter()
        .find(|value| value["fact"]["kind"] == "response_frame_accepted")
        .unwrap();
    assert_eq!(first["fact"]["byte_count"], 5);
    let [zero, finished] = &records[records.len() - 2..] else {
        panic!("expected the zero-byte acceptance and final outcome");
    };
    assert_eq!(zero["fact"]["kind"], "response_frame_accepted");
    assert_eq!(zero["fact"]["byte_count"], 0);
    assert!(
        zero["fact"]["frame_id"]
            .as_str()
            .unwrap()
            .starts_with("frame-")
    );
    assert_eq!(finished["fact"]["kind"], "request_finished");
    assert_eq!(finished["fact"]["outcome"], "accepted");
}
