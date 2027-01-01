use super::super::direct_usage::{ReportGeneration, ReporterDrain};
use super::*;
use async_trait::async_trait;
use hiroute_control_protocol::v1::{BundleVersion, ReportUsageBatchResponse, UsageStream};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};

fn usage(sequence: u64, bytes: usize) -> UsageRecord {
    UsageRecord {
        producer_epoch: "p".into(),
        stream: UsageStream::ExecutionFact as i32,
        sequence,
        event_id: format!("e{sequence}"),
        request_id: "r".into(),
        bundle_version: Some(BundleVersion {
            workspace_id: "w".into(),
            control_epoch: "c".into(),
            bundle_revision: 1,
            bundle_sha256: vec![1; 32],
        }),
        envelope_schema: "s".into(),
        envelope: vec![42; bytes],
        envelope_sha256: vec![2; 32],
    }
}

#[test]
fn protobuf_encoding_matches_frozen_usage_record_vector() {
    let record = UsageRecord {
        producer_epoch: "p".into(),
        stream: 1,
        sequence: 150,
        event_id: "e".into(),
        request_id: "r".into(),
        bundle_version: Some(BundleVersion {
            workspace_id: "w".into(),
            control_epoch: "c".into(),
            bundle_revision: 1,
            bundle_sha256: vec![1, 2],
        }),
        envelope_schema: "s".into(),
        envelope: vec![3],
        envelope_sha256: vec![4],
    };
    // Frozen bytes from protoc --encode=hiroute.control.v1.UsageRecord.
    let expected = [
        10, 1, 112, 16, 1, 24, 150, 1, 34, 1, 101, 42, 1, 114, 50, 12, 10, 1, 119, 18, 1, 99, 24,
        1, 34, 2, 1, 2, 58, 1, 115, 66, 1, 3, 74, 1, 4,
    ];
    assert_eq!(record::encode(&record), expected);
    assert_eq!(
        record::batch_id("w", "c", &[record]),
        "57f90becd0a6934616c881da65788357f2909002d5fee050f70c97e02977c783",
    );
    assert_eq!(record::encode(&UsageRecord::default()), Vec::<u8>::new());
}

#[test]
fn batch_digest_commits_to_scope_content_and_order() {
    let first = usage(1, 10);
    let second = usage(2, 20);
    let original = record::batch_id("w", "c", &[first.clone(), second.clone()]);
    assert_eq!(original.len(), 64);
    assert!(
        original
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    );
    assert_eq!(
        original,
        record::batch_id("w", "c", &[first.clone(), second.clone()])
    );
    assert_ne!(
        original,
        record::batch_id("w", "c", &[second.clone(), first.clone()])
    );
    assert_ne!(original, record::batch_id("other", "c", &[first, second]));
}

#[test]
fn batches_seal_at_32_records_and_preserve_large_single_record() {
    let buffer = DirectUsageBuffer::default();
    for sequence in 1..=33 {
        buffer.enqueue_usage(usage(sequence, 10));
    }
    let state = buffer.state.lock().unwrap();
    assert_eq!(state.batches.len(), 2);
    assert_eq!(state.batches[0].batch.records.len(), 32);
    assert_eq!(state.batches[1].batch.records.len(), 1);
    drop(state);
    let large = DirectUsageBuffer::default();
    large.enqueue_usage(usage(1, BATCH_BYTES_LIMIT + 1));
    large.enqueue_usage(usage(2, 1));
    let state = large.state.lock().unwrap();
    assert_eq!(state.batches.len(), 2);
    assert_eq!(state.batches[0].batch.records.len(), 1);
}

#[test]
fn full_batch_drains_and_releases_retained_accounting() {
    let buffer = DirectUsageBuffer::default();
    for sequence in 1..=BATCH_RECORD_LIMIT as u64 {
        buffer.enqueue_usage(usage(sequence, 10));
    }

    assert_eq!(buffer.pending_records(), BATCH_RECORD_LIMIT);
    assert_eq!(buffer.metrics.queue_batches(), 1);
    assert_eq!(
        buffer.metrics.queue_bytes(),
        buffer.state.lock().unwrap().bytes
    );

    let batch = buffer
        .next_batch("w", "c")
        .expect("full batch is available");
    assert_eq!(batch.records.len(), BATCH_RECORD_LIMIT);
    buffer.settle(batch.id, true);
    assert_eq!(buffer.pending_records(), 0);
    assert_eq!(buffer.metrics.queue_bytes(), 0);
    assert_eq!(buffer.state.lock().unwrap().bytes, 0);
    assert!(buffer.is_empty());

    let discarded = DirectUsageBuffer::default();
    for sequence in 1..=BATCH_RECORD_LIMIT as u64 {
        discarded.enqueue_usage(usage(sequence, 10));
    }
    assert_eq!(discarded.discard_pending(), BATCH_RECORD_LIMIT);
    assert_eq!(discarded.pending_records(), 0);
    assert_eq!(discarded.metrics.queue_bytes(), 0);
    assert_eq!(discarded.state.lock().unwrap().bytes, 0);
    assert!(discarded.is_empty());
}

#[test]
fn oldest_batches_are_evicted_to_enforce_both_limits() {
    let buffer = DirectUsageBuffer::new(DEFAULT_MAX_BYTES, 2);
    for sequence in 1..=3 {
        buffer.enqueue_usage(usage(sequence, BATCH_BYTES_LIMIT));
    }
    assert_eq!(buffer.metrics.queue_batches(), 2);
    assert_eq!(buffer.metrics.dropped_total(), 1);
    assert_eq!(
        buffer.state.lock().unwrap().batches[0].batch.records[0].sequence,
        2
    );
    let bytes = DirectUsageBuffer::new(1024, 4096);
    bytes.enqueue_usage(usage(1, 4096));
    assert_eq!(bytes.metrics.queue_bytes(), 0);
    assert_eq!(bytes.metrics.dropped_total(), 1);
    let default = DirectUsageBuffer::default();
    assert_eq!(default.max_bytes, 33_554_432);
    assert_eq!(default.max_batches, 4096);
}

#[test]
fn contended_enqueue_stages_without_loss_and_preserves_fifo() {
    let buffer = DirectUsageBuffer::default();
    buffer.enqueue_usage(usage(1, 10));
    let guard = buffer.state.lock().unwrap();
    buffer.enqueue_usage(usage(2, 10));
    assert_eq!(buffer.metrics.dropped_total(), 0);
    assert_eq!(buffer.pending_records(), 2);
    assert!(!buffer.is_empty());
    drop(guard);
    buffer.enqueue_usage(usage(3, 10));
    let batch = buffer.next_batch("w", "c").unwrap();
    assert_eq!(
        batch.records.iter().map(|r| r.sequence).collect::<Vec<_>>(),
        [1, 2, 3]
    );
    buffer.settle(batch.id, true);
    assert_eq!(buffer.metrics.queue_bytes(), 0);
    assert!(buffer.is_empty());
}

#[test]
fn contended_ingress_shares_the_byte_budget_and_shutdown_fence() {
    let record = usage(1, 10);
    let charge = batch_header_bytes(&"w".into(), &"c".into())
        + std::mem::size_of::<UsageRecord>()
        + record::heap_bytes(&record);
    let buffer = DirectUsageBuffer::new(charge * 2, 4096);
    let guard = buffer.state.lock().unwrap();
    for sequence in 1..=3 {
        buffer.enqueue_usage(usage(sequence, 10));
    }
    assert_eq!(buffer.pending_records(), 2);
    assert_eq!(buffer.metrics.queue_bytes(), charge * 2);
    assert_eq!(buffer.metrics.dropped_total(), 1);
    drop(guard);
    assert_eq!(buffer.discard_pending(), 2);
    assert_eq!(buffer.metrics.queue_bytes(), 0);
    assert_eq!(buffer.metrics.queue_batches(), 0);
    buffer.enqueue_usage(usage(4, 10));
    assert_eq!(buffer.pending_records(), 0);
    assert_eq!(buffer.metrics.queue_bytes(), 0);
    assert_eq!(buffer.metrics.dropped_total(), 4);
}

#[test]
fn concurrent_producers_keep_every_record_below_capacity() {
    let buffer = Arc::new(DirectUsageBuffer::default());
    std::thread::scope(|threads| {
        for producer in 0..8 {
            let buffer = buffer.clone();
            threads.spawn(move || {
                for item in 0..128 {
                    buffer.enqueue_usage(usage(producer * 128 + item + 1, 10));
                }
            });
        }
    });
    assert_eq!(buffer.metrics.dropped_total(), 0);
    assert_eq!(buffer.pending_records(), 1024);
    let mut sequences = std::collections::BTreeSet::new();
    while let Some(batch) = buffer.next_batch("w", "c") {
        for record in &batch.records {
            assert!(sequences.insert(record.sequence));
        }
        buffer.settle(batch.id, true);
    }
    assert_eq!(sequences.len(), 1024);
    assert_eq!(buffer.metrics.queue_bytes(), 0);
    assert!(buffer.is_empty());
}

#[test]
fn concurrent_close_accounts_staged_records_once() {
    let buffer = Arc::new(DirectUsageBuffer::default());
    std::thread::scope(|threads| {
        for producer in 0..4 {
            let buffer = buffer.clone();
            threads.spawn(move || {
                for item in 0..128 {
                    buffer.enqueue_usage(usage(producer * 128 + item + 1, 10));
                }
            });
        }
        buffer.discard_pending();
    });
    assert_eq!(buffer.pending_records(), 0);
    assert_eq!(buffer.metrics.queue_bytes(), 0);
    assert_eq!(buffer.metrics.queue_batches(), 0);
    assert_eq!(buffer.metrics.dropped_total(), 512);
}

#[tokio::test]
async fn bounded_drain_wakes_reporter_for_a_later_epoch() {
    let buffer = Arc::new(DirectUsageBuffer::default());
    let guard = buffer.state.lock().unwrap();
    for sequence in 1..=32 {
        let mut old = usage(sequence, 10);
        old.bundle_version.as_mut().unwrap().control_epoch = "old".into();
        buffer.enqueue_usage(old);
    }
    buffer.enqueue_usage(usage(33, 10));
    drop(guard);
    // Consume the coalesced producer notification before the bounded drain.
    buffer.wake.notified().await;
    assert!(buffer.next_batch("w", "c").is_none());
    tokio::time::timeout(Duration::from_secs(1), buffer.wake.notified())
        .await
        .unwrap();
    let batch = buffer.next_batch("w", "c").unwrap();
    assert_eq!(batch.records[0].sequence, 33);
}

#[test]
fn shutdown_joins_an_enqueue_that_already_reserved_channel_capacity() {
    let buffer = Arc::new(DirectUsageBuffer::default());
    let admission = buffer.admission.read().unwrap();
    let permit = buffer.incoming.try_reserve().unwrap();
    let usage = usage(1, 10);
    let wire_bytes = record::encode(&usage).len();
    let charge = batch_header_bytes(&"w".into(), &"c".into())
        + std::mem::size_of::<UsageRecord>()
        + record::heap_bytes(&usage);
    assert!(buffer.reserve(charge));
    buffer.retained_records.fetch_add(1, Ordering::AcqRel);
    let pending = PendingUsage {
        usage,
        wire_bytes,
        memory_bytes: charge,
        created_at: Instant::now(),
    };
    buffer.metrics.stage(pending.created_at);
    let (started, receive) = std::sync::mpsc::channel();
    let closing = {
        let buffer = buffer.clone();
        std::thread::spawn(move || {
            started.send(()).unwrap();
            buffer.discard_pending()
        })
    };
    receive.recv().unwrap();
    permit.send(pending);
    drop(admission);
    assert_eq!(closing.join().unwrap(), 1);
    assert_eq!(buffer.pending_records(), 0);
    assert_eq!(buffer.metrics.queue_bytes(), 0);
    assert_eq!(buffer.metrics.dropped_total(), 1);
}

#[test]
fn metrics_render_gauges_counters_and_drop_units() {
    let buffer = DirectUsageBuffer::new(1024, 1);
    buffer.enqueue_usage(usage(1, 10));
    let rendered = buffer.metrics().render_prometheus();
    for name in [
        "hiroute_usage_queue_batches 1",
        "hiroute_usage_queue_bytes",
        "hiroute_usage_oldest_batch_age_seconds",
        "hiroute_usage_retries_total 0",
        "hiroute_usage_rejected_total 0",
        "hiroute_usage_dropped_total{unit=\"records\"}",
        "hiroute_usage_dropped_total{unit=\"batches\"}",
        "hiroute_usage_last_ack_timestamp_seconds 0",
    ] {
        assert!(rendered.contains(name), "missing {name}");
    }
    assert_eq!(buffer.discard_pending(), 1);
    assert_eq!(buffer.metrics.dropped_total(), 1);
    assert_eq!(buffer.metrics.queue_bytes(), 0);
}

struct Call {
    request: ReportUsageBatchRequest,
    reply: oneshot::Sender<Result<ReportUsageBatchResponse, ReportErrorKind>>,
}
struct ControlledPort(mpsc::UnboundedSender<Call>);
#[async_trait]
impl DirectUsageReportPort for ControlledPort {
    async fn report_direct_usage_batch(
        &self,
        request: ReportUsageBatchRequest,
    ) -> Result<ReportUsageBatchResponse, ReportErrorKind> {
        let (reply, receive) = oneshot::channel();
        self.0
            .send(Call { request, reply })
            .map_err(|_| ReportErrorKind::Retryable)?;
        receive.await.map_err(|_| ReportErrorKind::Retryable)?
    }
}

type Session = (
    watch::Sender<Option<ReportGeneration>>,
    mpsc::UnboundedReceiver<Call>,
    tokio::task::JoinHandle<Result<(), super::super::direct_usage::ReportUnavailable>>,
);
fn start(buffer: Arc<DirectUsageBuffer>, drain: Arc<ReporterDrain>, active: bool) -> Session {
    let (generation, watch) = watch::channel(active.then(|| ReportGeneration {
        workspace_id: "w".into(),
        control_epoch: "c".into(),
    }));
    let (sender, receiver) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_direct_reporter_with_drain(
        buffer,
        InstanceIdentity::default(),
        watch,
        Arc::new(ControlledPort(sender)),
        drain,
    ));
    (generation, receiver, task)
}
async fn next(calls: &mut mpsc::UnboundedReceiver<Call>) -> Call {
    tokio::time::timeout(Duration::from_secs(3), calls.recv())
        .await
        .unwrap()
        .unwrap()
}
fn acknowledge(call: Call) {
    let receipt = ReportUsageBatchResponse {
        control_epoch: call.request.control_epoch.clone(),
        batch_id: call.request.batch_id.clone(),
        committed: vec![],
    };
    let _ = call.reply.send(Ok(receipt));
}
async fn empty(buffer: &DirectUsageBuffer) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while buffer.pending_records() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn lost_ack_retries_frozen_ids_while_new_records_form_another_batch() {
    let buffer = Arc::new(DirectUsageBuffer::default());
    buffer.enqueue_usage(usage(1, 10));
    let (generation, mut calls, task) = start(buffer.clone(), Arc::default(), true);
    let first = next(&mut calls).await;
    let original = first.request.clone();
    buffer.enqueue_usage(usage(2, 10));
    assert_eq!(buffer.metrics.queue_batches(), 2);
    let _ = first.reply.send(Err(ReportErrorKind::Retryable));
    let retry = next(&mut calls).await;
    assert_eq!(retry.request.batch_id, original.batch_id);
    assert!(retry.request.records == original.records);
    acknowledge(retry);
    let healthy = next(&mut calls).await;
    assert_eq!(healthy.request.records[0].event_id, "e2");
    acknowledge(healthy);
    empty(&buffer).await;
    assert_eq!(buffer.metrics.retries_total(), 1);
    drop(generation);
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn rejected_batch_is_discarded_and_following_batch_reports() {
    let buffer = Arc::new(DirectUsageBuffer::default());
    buffer.enqueue_usage(usage(1, BATCH_BYTES_LIMIT));
    buffer.enqueue_usage(usage(2, 1));
    let (generation, mut calls, task) = start(buffer.clone(), Arc::default(), true);
    let first = next(&mut calls).await;
    let _ = first.reply.send(Err(ReportErrorKind::Rejected));
    let healthy = next(&mut calls).await;
    assert_eq!(healthy.request.records[0].event_id, "e2");
    acknowledge(healthy);
    empty(&buffer).await;
    assert_eq!(buffer.metrics.rejected_total(), 1);
    drop(generation);
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn reporter_waits_for_active_scope_and_drain_waits_for_ack() {
    let buffer = Arc::new(DirectUsageBuffer::default());
    buffer.enqueue_usage(usage(1, 10));
    let drain = Arc::new(ReporterDrain::default());
    let (generation, mut calls, task) = start(buffer.clone(), drain.clone(), false);
    assert!(
        tokio::time::timeout(Duration::from_millis(20), calls.recv())
            .await
            .is_err()
    );
    generation.send_replace(Some(ReportGeneration {
        workspace_id: "w".into(),
        control_epoch: "c".into(),
    }));
    let first = next(&mut calls).await;
    let draining = tokio::spawn(async move { drain.drain(Duration::from_secs(2)).await });
    acknowledge(first);
    assert!(draining.await.unwrap());
    assert_eq!(buffer.pending_records(), 0);
    drop(generation);
    task.await.unwrap().unwrap();
}

#[test]
fn oversized_record_preserves_backlog_and_shutdown_closes_admission() {
    let buffer = DirectUsageBuffer::new(4096, 10);
    buffer.enqueue_usage(usage(1, 10));
    buffer.enqueue_usage(usage(2, 8192));
    assert_eq!(buffer.pending_records(), 1);
    assert_eq!(
        buffer.state.lock().unwrap().batches[0].batch.records[0].event_id,
        "e1"
    );
    assert_eq!(buffer.discard_pending(), 1);
    buffer.enqueue_usage(usage(3, 10));
    assert_eq!(buffer.pending_records(), 0);
    assert_eq!(buffer.metrics.dropped_total(), 3);
}

#[test]
fn eviction_preserves_in_flight_batch_after_epoch_change() {
    let buffer = DirectUsageBuffer::new(DEFAULT_MAX_BYTES, 2);
    buffer.enqueue_usage(usage(1, 10));
    let mut current = usage(2, 10);
    current.bundle_version.as_mut().unwrap().control_epoch = "new".into();
    buffer.enqueue_usage(current);
    let reporting = buffer.next_batch("w", "new").unwrap();
    buffer.enqueue_usage(usage(3, BATCH_BYTES_LIMIT));
    let state = buffer.state.lock().unwrap();
    assert!(
        state
            .batches
            .iter()
            .any(|queued| queued.batch.id == reporting.id && queued.in_flight)
    );
    assert_eq!(state.batches.len(), 2);
    assert_eq!(buffer.metrics.dropped_total(), 1);
}

#[test]
fn default_32_mib_limit_absorbs_then_evicts_under_outage() {
    let buffer = DirectUsageBuffer::default();
    for sequence in 1..=140 {
        buffer.enqueue_usage(usage(sequence, BATCH_BYTES_LIMIT));
    }
    assert!(buffer.metrics.queue_bytes() <= DEFAULT_MAX_BYTES);
    assert!(buffer.metrics.queue_batches() > 100);
    assert!(buffer.metrics.dropped_total() > 0);
    assert_eq!(
        buffer.pending_records() as u64 + buffer.metrics.dropped_total(),
        140
    );
}

#[test]
fn production_sink_preserves_request_frozen_bundle_and_event_id() {
    use super::super::RequestBundleVersion;
    use super::super::producer::{ChannelProducer, ObservationProducerIdentity};
    use hiroute_diagnostics::{event::ObservationChannel, runtime::DiagnosticsPort};
    let buffer = Arc::new(DirectUsageBuffer::default());
    let identity = ObservationProducerIdentity {
        channel: Arc::from("native_continuation"),
        component: Arc::from("test"),
        revision: Arc::from("1"),
        producer_id: Arc::from("producer"),
        producer_epoch: Arc::from("epoch"),
        stream_id: Arc::from("stream"),
    };
    let producer = ChannelProducer::new(
        identity,
        4096,
        buffer.clone(),
        Arc::new(Mutex::new(DiagnosticsPort::default())),
        ObservationChannel::Facts,
    )
    .in_bundle(Some(Arc::new(RequestBundleVersion {
        workspace_id: "w".into(),
        control_epoch: "c".into(),
        bundle_revision: 8,
        bundle_sha256: vec![3; 32],
    })));
    producer.publish(|descriptor, sequence, _| serde_json::json!({
        "schema_version":hiroute_domain::NATIVE_CONTINUATION_SCHEMA_V1,
        "workspace_id":"w", "request_id":"request-1", "current_session_id":"session-1", "ids":["session-1"],
        "complete":false, "proof_observation":null, "current_state":null, "invalid_edges":null, "ingress_at_ms":1000,
        "producer_id":descriptor.producer_id,"producer_epoch":descriptor.producer_epoch,"stream_id":descriptor.stream_id,
        "sequence":sequence,"event_id":"frozen-event"
    }));
    producer.flush(Duration::from_secs(1));
    let batch = buffer.next_batch("w", "c").unwrap();
    assert_eq!(batch.records.len(), 1);
    assert_eq!(batch.records[0].event_id, "frozen-event");
    assert_eq!(
        batch.records[0]
            .bundle_version
            .as_ref()
            .unwrap()
            .bundle_revision,
        8
    );
}

#[tokio::test]
async fn producer_queue_loss_is_visible_before_gap_and_direct_reporting_recovers() {
    use super::super::{GatewayObservation, RequestBundleVersion, schema::ProducerDescriptorV1};

    let buffer = Arc::new(DirectUsageBuffer::default());
    let observation = GatewayObservation::with_direct_usage(buffer.clone());
    let bundle = Arc::new(RequestBundleVersion {
        workspace_id: "w".into(),
        control_epoch: "c".into(),
        bundle_revision: 1,
        bundle_sha256: vec![1; 32],
    });
    let native = observation
        .channels
        .native_continuation
        .in_bundle(Some(bundle.clone()));
    let envelope = |descriptor: ProducerDescriptorV1, sequence| {
        serde_json::json!({
            "schema_version": hiroute_domain::NATIVE_CONTINUATION_SCHEMA_V1,
            "workspace_id": "w", "request_id": "r", "current_session_id": "session-1", "ids": ["session-1"],
            "complete": false, "proof_observation": null, "current_state": null, "invalid_edges": null,
            "ingress_at_ms": 1000, "producer_id": descriptor.producer_id,
            "producer_epoch": descriptor.producer_epoch, "stream_id": descriptor.stream_id,
            "sequence": sequence, "event_id": format!("native-{sequence}")
        })
    };
    let oversized = || "x".repeat(512 * 1024);
    let metrics = buffer.metrics();
    let assert_loss = |channel, count| {
        let sample =
            format!("hiroute_usage_producer_dropped_total{{channel=\"{channel}\"}} {count}");
        let rendered = metrics.render_prometheus();
        assert!(
            rendered.lines().any(|line| line == sample),
            "missing {sample}"
        );
    };
    for channel in ["execution_fact", "run_relation", "native_continuation"] {
        assert_loss(channel, 0);
    }
    let (generation, mut calls, task) = start(buffer.clone(), Arc::default(), true);
    let mut retained = 0;
    assert!(!native.publish_with_credit(None, None, 0, |_, _, _| {
        // The earlier record is still building, so later records retain their
        // producer byte credit while the Direct buffer stays empty.
        while native.publish_with_credit(None, None, 0, |producer, sequence, _| {
            envelope(producer, sequence)
        }) {
            retained += 1;
            assert!(retained < 2048, "producer byte limit did not reject input");
        }
        assert!(retained > 0);
        assert_eq!(buffer.pending_records(), 0);
        assert_loss("native_continuation", 1);
        oversized()
    }));
    for producer in [
        &observation.channels.execution,
        &observation.channels.run_relation,
    ] {
        assert!(
            !producer
                .in_bundle(Some(bundle.clone()))
                .publish_with_credit(None, None, 0, |_, _, _| oversized())
        );
    }
    observation
        .drain_execution_facts(Duration::from_secs(3))
        .unwrap();
    assert_eq!(buffer.pending_records(), retained);
    let mut delivered = 0;
    while delivered < retained {
        let call = next(&mut calls).await;
        for record in &call.request.records {
            assert_eq!(record.sequence, delivered as u64 + 2);
            delivered += 1;
        }
        acknowledge(call);
    }
    assert_eq!(delivered, retained);
    empty(&buffer).await;

    assert!(
        native.publish_with_credit(None, None, 0, |producer, sequence, _| {
            envelope(producer, sequence)
        })
    );
    let recovered = next(&mut calls).await;
    assert_eq!(recovered.request.records.len(), 1);
    assert_eq!(recovered.request.records[0].sequence, retained as u64 + 3);
    acknowledge(recovered);
    empty(&buffer).await;
    assert_loss("execution_fact", 1);
    assert_loss("run_relation", 1);
    assert_loss("native_continuation", 2);
    assert_eq!(metrics.dropped_total(), 0);
    assert_eq!(metrics.dropped_batches_total(), 0);
    assert_eq!(metrics.rejected_total(), 0);
    assert_eq!(metrics.retries_total(), 0);
    drop(generation);
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn retries_back_off_exponentially_then_recover() {
    let buffer = Arc::new(DirectUsageBuffer::default());
    buffer.enqueue_usage(usage(1, 10));
    let (generation, mut calls, task) = start(buffer.clone(), Arc::default(), true);
    let first = next(&mut calls).await;
    let first_failed = Instant::now();
    let _ = first.reply.send(Err(ReportErrorKind::Retryable));
    let second = next(&mut calls).await;
    assert!(first_failed.elapsed() >= Duration::from_millis(200));
    let second_failed = Instant::now();
    let _ = second.reply.send(Err(ReportErrorKind::Retryable));
    let recovered = next(&mut calls).await;
    assert!(second_failed.elapsed() >= Duration::from_millis(400));
    acknowledge(recovered);
    empty(&buffer).await;
    assert_eq!(buffer.metrics.retries_total(), 2);
    drop(generation);
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn mismatching_ack_retains_batch_and_drain_times_out_without_scope() {
    let buffer = Arc::new(DirectUsageBuffer::default());
    buffer.enqueue_usage(usage(1, 10));
    let (generation, mut calls, task) = start(buffer.clone(), Arc::default(), true);
    let first = next(&mut calls).await;
    let original = first.request.batch_id.clone();
    let _ = first.reply.send(Ok(ReportUsageBatchResponse {
        control_epoch: "other".into(),
        batch_id: original.clone(),
        committed: vec![],
    }));
    let retry = next(&mut calls).await;
    assert_eq!(retry.request.batch_id, original);
    acknowledge(retry);
    empty(&buffer).await;
    drop(generation);
    task.await.unwrap().unwrap();

    let buffer = Arc::new(DirectUsageBuffer::default());
    buffer.enqueue_usage(usage(1, 10));
    let drain = Arc::new(ReporterDrain::default());
    let (generation, _calls, task) = start(buffer.clone(), drain.clone(), false);
    assert!(!drain.drain(Duration::from_millis(20)).await);
    assert_eq!(buffer.discard_pending(), 1);
    drop(generation);
    task.await.unwrap().unwrap();
}
