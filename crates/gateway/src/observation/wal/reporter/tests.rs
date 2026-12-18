use super::*;
use base64::Engine;
use hiroute_control_protocol::v1::{DurableWatermark, UsageStream};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};

use super::super::{WalBundleVersion, WalRecord};
use crate::server::core_runtime::observation::ObservationFeedbackIdentityV1;

use super::super::tests::PrivateWalRoot;

#[path = "drain_tests.rs"]
mod drain_tests;

struct Call {
    request: ReportUsageBatchRequest,
    reply: oneshot::Sender<Result<ReportUsageBatchResponse, ReportUnavailable>>,
}
struct ControlledPort(mpsc::UnboundedSender<Call>);
#[async_trait::async_trait]
impl UsageReportPort for ControlledPort {
    async fn report_usage_batch(
        &self,
        request: ReportUsageBatchRequest,
    ) -> Result<ReportUsageBatchResponse, ReportUnavailable> {
        let (reply, receive) = oneshot::channel();
        self.0
            .send(Call { request, reply })
            .map_err(|_| ReportUnavailable)?;
        receive.await.map_err(|_| ReportUnavailable)?
    }
}

fn scope(epoch: &str) -> ReportGeneration {
    ReportGeneration {
        workspace_id: "workspace-1".into(),
        control_epoch: epoch.into(),
    }
}

fn instance() -> InstanceIdentity {
    InstanceIdentity {
        namespace: "test".into(),
        service_account: "gateway".into(),
        pod_name: "gateway-0".into(),
        pod_uid: "pod-1".into(),
        process_epoch: "process-1".into(),
    }
}

fn record(sequence: u64, epoch: &str, producer: &str) -> WalRecord {
    let event_id = format!("{producer}-{sequence}");
    let envelope = serde_json::to_vec(&json!({
        "schema_version": hiroute_domain::NATIVE_CONTINUATION_SCHEMA_V1,
        "workspace_id":"workspace-1", "request_id":"request-1",
        "current_session_id":"session-1", "ids":["session-1"], "complete":false,
        "proof_observation":null, "current_state":null, "invalid_edges":null,
        "ingress_at_ms":1000, "producer_id":producer, "producer_epoch":producer,
        "stream_id":format!("stream-{producer}"), "sequence":sequence, "event_id":event_id,
    }))
    .unwrap();
    WalRecord {
        identity: ObservationFeedbackIdentityV1 {
            channel: "native_continuation".into(),
            producer_id: producer.into(),
            producer_epoch: producer.into(),
            stream_id: format!("stream-{producer}"),
        },
        sequence,
        event_id,
        request_id: Some("request-1".into()),
        bundle_version: Some(WalBundleVersion {
            workspace_id: "workspace-1".into(),
            control_epoch: epoch.into(),
            bundle_revision: 1,
            bundle_sha256: vec![42; 32],
        }),
        envelope_schema: hiroute_domain::NATIVE_CONTINUATION_SCHEMA_V1.into(),
        envelope_sha256: format!("{:x}", Sha256::digest(&envelope)),
        envelope_base64: base64::engine::general_purpose::STANDARD.encode(envelope),
        gap: false,
    }
}

fn ambiguous_gap() -> WalRecord {
    let mut row = record(4, "control-a", "producer-a");
    row.bundle_version = None;
    row.request_id = None;
    row.gap = true;
    row.event_id = "gap-a".into();
    row.envelope_schema = "hiroute.observation.gap-heartbeat/v1".into();
    let envelope = serde_json::to_vec(&json!({
        "schema_version":row.envelope_schema, "channel":row.identity.channel,
        "producer":{"component":"test", "revision":"1", "producer_id":"producer-a",
            "producer_epoch":"producer-a", "stream_id":"stream-producer-a"},
        "sequence":4, "event_id":row.event_id,
        "loss_watermark":{"first_sequence":3,"last_sequence":4,"reason":"queue_capacity"},
        "completeness_delta":"partial",
    }))
    .unwrap();
    row.envelope_sha256 = format!("{:x}", Sha256::digest(&envelope));
    row.envelope_base64 = base64::engine::general_purpose::STANDARD.encode(envelope);
    row
}

fn retained(wal: &Tier1Wal) -> Vec<WalRecord> {
    let mut records = Vec::new();
    wal.visit_pending(|pending| {
        records.extend_from_slice(pending);
        Ok(())
    })
    .unwrap();
    records
}

type TestSession = (
    watch::Sender<Option<ReportGeneration>>,
    mpsc::UnboundedReceiver<Call>,
    tokio::task::JoinHandle<Result<(), WalError>>,
);

fn start(wal: Arc<Tier1Wal>, epoch: &str) -> TestSession {
    let (generation, receive) = watch::channel(Some(scope(epoch)));
    let (calls, requests) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_reporter(
        wal,
        instance(),
        receive,
        Arc::new(ControlledPort(calls)),
    ));
    (generation, requests, task)
}

async fn next(calls: &mut mpsc::UnboundedReceiver<Call>) -> Call {
    tokio::time::timeout(Duration::from_secs(8), calls.recv())
        .await
        .unwrap()
        .unwrap()
}

fn response(request: &ReportUsageBatchRequest, through: u64) -> ReportUsageBatchResponse {
    let streams = request
        .records
        .iter()
        .map(|r| (r.producer_epoch.clone(), r.stream))
        .collect::<BTreeSet<_>>();
    ReportUsageBatchResponse {
        control_epoch: request.control_epoch.clone(),
        batch_id: request.batch_id.clone(),
        committed: streams
            .into_iter()
            .map(|(producer_epoch, stream)| DurableWatermark {
                producer_epoch,
                stream,
                through_sequence: through,
            })
            .collect(),
    }
}

async fn wait_retained(wal: &Tier1Wal, expected: usize) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if retained(wal).len() == expected {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

async fn stop(
    generation: watch::Sender<Option<ReportGeneration>>,
    task: tokio::task::JoinHandle<Result<(), WalError>>,
) {
    drop(generation);
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

fn assert_wire_records(request: &ReportUsageBatchRequest, expected: &[WalRecord]) {
    assert_eq!(request.control_epoch, "control-1");
    assert_eq!(
        request.instance.as_ref().unwrap().process_epoch,
        "process-1"
    );
    for row in &request.records {
        let original = expected
            .iter()
            .find(|record| record.event_id == row.event_id)
            .unwrap();
        let stream = match original.identity.channel.as_str() {
            "execution_fact" => UsageStream::ExecutionFact,
            "run_relation" => UsageStream::RunRelation,
            "native_continuation" => UsageStream::NativeContinuation,
            _ => unreachable!(),
        };
        assert_eq!(row.stream, stream as i32);
        assert_eq!(row.producer_epoch, original.identity.producer_epoch);
        assert_eq!(row.sequence, original.sequence);
        assert_eq!(row.request_id, original.request_id.as_deref().unwrap());
        assert_eq!(row.envelope_schema, original.envelope_schema);
        assert_eq!(row.envelope, original.envelope().unwrap());
        assert_eq!(row.envelope_sha256, Sha256::digest(&row.envelope).to_vec());
        assert_eq!(
            format!("{:x}", Sha256::digest(&row.envelope)),
            original.envelope_sha256
        );
        let version = row.bundle_version.as_ref().unwrap();
        let pinned = original.bundle_version.as_ref().unwrap();
        assert_eq!(version.workspace_id, pinned.workspace_id);
        assert_eq!(version.control_epoch, pinned.control_epoch);
        assert_eq!(version.bundle_revision, pinned.bundle_revision);
        assert_eq!(version.bundle_sha256, pinned.bundle_sha256);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_tier1_queues_drain_during_stalled_rpc_and_wake_an_idle_reporter() {
    use super::super::tests::{producer, publish_tier1};
    let root = PrivateWalRoot::new();
    let wal = Tier1Wal::open(root.path()).unwrap();
    let (generation, receive) = watch::channel(None);
    let (port, mut calls) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_reporter(
        wal.clone(),
        instance(),
        receive,
        Arc::new(ControlledPort(port)),
    ));
    let channels = ["execution_fact", "run_relation", "native_continuation"]
        .map(|channel| producer(wal.clone(), channel));
    publish_tier1(&channels);
    for channel in &channels {
        channel.drain(Duration::from_secs(5)).unwrap();
    }
    assert_eq!(retained(&wal).len(), 3);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), calls.recv())
            .await
            .is_err()
    );
    assert!(
        !task.is_finished(),
        "cold reporter must stay alive awaiting confirmation"
    );
    assert!(generation.send(Some(scope("control-1"))).is_ok());
    let first = next(&mut calls).await;

    // Leave the first RPC awaiting its reply while the production queues fsync
    // another event on every Tier 1 stream.
    publish_tier1(&channels);
    for channel in &channels {
        channel.drain(Duration::from_secs(5)).unwrap();
        let (queued_bytes, work_bytes, _) = channel.work_state().unwrap();
        assert_eq!((queued_bytes, work_bytes), (0, 0));
    }
    let expected = retained(&wal);
    assert_eq!(expected.len(), 6);
    assert!(!task.is_finished());
    let mut seen = BTreeSet::new();
    let mut streams = BTreeSet::new();
    let mut pending = Some(first);
    while seen.len() < expected.len() {
        let call = match pending.take() {
            Some(call) => call,
            None => next(&mut calls).await,
        };
        assert_wire_records(&call.request, &expected);
        for row in &call.request.records {
            seen.insert(row.event_id.clone());
            streams.insert(row.stream);
        }
        let through = call
            .request
            .records
            .iter()
            .map(|row| row.sequence)
            .max()
            .unwrap();
        let ack = response(&call.request, through);
        assert!(call.reply.send(Ok(ack)).is_ok());
    }
    wait_retained(&wal, 0).await;
    assert_eq!(
        streams,
        BTreeSet::from([
            UsageStream::ExecutionFact as i32,
            UsageStream::RunRelation as i32,
            UsageStream::NativeContinuation as i32
        ])
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(100), calls.recv())
            .await
            .is_err()
    );
    assert!(
        !task.is_finished(),
        "idle reporter must keep waiting for durable appends"
    );

    publish_tier1(&channels);
    for channel in &channels {
        channel.drain(Duration::from_secs(5)).unwrap();
    }
    let expected = retained(&wal);
    assert_eq!(expected.len(), 3);
    let mut appended = BTreeSet::new();
    while appended.len() < expected.len() {
        let call = next(&mut calls).await;
        assert_wire_records(&call.request, &expected);
        for row in &call.request.records {
            assert_eq!(row.sequence, 3);
            appended.insert(row.event_id.clone());
        }
        let ack = response(&call.request, 3);
        assert!(call.reply.send(Ok(ack)).is_ok());
    }
    wait_retained(&wal, 0).await;
    println!(
        "tier1_queues streams=3 queued_bytes=0 work_bytes=0 stalled_rpc_wal_records=6 fixture_unique_events=9 rpc_durable_through_per_stream=3 retained=0 idle_append_woke=true"
    );
    stop(generation, task).await;
}

#[tokio::test]
async fn outage_and_lost_ack_replay_exact_ids_before_reclaiming() {
    let root = PrivateWalRoot::new();
    let wal = Tier1Wal::open(root.path()).unwrap();
    let original = record(1, "control-a", "producer-a");
    wal.write_segment(vec![original.clone()]).unwrap();
    let (generation, mut calls, task) = start(wal.clone(), "control-a");
    let unavailable = next(&mut calls).await;
    assert_eq!(unavailable.request.records[0].event_id, original.event_id);
    assert!(unavailable.reply.send(Err(ReportUnavailable)).is_ok());
    let committed_without_reply = next(&mut calls).await;
    let mut ledger = BTreeSet::new();
    ledger.insert(committed_without_reply.request.records[0].event_id.clone());
    assert_eq!(retained(&wal), vec![original.clone()]);
    let committed_batch_id = committed_without_reply.request.batch_id.clone();
    drop(committed_without_reply.reply);
    let retried = next(&mut calls).await;
    assert_eq!(retried.request.batch_id, committed_batch_id);
    let sent = &retried.request.records[0];
    assert_eq!(sent.event_id, original.event_id);
    assert_eq!(sent.producer_epoch, original.identity.producer_epoch);
    assert_eq!(sent.sequence, original.sequence);
    assert_eq!(sent.envelope, original.envelope().unwrap());
    ledger.insert(sent.event_id.clone());
    assert_eq!(ledger.len(), 1);
    let ack = response(&retried.request, 1);
    assert!(retried.reply.send(Ok(ack)).is_ok());
    wait_retained(&wal, 0).await;
    println!(
        "lost_ack event={} fixture_unique_events={} retained=0 durable_through=1",
        original.event_id,
        ledger.len()
    );
    stop(generation, task).await;
}

#[tokio::test]
async fn partial_ack_survives_reopen_and_replays_only_the_unconfirmed_tail() {
    let root = PrivateWalRoot::new();
    let wal = Tier1Wal::open(root.path()).unwrap();
    let rows = vec![
        record(1, "control-a", "producer-a"),
        record(2, "control-a", "producer-a"),
    ];
    wal.write_segment(rows.clone()).unwrap();
    let (generation, mut calls, task) = start(wal.clone(), "control-a");
    let first = next(&mut calls).await;
    assert_eq!(first.request.records.len(), 2);
    let ack = response(&first.request, 1);
    assert!(first.reply.send(Ok(ack)).is_ok());
    wait_retained(&wal, 1).await;
    stop(generation, task).await;
    drop(wal);
    let reopened = Tier1Wal::open(root.path()).unwrap();
    assert_eq!(retained(&reopened), vec![rows[1].clone()]);
    let (generation, mut calls, task) = start(reopened.clone(), "control-a");
    let tail = next(&mut calls).await;
    assert_eq!(tail.request.records.len(), 1);
    assert_eq!(tail.request.records[0].event_id, rows[1].event_id);
    let ack = response(&tail.request, 2);
    assert!(tail.reply.send(Ok(ack)).is_ok());
    wait_retained(&reopened, 0).await;
    println!(
        "partial_ack durable_through=1 reopened_tail={} final_through=2 retained=0",
        rows[1].event_id
    );
    stop(generation, task).await;
}

#[tokio::test]
async fn malformed_or_unrelated_ack_never_authorizes_reclamation() {
    for fault in [
        "epoch",
        "batch",
        "producer",
        "stream",
        "duplicate",
        "overshoot",
    ] {
        let root = PrivateWalRoot::new();
        let wal = Tier1Wal::open(root.path()).unwrap();
        let original = record(1, "control-a", "producer-a");
        wal.write_segment(vec![original.clone()]).unwrap();
        let (generation, mut calls, task) = start(wal.clone(), "control-a");
        let call = next(&mut calls).await;
        let mut ack = response(&call.request, 1);
        match fault {
            "epoch" => ack.control_epoch = "control-b".into(),
            "batch" => ack.batch_id = "other-batch".into(),
            "producer" => ack.committed[0].producer_epoch = "other-producer".into(),
            "stream" => ack.committed[0].stream = UsageStream::RunRelation as i32,
            "duplicate" => ack.committed.push(ack.committed[0].clone()),
            "overshoot" => ack.committed[0].through_sequence = 99_999,
            _ => unreachable!(),
        }
        assert!(call.reply.send(Ok(ack)).is_ok());
        let _retry = next(&mut calls).await;
        assert_eq!(retained(&wal), vec![original]);
        stop(generation, task).await;
        println!("invalid_ack fault={fault} retained=1");
    }
}

#[tokio::test]
async fn stalled_prefix_does_not_starve_a_later_segment() {
    let root = PrivateWalRoot::new();
    let wal = Tier1Wal::open(root.path()).unwrap();
    wal.write_segment(vec![record(3, "control-a", "producer-a")])
        .unwrap();
    wal.write_segment(vec![record(1, "control-a", "producer-b")])
        .unwrap();
    let (generation, mut calls, task) = start(wal.clone(), "control-a");
    let mut saw_later = false;
    for _ in 0..4 {
        let call = next(&mut calls).await;
        saw_later |= call
            .request
            .records
            .iter()
            .any(|r| r.producer_epoch == "producer-b");
        let ack = response(&call.request, 0);
        assert!(call.reply.send(Ok(ack)).is_ok());
        if saw_later {
            break;
        }
    }
    assert!(
        saw_later,
        "a zero watermark must permit scanning later segments"
    );
    assert_eq!(retained(&wal).len(), 2);
    stop(generation, task).await;
}

#[tokio::test]
async fn sparse_same_stream_closes_its_hole_before_reclaiming_the_known_prefix() {
    let root = PrivateWalRoot::new();
    let wal = Tier1Wal::open(root.path()).unwrap();
    wal.write_segment(vec![record(3, "control-a", "producer-a")])
        .unwrap();
    wal.write_segment(vec![
        record(1, "control-a", "producer-a"),
        record(2, "control-a", "producer-a"),
    ])
    .unwrap();
    let (generation, mut calls, task) = start(wal.clone(), "control-a");
    let mut ledger = BTreeSet::new();
    let mut call_count = 0;
    loop {
        let call = tokio::select! {
            _ = wait_retained(&wal, 0) => break,
            call = next(&mut calls) => call,
        };
        call_count += 1;
        assert!(
            call_count <= 12,
            "the durable prefix must converge after the hole closes"
        );
        for row in &call.request.records {
            ledger.insert(row.sequence);
        }
        let mut through = 0;
        while ledger.contains(&(through + 1)) {
            through += 1;
        }
        if call_count == 1 {
            assert_eq!(through, 0);
            assert_eq!(retained(&wal).len(), 3);
        }
        let ack = response(&call.request, through);
        assert!(call.reply.send(Ok(ack)).is_ok());
    }
    assert_eq!(ledger, BTreeSet::from([1, 2, 3]));
    println!(
        "sparse_prefix fixture_unique_events=3 durable_through=3 retained=0 calls={call_count}"
    );
    stop(generation, task).await;
}

#[tokio::test]
async fn recovery_generation_isolates_old_records_and_ambiguous_gaps() {
    let root = PrivateWalRoot::new();
    let wal = Tier1Wal::open(root.path()).unwrap();
    let old = record(1, "control-a", "producer-a");
    let current = record(1, "control-b", "producer-b");
    let gap = ambiguous_gap();
    wal.write_segment(vec![old.clone(), current.clone(), gap.clone()])
        .unwrap();
    let (generation, mut calls, task) = start(wal.clone(), "control-b");
    let call = next(&mut calls).await;
    assert_eq!(call.request.control_epoch, "control-b");
    assert_eq!(call.request.records.len(), 1);
    assert_eq!(call.request.records[0].event_id, current.event_id);
    let ack = response(&call.request, 1);
    assert!(call.reply.send(Ok(ack)).is_ok());
    wait_retained(&wal, 2).await;
    assert_eq!(retained(&wal), vec![old.clone(), gap]);
    assert!(
        tokio::time::timeout(Duration::from_millis(400), calls.recv())
            .await
            .is_err()
    );
    println!(
        "recovery epoch=control-b old_event={} quarantined=2 current_acked=1",
        old.event_id
    );
    stop(generation, task).await;
}

#[tokio::test]
async fn recovery_during_rpc_cannot_apply_the_previous_generation_ack() {
    let root = PrivateWalRoot::new();
    let wal = Tier1Wal::open(root.path()).unwrap();
    let old = record(1, "control-a", "producer-a");
    let current = record(1, "control-b", "producer-b");
    wal.write_segment(vec![old.clone(), current.clone()])
        .unwrap();
    let (generation, mut calls, task) = start(wal.clone(), "control-a");
    let in_flight = next(&mut calls).await;
    assert!(generation.send(Some(scope("control-b"))).is_ok());
    let stale_ack = response(&in_flight.request, 1);
    let _ = in_flight.reply.send(Ok(stale_ack));
    let call = next(&mut calls).await;
    assert_eq!(call.request.control_epoch, "control-b");
    assert_eq!(call.request.records.len(), 1);
    assert_eq!(call.request.records[0].event_id, current.event_id);
    assert!(retained(&wal).contains(&old));
    let ack = response(&call.request, 1);
    assert!(call.reply.send(Ok(ack)).is_ok());
    wait_retained(&wal, 1).await;
    assert_eq!(retained(&wal), vec![old]);
    stop(generation, task).await;
}
