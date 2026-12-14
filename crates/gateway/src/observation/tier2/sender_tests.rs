//! Source-only regression cases for the asynchronous sender and producer queue.
use super::*;
use crate::server::core_runtime::observation::producer::{
    ChannelProducer, ObservationProducerIdentity,
};
use crate::server::core_runtime::observation::{
    CONVERSATION_CONTENT_PORT_DIGEST, CONVERSATION_CONTENT_SCHEMA, LIFECYCLE_FACT_SCHEMA,
    OBSERVATION_ACK_SCHEMA, OBSERVATION_GAP_HEARTBEAT_SCHEMA, OBSERVATION_NACK_SCHEMA,
    ObservationEnvelopeViolationV1, ObservationNackDetailV1, ObservationNackV1,
    wal::WalBundleVersion,
};
use hiroute_diagnostics::{event::ObservationChannel, runtime::DiagnosticsPort};
use serde_json::{Value, json};
use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering},
};
use tokio::sync::{Semaphore, mpsc};

#[derive(Clone, Copy)]
enum FirstAttempt {
    Success,
    Unavailable,
    Timeout,
    RetryablePrerequisite,
}

#[derive(Debug)]
struct Announcement {
    process_epoch: String,
    control_epoch: String,
    streams: Vec<ObservationFeedbackIdentityV1>,
    possible_tail_gap: bool,
}

struct TestPort {
    first: FirstAttempt,
    count: AtomicUsize,
    assignments: Mutex<Vec<ObservationFeedbackIdentityV1>>,
    gate: Option<Arc<Semaphore>>,
    announcements: mpsc::UnboundedSender<Announcement>,
    attempts: mpsc::UnboundedSender<(BundleVersion, Vec<u8>)>,
}

#[async_trait::async_trait]
impl Tier2ReportPort for TestPort {
    async fn announce(
        &self,
        instance: &InstanceIdentity,
        generation: &ReportGeneration,
        run: &Tier2ProducerRun,
    ) -> Result<(), Tier2Unavailable> {
        assert_eq!(run.anchor.workspace_id, generation.workspace_id);
        assert_eq!(run.anchor.control_epoch, generation.control_epoch);
        assert_eq!(run.anchor.bundle_sha256.len(), 32);
        *self.assignments.lock().unwrap() = run.streams.clone();
        self.announcements
            .send(Announcement {
                process_epoch: instance.process_epoch.clone(),
                control_epoch: generation.control_epoch.clone(),
                streams: run.streams.clone(),
                possible_tail_gap: run.recovery.possible_tail_gap,
            })
            .unwrap();
        Ok(())
    }

    async fn send(
        &self,
        _: &InstanceIdentity,
        source: &BundleVersion,
        payload: &[u8],
    ) -> Result<Result<ObservationAck, ObservationNack>, Tier2Unavailable> {
        self.attempts
            .send((source.clone(), payload.to_vec()))
            .unwrap();
        if let Some(gate) = &self.gate {
            gate.acquire().await.unwrap().forget();
        }
        let envelope: Value = serde_json::from_slice(payload).unwrap();
        let producer = &envelope["producer"];
        let identity = ObservationFeedbackIdentityV1 {
            channel: envelope["channel"].as_str().unwrap().into(),
            producer_id: producer["producer_id"].as_str().unwrap().into(),
            producer_epoch: producer["producer_epoch"].as_str().unwrap().into(),
            stream_id: producer["stream_id"].as_str().unwrap().into(),
        };
        assert!(self.assignments.lock().unwrap().contains(&identity));
        let sequence = envelope["sequence"].as_u64().unwrap();
        let attempt = self.count.fetch_add(1, Ordering::SeqCst);
        if attempt == 0 {
            match self.first {
                FirstAttempt::Success => {}
                FirstAttempt::Unavailable => return Err(Tier2Unavailable),
                FirstAttempt::Timeout => std::future::pending::<()>().await,
                FirstAttempt::RetryablePrerequisite => {
                    return Ok(Err(Box::new(ObservationNackV1 {
                        schema_version: OBSERVATION_NACK_SCHEMA.into(),
                        identity,
                        rejected_sequence: sequence,
                        expected_sequence: sequence,
                        retryable: true,
                        detail: ObservationNackDetailV1::MissingPrerequisite {
                            prerequisite_sequence: 1,
                            prerequisite_event_id: None,
                        },
                    })));
                }
            }
        }
        Ok(Ok(ObservationAck {
            schema_version: OBSERVATION_ACK_SCHEMA.into(),
            identity,
            highest_contiguous_sequence: 0,
            highest_accounted_sequence: envelope["sequence"].as_u64().unwrap(),
            content_acknowledgement: None,
        }))
    }
}

fn source() -> Arc<WalBundleVersion> {
    Arc::new(WalBundleVersion {
        workspace_id: "workspace".into(),
        control_epoch: "control-epoch".into(),
        bundle_revision: 7,
        bundle_sha256: vec![7; 32],
    })
}

fn producer(channel: &'static str, sink: Arc<Tier2Sink>) -> ChannelProducer {
    producer_for_process(channel, sink, "producer-epoch")
}

fn producer_for_process(
    channel: &'static str,
    sink: Arc<Tier2Sink>,
    process_epoch: &str,
) -> ChannelProducer {
    producer_with_capacity(channel, sink, process_epoch, 4096)
}

fn producer_with_capacity(
    channel: &'static str,
    sink: Arc<Tier2Sink>,
    process_epoch: &str,
    capacity_bytes: usize,
) -> ChannelProducer {
    ChannelProducer::new(
        ObservationProducerIdentity {
            channel: Arc::from(channel),
            component: Arc::from("tier2-sender-test"),
            revision: Arc::from("1"),
            producer_id: Arc::from(format!("producer-{channel}")),
            producer_epoch: Arc::from(process_epoch),
            stream_id: Arc::from(format!("stream-{channel}-{process_epoch}")),
        },
        capacity_bytes,
        sink,
        Arc::new(Mutex::new(DiagnosticsPort::default())),
        if channel == "conversation_content" {
            ObservationChannel::Content
        } else {
            ObservationChannel::Facts
        },
    )
    .in_bundle(Some(source()))
}

fn publish(producer: &ChannelProducer, channel: &'static str, body: &str) -> bool {
    producer.publish_with_credit(None, None, 0, |producer, sequence, loss| {
        json!({
            "schema_version": LIFECYCLE_FACT_SCHEMA,
            "channel": channel,
            "producer": producer,
            "sequence": sequence,
            "event_id": format!("event-{sequence}"),
            "body": body,
            "loss_watermark": loss,
        })
    })
}

fn instance(process_epoch: &str) -> InstanceIdentity {
    InstanceIdentity {
        namespace: "namespace".into(),
        service_account: "gateway".into(),
        pod_name: "gateway-0".into(),
        pod_uid: "pod-uid".into(),
        process_epoch: process_epoch.into(),
    }
}

fn producer_run(
    streams: Vec<ObservationFeedbackIdentityV1>,
    source: &WalBundleVersion,
) -> Tier2ProducerRun {
    Tier2ProducerRun {
        streams,
        anchor: BundleVersion {
            workspace_id: source.workspace_id.clone(),
            control_epoch: source.control_epoch.clone(),
            bundle_revision: source.bundle_revision,
            bundle_sha256: source.bundle_sha256.clone(),
        },
        recovery: ContentSpillRecovery {
            possible_tail_gap: true,
            ..ContentSpillRecovery::default()
        },
    }
}

fn run(
    streams: Vec<ObservationFeedbackIdentityV1>,
) -> impl Fn(&ReportGeneration) -> Option<Tier2ProducerRun> + Send + Sync {
    let run = producer_run(streams, &source());
    move |generation| {
        (generation.workspace_id == run.anchor.workspace_id
            && generation.control_epoch == run.anchor.control_epoch)
            .then(|| run.clone())
    }
}

fn generation() -> ReportGeneration {
    ReportGeneration {
        workspace_id: "workspace".into(),
        control_epoch: "control-epoch".into(),
    }
}

async fn next<T>(receiver: &mut mpsc::UnboundedReceiver<T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), receiver.recv())
        .await
        .unwrap()
        .unwrap()
}

async fn drain(producer: ChannelProducer) {
    tokio::task::spawn_blocking(move || producer.drain(Duration::from_secs(5)))
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retryable_prerequisite_transport_failure_and_timeout_preserve_source_and_payload() {
    for first in [
        FirstAttempt::Unavailable,
        FirstAttempt::Timeout,
        FirstAttempt::RetryablePrerequisite,
    ] {
        let (sink, lanes) = lanes(true);
        let producer = producer("lifecycle", sink);
        let (announcements, mut announced) = mpsc::unbounded_channel();
        let (attempts, mut sent) = mpsc::unbounded_channel();
        let port = Arc::new(TestPort {
            first,
            count: AtomicUsize::new(0),
            assignments: Mutex::new(Vec::new()),
            gate: None,
            announcements,
            attempts,
        });
        let (generations, updates) = watch::channel(Some(generation()));
        let task = tokio::spawn(lanes.run(
            port,
            instance("process-one"),
            run(vec![producer.identity().unwrap()]),
            updates,
            Duration::from_millis(30),
        ));
        next(&mut announced).await;
        assert!(publish(&producer, "lifecycle", "request accepted"));
        let original = next(&mut sent).await;
        let retry = next(&mut sent).await;
        assert!(original == retry, "retry must preserve source and payload");
        assert_eq!(original.0.control_epoch, "control-epoch");
        assert_eq!(original.0.bundle_revision, 7);
        drain(producer).await;
        assert!(sent.try_recv().is_err());
        drop(generations);
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_queue_reports_the_refused_sequence_with_original_scope() {
    let (sink, lanes) = lanes(true);
    let producer = producer("lifecycle", sink);
    let (announcements, mut announced) = mpsc::unbounded_channel();
    let (attempts, mut sent) = mpsc::unbounded_channel();
    let gate = Arc::new(Semaphore::new(0));
    let port = Arc::new(TestPort {
        first: FirstAttempt::Success,
        count: AtomicUsize::new(0),
        assignments: Mutex::new(Vec::new()),
        gate: Some(gate.clone()),
        announcements,
        attempts,
    });
    let (generations, updates) = watch::channel(Some(generation()));
    let task = tokio::spawn(lanes.run(
        port,
        instance("process-one"),
        run(vec![producer.identity().unwrap()]),
        updates,
        Duration::from_secs(5),
    ));
    next(&mut announced).await;
    let body = "x".repeat(2500);
    assert!(publish(&producer, "lifecycle", &body));
    let original = next(&mut sent).await;
    // The first record owns queue credit through its remote acknowledgement.
    assert!(!publish(&producer, "lifecycle", &body));
    gate.add_permits(2);
    let gap = next(&mut sent).await;
    let envelope: Value = serde_json::from_slice(&gap.1).unwrap();
    assert!(gap.0 == original.0, "gap must preserve the original source");
    assert_eq!(envelope["schema_version"], OBSERVATION_GAP_HEARTBEAT_SCHEMA);
    assert_eq!(envelope["loss_watermark"]["first_sequence"], 2);
    assert_eq!(envelope["loss_watermark"]["last_sequence"], 2);
    drain(producer).await;
    drop(generations);
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabled_content_sends_no_body_while_lifecycle_continues() {
    let (sink, lanes) = lanes(false);
    let content = producer("conversation_content", sink.clone());
    let lifecycle = producer("lifecycle", sink);
    let (announcements, mut announced) = mpsc::unbounded_channel();
    let (attempts, mut sent) = mpsc::unbounded_channel();
    let port = Arc::new(TestPort {
        first: FirstAttempt::Success,
        count: AtomicUsize::new(0),
        assignments: Mutex::new(Vec::new()),
        gate: None,
        announcements,
        attempts,
    });
    let (generations, updates) = watch::channel(Some(generation()));
    let task = tokio::spawn(lanes.run(
        port,
        instance("process-one"),
        run(vec![
            lifecycle.identity().unwrap(),
            content.identity().unwrap(),
        ]),
        updates,
        Duration::from_secs(5),
    ));
    next(&mut announced).await;
    assert!(publish(
        &content,
        "conversation_content",
        "private-body-sentinel"
    ));
    drain(content).await;
    assert!(sent.try_recv().is_err());
    assert!(publish(&lifecycle, "lifecycle", "request accepted"));
    let delivered = next(&mut sent).await;
    let envelope: Value = serde_json::from_slice(&delivered.1).unwrap();
    assert_eq!(envelope["channel"], "lifecycle");
    assert!(
        !String::from_utf8(delivered.1)
            .unwrap()
            .contains("private-body-sentinel")
    );
    drain(lifecycle).await;
    drop(generations);
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_new_process_announces_streams_and_uncertain_tail() {
    for process_epoch in ["process-one", "process-two"] {
        let (sink, lanes) = lanes(true);
        let producer = producer_for_process("lifecycle", sink, process_epoch);
        assert!(producer.bind_tier2_scope("workspace", "control-epoch"));
        let expected = producer.identity().unwrap();
        let (announcements, mut announced) = mpsc::unbounded_channel();
        let (attempts, mut sent) = mpsc::unbounded_channel();
        let port = Arc::new(TestPort {
            first: FirstAttempt::Success,
            count: AtomicUsize::new(0),
            assignments: Mutex::new(Vec::new()),
            gate: None,
            announcements,
            attempts,
        });
        let (generations, updates) = watch::channel(Some(generation()));
        let task = tokio::spawn(lanes.run(
            port,
            instance(process_epoch),
            run(vec![expected.clone()]),
            updates,
            Duration::from_secs(5),
        ));
        let announcement = next(&mut announced).await;
        assert_eq!(announcement.process_epoch, process_epoch);
        assert_eq!(announcement.streams, vec![expected]);
        assert_eq!(announcement.streams[0].producer_epoch, process_epoch);
        assert!(announcement.possible_tail_gap);
        assert!(sent.try_recv().is_err());
        assert!(publish(
            &producer,
            "lifecycle",
            "first request after startup"
        ));
        let (_, bytes) = next(&mut sent).await;
        let envelope: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(envelope["sequence"], 1);
        assert_eq!(envelope["producer"]["producer_epoch"], process_epoch);
        assert_eq!(envelope["loss_watermark"], Value::Null);
        drain(producer).await;
        drop(generations);
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn epoch_replacement_cancels_unconfirmed_data_without_retagging() {
    let (sink, lanes) = lanes(true);
    let retired = sink.retired.clone();
    let old_lifecycle = producer_for_process("lifecycle", sink.clone(), "old-producer-epoch");
    let old_content =
        producer_for_process("conversation_content", sink.clone(), "old-producer-epoch");
    let replacement = Arc::new(WalBundleVersion {
        workspace_id: "workspace".into(),
        control_epoch: "replacement-epoch".into(),
        bundle_revision: 8,
        bundle_sha256: vec![8; 32],
    });
    let new_lifecycle = producer_for_process("lifecycle", sink.clone(), "new-producer-epoch")
        .in_bundle(Some(replacement.clone()));
    let new_content = producer_for_process("conversation_content", sink, "new-producer-epoch")
        .in_bundle(Some(replacement.clone()));
    assert!(old_lifecycle.bind_tier2_scope("workspace", "control-epoch"));
    assert!(new_lifecycle.bind_tier2_scope("workspace", "replacement-epoch"));
    let old_streams = vec![
        old_lifecycle.identity().unwrap(),
        old_content.identity().unwrap(),
    ];
    let new_streams = vec![
        new_lifecycle.identity().unwrap(),
        new_content.identity().unwrap(),
    ];
    let old_run = producer_run(old_streams.clone(), &source());
    let new_run = producer_run(new_streams.clone(), &replacement);
    let lookup = move |generation: &ReportGeneration| {
        if generation.workspace_id != "workspace" {
            return None;
        }
        match generation.control_epoch.as_str() {
            "control-epoch" => Some(old_run.clone()),
            "replacement-epoch" => Some(new_run.clone()),
            _ => None,
        }
    };
    let (announcements, mut announced) = mpsc::unbounded_channel();
    let (attempts, mut sent) = mpsc::unbounded_channel();
    let port = Arc::new(TestPort {
        first: FirstAttempt::Timeout,
        count: AtomicUsize::new(0),
        assignments: Mutex::new(Vec::new()),
        gate: None,
        announcements,
        attempts,
    });
    let (generations, updates) = watch::channel(Some(generation()));
    let task = tokio::spawn(lanes.run(
        port,
        instance("process-one"),
        lookup,
        updates,
        Duration::from_secs(5),
    ));
    let original_announcement = next(&mut announced).await;
    assert_eq!(original_announcement.control_epoch, "control-epoch");
    assert_eq!(original_announcement.streams, old_streams);
    assert!(publish(
        &old_lifecycle,
        "lifecycle",
        "unconfirmed old request"
    ));
    let old = next(&mut sent).await;
    generations
        .send(Some(ReportGeneration {
            workspace_id: "workspace".into(),
            control_epoch: "replacement-epoch".into(),
        }))
        .unwrap();
    let replacement_announcement = next(&mut announced).await;
    assert_eq!(replacement_announcement.control_epoch, "replacement-epoch");
    assert_eq!(replacement_announcement.streams, new_streams);
    drain(old_lifecycle.clone()).await;
    assert_eq!(retired.load(Ordering::Relaxed), 1);
    assert!(sent.try_recv().is_err());

    assert!(publish(&new_lifecycle, "lifecycle", "new request"));
    let new = next(&mut sent).await;
    assert_eq!(old.0.control_epoch, "control-epoch");
    assert_eq!(new.0.control_epoch, "replacement-epoch");
    let envelope: Value = serde_json::from_slice(&new.1).unwrap();
    assert_eq!(envelope["sequence"], 1);
    assert_eq!(envelope["producer"]["producer_epoch"], "new-producer-epoch");
    assert_eq!(envelope["body"], "new request");
    assert_eq!(envelope["loss_watermark"], Value::Null);
    drain(new_lifecycle).await;
    assert!(sent.try_recv().is_err());
    drop((old_lifecycle, old_content, new_content));
    drop(generations);
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
}

struct BatchAttempt {
    payloads: Vec<Vec<u8>>,
    reply: oneshot::Sender<Result<Vec<Tier2Feedback>, Tier2BatchError>>,
}

impl BatchAttempt {
    fn sequences(&self) -> Vec<u64> {
        self.payloads
            .iter()
            .map(|payload| {
                let envelope: Value = serde_json::from_slice(payload).unwrap();
                assert!(matches!(
                    envelope["schema_version"].as_str().unwrap(),
                    LIFECYCLE_FACT_SCHEMA | CONVERSATION_CONTENT_SCHEMA
                ));
                assert_eq!(envelope["loss_watermark"], Value::Null);
                envelope["sequence"].as_u64().unwrap()
            })
            .collect()
    }

    fn acknowledge(self, identity: &ObservationFeedbackIdentityV1) {
        let feedback = self
            .sequences()
            .into_iter()
            .map(|sequence| Ok(batch_ack(identity, sequence)))
            .collect();
        self.reply.send(Ok(feedback)).unwrap();
    }
}

fn batch_ack(identity: &ObservationFeedbackIdentityV1, sequence: u64) -> ObservationAck {
    ObservationAck {
        schema_version: OBSERVATION_ACK_SCHEMA.into(),
        identity: identity.clone(),
        highest_contiguous_sequence: sequence,
        highest_accounted_sequence: sequence,
        content_acknowledgement: None,
    }
}

struct BatchPort(mpsc::UnboundedSender<BatchAttempt>);

#[async_trait]
impl Tier2ReportPort for BatchPort {
    async fn announce(
        &self,
        _: &InstanceIdentity,
        _: &ReportGeneration,
        _: &Tier2ProducerRun,
    ) -> Result<(), Tier2Unavailable> {
        Ok(())
    }

    async fn send(
        &self,
        _: &InstanceIdentity,
        _: &BundleVersion,
        _: &[u8],
    ) -> Result<Tier2Feedback, Tier2Unavailable> {
        panic!("expected a batch RPC")
    }

    async fn send_batch(
        &self,
        _: &InstanceIdentity,
        source: &BundleVersion,
        payloads: &[&[u8]],
    ) -> Result<Vec<Tier2Feedback>, Tier2BatchError> {
        assert_eq!(source.control_epoch, generation().control_epoch);
        assert_eq!(source.bundle_revision, 7);
        let (reply, response) = oneshot::channel();
        self.0
            .send(BatchAttempt {
                payloads: payloads.iter().map(|payload| payload.to_vec()).collect(),
                reply,
            })
            .unwrap();
        response.await.map_err(|_| Tier2Unavailable)?
    }
}

struct Burst {
    producer: ChannelProducer,
    identity: ObservationFeedbackIdentityV1,
    attempts: mpsc::UnboundedReceiver<BatchAttempt>,
    generations: watch::Sender<Option<ReportGeneration>>,
    retired: Arc<AtomicU64>,
    task: tokio::task::JoinHandle<()>,
}

impl Burst {
    async fn start() -> Self {
        Self::start_with_recovery(BATCH_CAP_RECOVERY_INTERVAL).await
    }

    async fn start_with_recovery(cap_recovery_interval: Duration) -> Self {
        Self::start_on_channel("lifecycle", cap_recovery_interval).await
    }

    async fn start_on_channel(channel: &'static str, cap_recovery_interval: Duration) -> Self {
        let (sink, mut lanes) = lanes(true);
        lanes.cap_recovery_interval = cap_recovery_interval;
        let retired = sink.retired.clone();
        let producer = producer_with_capacity(channel, sink, "producer-epoch", 16 * 1024);
        if channel == "lifecycle" {
            assert!(producer.bind_tier2_scope("workspace", "control-epoch"));
        }
        let identity = producer.identity().unwrap();
        let old_run = producer_run(vec![identity.clone()], &source());
        let replacement = WalBundleVersion {
            control_epoch: "replacement".into(),
            ..(*source()).clone()
        };
        let new_run = producer_run(Vec::new(), &replacement);
        let lookup = move |generation: &ReportGeneration| match generation.control_epoch.as_str() {
            "control-epoch" => Some(old_run.clone()),
            "replacement" => Some(new_run.clone()),
            _ => None,
        };
        let (calls, mut attempts) = mpsc::unbounded_channel();
        let (generations, updates) = watch::channel(Some(generation()));
        let task = tokio::spawn(lanes.run(
            Arc::new(BatchPort(calls)),
            instance("process-one"),
            lookup,
            updates,
            Duration::from_secs(5),
        ));
        let enqueue = |body: &str| {
            if channel == "lifecycle" {
                publish(&producer, channel, body)
            } else {
                producer.publish_with_credit(None, None, 0, |producer, sequence, loss| {
                    json!({
                        "schema_version": CONVERSATION_CONTENT_SCHEMA,
                        "schema_digest": CONVERSATION_CONTENT_PORT_DIGEST,
                        "channel": channel, "producer": producer, "sequence": sequence,
                        "event_id": format!("content-event-{sequence}"),
                        "correlation": {
                            "workspace_id": "workspace", "conversation_id": "session",
                            "session_scope": "conversation", "correlation_provenance": "agent_supplied",
                            "request_id": format!("request-{sequence}"), "turn_id": "turn"
                        },
                        "direction": "request_input", "phase": "append", "fork_id": "input",
                        "message_instance_id": "message", "message_role": "user",
                        "message_ordinal": 0, "part_ordinal": 0, "chunk_ordinal": 0,
                        "content_id": "content", "content_kind": "text",
                        "content_blob_digest": format!("blob-{}", "11".repeat(32)),
                        "canonical_media_type": "text/plain", "canonical_bytes_base64": "YWJj",
                        "loss_watermark": loss, "occurred_at_unix_nanos": sequence
                    })
                })
            }
        };
        assert!(enqueue("first record"));
        let first = next(&mut attempts).await;
        assert_eq!(first.sequences(), [1]);
        for _ in 2..=7 {
            assert!(enqueue("response_frame_accepted"));
        }
        first.acknowledge(&identity);
        Self {
            producer,
            identity,
            attempts,
            generations,
            retired,
            task,
        }
    }

    async fn finish(self, retired: u64) {
        drain(self.producer).await;
        assert_eq!(self.retired.load(Ordering::Relaxed), retired);
        assert!(self.attempts.is_empty());
        drop(self.generations);
        timeout(Duration::from_secs(5), self.task)
            .await
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn large_lifecycle_backlog_replays_in_order_and_leaves_content_lane_available() {
    let (sink, lanes) = lanes(true);
    let lifecycle = producer_with_capacity("lifecycle", sink.clone(), "streaming", 512 * 1024);
    let content = producer_for_process("conversation_content", sink, "content");
    assert!(lifecycle.bind_tier2_scope("workspace", "control-epoch"));
    let lifecycle_id = lifecycle.identity().unwrap();
    let content_id = content.identity().unwrap();
    let (calls, mut attempts) = mpsc::unbounded_channel();
    let (generations, updates) = watch::channel(Some(generation()));
    let task = tokio::spawn(lanes.run(
        Arc::new(BatchPort(calls)),
        instance("process-one"),
        run(vec![lifecycle_id.clone(), content_id.clone()]),
        updates,
        Duration::from_secs(5),
    ));

    assert!(publish(&lifecycle, "lifecycle", "accepted"));
    let held = next(&mut attempts).await;
    assert_eq!(held.sequences(), [1]);
    for _ in 2..=200 {
        assert!(publish(&lifecycle, "lifecycle", "response frame accepted"));
    }
    // Tier2Lanes does not make Content wait for the held lifecycle receipt.
    assert!(publish(
        &content,
        "conversation_content",
        "independent content lane"
    ));
    let content_call = next(&mut attempts).await;
    assert_eq!(content_call.sequences(), [1]);
    let payload: Value = serde_json::from_slice(&content_call.payloads[0]).unwrap();
    assert_eq!(payload["channel"], "conversation_content");
    content_call.acknowledge(&content_id);
    drain(content).await;
    assert_eq!(
        lifecycle.drain(Duration::ZERO),
        Err(super::super::ObservationError::Unavailable)
    );
    held.acknowledge(&lifecycle_id);

    let first_batch = next(&mut attempts).await;
    assert_eq!(first_batch.sequences(), (2..=129).collect::<Vec<_>>());
    first_batch
        .reply
        .send(Err(Tier2Unavailable.into()))
        .unwrap();
    let replay = next(&mut attempts).await;
    assert_eq!(replay.payloads, first_batch.payloads);
    replay.acknowledge(&lifecycle_id);
    let last_batch = next(&mut attempts).await;
    assert_eq!(last_batch.sequences(), (130..=200).collect::<Vec<_>>());
    last_batch.acknowledge(&lifecycle_id);

    drain(lifecycle.clone()).await;
    let stats = lifecycle.lifecycle_queue_snapshot().unwrap();
    assert_eq!(stats.enqueued, 200);
    assert_eq!(stats.data_dropped, 0);
    assert_eq!(stats.queued_bytes, 0);
    assert!(attempts.is_empty());
    drop(generations);
    timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn lifecycle_burst_is_drained_in_one_batch() {
    let mut burst = Burst::start().await;
    let batch = next(&mut burst.attempts).await;
    assert_eq!(batch.sequences(), [2, 3, 4, 5, 6, 7]);
    batch.acknowledge(&burst.identity);
    burst.finish(0).await;
}

#[tokio::test]
async fn legacy_record_budget_reduces_and_keeps_the_lane_cap() {
    let mut burst = Burst::start().await;
    for expected in [&[2, 3, 4, 5, 6, 7][..], &[2, 3, 4]] {
        let batch = next(&mut burst.attempts).await;
        assert_eq!(batch.sequences().as_slice(), expected);
        batch
            .reply
            .send(Err(Tier2BatchError::RecordBudgetExceeded))
            .unwrap();
    }
    for sequence in 2..=7 {
        let batch = next(&mut burst.attempts).await;
        assert_eq!(batch.sequences(), [sequence]);
        batch.acknowledge(&burst.identity);
    }
    burst.finish(0).await;
}

#[tokio::test]
async fn byte_budget_splits_only_the_oversized_batch_without_pinning_lane_cap() {
    let mut burst = Burst::start().await;
    let first = next(&mut burst.attempts).await;
    assert_eq!(first.sequences(), [2, 3, 4, 5, 6, 7]);
    first
        .reply
        .send(Err(Tier2BatchError::ByteBudgetExceeded))
        .unwrap();
    let head = next(&mut burst.attempts).await;
    assert_eq!(head.sequences(), [2, 3, 4]);
    head.acknowledge(&burst.identity);
    let tail = next(&mut burst.attempts).await;
    assert_eq!(tail.sequences(), [5, 6, 7]);
    for _ in 8..=13 {
        assert!(publish(
            &burst.producer,
            "lifecycle",
            "response_frame_accepted"
        ));
    }
    tail.acknowledge(&burst.identity);
    let next_burst = next(&mut burst.attempts).await;
    assert_eq!(next_burst.sequences(), [8, 9, 10, 11, 12, 13]);
    next_burst.acknowledge(&burst.identity);
    burst.finish(0).await;
}

#[tokio::test]
async fn record_budget_recovers_after_cooldown_when_receiver_limit_increases() {
    let mut burst = Burst::start_with_recovery(Duration::from_millis(20)).await;
    for expected in [&[2, 3, 4, 5, 6, 7][..], &[2, 3, 4]] {
        let batch = next(&mut burst.attempts).await;
        assert_eq!(batch.sequences().as_slice(), expected);
        batch
            .reply
            .send(Err(Tier2BatchError::RecordBudgetExceeded))
            .unwrap();
    }
    for sequence in 2..=7 {
        let batch = next(&mut burst.attempts).await;
        assert_eq!(batch.sequences(), [sequence]);
        batch.acknowledge(&burst.identity);
    }
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(publish(&burst.producer, "lifecycle", "gate"));
    let gate = next(&mut burst.attempts).await;
    assert_eq!(gate.sequences(), [8]);
    for _ in 9..=14 {
        assert!(publish(
            &burst.producer,
            "lifecycle",
            "response_frame_accepted"
        ));
    }
    gate.acknowledge(&burst.identity);
    let probed_two = next(&mut burst.attempts).await;
    assert_eq!(probed_two.sequences(), [9, 10]);
    probed_two.acknowledge(&burst.identity);
    let probed_four = next(&mut burst.attempts).await;
    assert_eq!(probed_four.sequences(), [11, 12, 13, 14]);
    probed_four.acknowledge(&burst.identity);
    burst.finish(0).await;
}

#[tokio::test]
async fn mid_batch_retryable_nack_preserves_the_unattempted_suffix() {
    let mut burst = Burst::start().await;
    let batch = next(&mut burst.attempts).await;
    assert_eq!(batch.sequences(), [2, 3, 4, 5, 6, 7]);
    batch
        .reply
        .send(Ok(vec![
            Ok(batch_ack(&burst.identity, 2)),
            Err(Box::new(ObservationNackV1 {
                schema_version: OBSERVATION_NACK_SCHEMA.into(),
                identity: burst.identity.clone(),
                rejected_sequence: 3,
                expected_sequence: 3,
                retryable: true,
                detail: ObservationNackDetailV1::MissingPrerequisite {
                    prerequisite_sequence: 1,
                    prerequisite_event_id: None,
                },
            })),
        ]))
        .unwrap();
    let retry = next(&mut burst.attempts).await;
    assert_eq!(retry.payloads, batch.payloads[1..]);
    retry.acknowledge(&burst.identity);
    burst.finish(0).await;
}

#[tokio::test]
async fn retained_capacity_nack_accounts_only_failed_content_before_delivering_suffix() {
    let mut burst =
        Burst::start_on_channel("conversation_content", BATCH_CAP_RECOVERY_INTERVAL).await;
    let batch = next(&mut burst.attempts).await;
    assert_eq!(batch.sequences(), [2, 3, 4, 5, 6, 7]);
    batch.reply.send(Err(Tier2Unavailable.into())).unwrap();
    let replay = next(&mut burst.attempts).await;
    assert_eq!(replay.payloads, batch.payloads);
    replay
        .reply
        .send(Ok(vec![
            Ok(batch_ack(&burst.identity, 2)),
            Err(Box::new(ObservationNackV1 {
                schema_version: OBSERVATION_NACK_SCHEMA.into(),
                identity: burst.identity.clone(),
                rejected_sequence: 3,
                expected_sequence: 3,
                retryable: false,
                detail: ObservationNackDetailV1::InvalidEnvelope {
                    violation: ObservationEnvelopeViolationV1::InvalidFieldValue,
                    field: Some("retained_capacity".into()),
                },
            })),
        ]))
        .unwrap();

    let gap = next(&mut burst.attempts).await;
    assert_eq!(gap.payloads.len(), 1);
    let heartbeat: Value = serde_json::from_slice(&gap.payloads[0]).unwrap();
    assert_eq!(
        heartbeat["schema_version"],
        OBSERVATION_GAP_HEARTBEAT_SCHEMA
    );
    assert_eq!(heartbeat["sequence"], 3);
    assert_eq!(
        heartbeat["loss_watermark"],
        json!({"first_sequence": 3, "last_sequence": 3, "reason": "sink_nack"})
    );
    gap.reply.send(Err(Tier2Unavailable.into())).unwrap();
    let recovered_gap = next(&mut burst.attempts).await;
    assert_eq!(recovered_gap.payloads, gap.payloads);
    recovered_gap
        .reply
        .send(Ok(vec![Ok(ObservationAck {
            highest_contiguous_sequence: 2,
            ..batch_ack(&burst.identity, 3)
        })]))
        .unwrap();

    let suffix = next(&mut burst.attempts).await;
    assert_eq!(suffix.payloads, batch.payloads[2..]);
    let receipts = (4..=7)
        .map(|sequence| {
            Ok(ObservationAck {
                highest_contiguous_sequence: 2,
                ..batch_ack(&burst.identity, sequence)
            })
        })
        .collect();
    suffix.reply.send(Ok(receipts)).unwrap();
    burst.finish(0).await;
}

#[tokio::test]
async fn short_or_mismatched_ack_retries_the_identical_batch() {
    let mut burst = Burst::start().await;
    let mut attempt = next(&mut burst.attempts).await;
    for sequences in [&[2, 3][..], &[2, 3, 4, 6, 5, 7]] {
        let feedback = sequences
            .iter()
            .map(|sequence| Ok(batch_ack(&burst.identity, *sequence)))
            .collect();
        attempt.reply.send(Ok(feedback)).unwrap();
        let retry = next(&mut burst.attempts).await;
        assert_eq!(retry.payloads, attempt.payloads);
        attempt = retry;
    }
    attempt.acknowledge(&burst.identity);
    burst.finish(0).await;
}

#[tokio::test]
async fn shutdown_or_epoch_replacement_retires_the_unconfirmed_batch() {
    for replace_epoch in [false, true] {
        let mut burst = Burst::start().await;
        let batch = next(&mut burst.attempts).await;
        assert_eq!(batch.sequences(), [2, 3, 4, 5, 6, 7]);
        if replace_epoch {
            burst
                .generations
                .send(Some(ReportGeneration {
                    control_epoch: "replacement".into(),
                    ..generation()
                }))
                .unwrap();
            burst.finish(6).await;
        } else {
            drop(burst.generations);
            drain(burst.producer).await;
            assert_eq!(burst.retired.load(Ordering::Relaxed), 6);
            assert!(burst.attempts.is_empty());
            timeout(Duration::from_secs(5), burst.task)
                .await
                .unwrap()
                .unwrap();
        }
        assert!(batch.reply.is_closed());
    }
}
