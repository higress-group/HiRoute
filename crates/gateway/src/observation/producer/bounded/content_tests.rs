//! Resource pressure traverses the real ordered producer/sink, not a mock budget.
use super::super::{ChannelProducer, ContentAdmission};
use super::*;
fn identity(name: &str) -> ObservationProducerIdentity {
    ObservationProducerIdentity {
        channel: Arc::from(name),
        component: Arc::from("content-resource-tests"),
        revision: Arc::from("test/v1"),
        producer_id: Arc::from(name),
        producer_epoch: Arc::from("epoch"),
        stream_id: Arc::from(name),
    }
}
use crate::replay::{ReplayConfig, ReplayManager};
use hiroute_diagnostics::{event::ObservationChannel, runtime::DiagnosticsPort};
use hiroute_gateway_core::runtime::body::BudgetTree;
use std::time::Duration;

#[derive(Default)]
struct BytesSink {
    records: Mutex<Vec<(u64, Vec<u8>)>>,
    gate: (Mutex<(bool, bool)>, Condvar),
}
impl BytesSink {
    fn release(&self) {
        lock(&self.gate.0).1 = true;
        self.gate.1.notify_all();
    }
    fn wait(&self) {
        let state = lock(&self.gate.0);
        let (_state, timeout) = self
            .gate
            .1
            .wait_timeout_while(state, Duration::from_secs(5), |state| !state.0)
            .unwrap();
        assert!(
            !timeout.timed_out(),
            "sink never received the ordered prefix"
        );
    }
}
impl ObservationRecordSink for BytesSink {
    fn deliver(&self, record: &ObservationRecord) -> Result<ObservationAck, ObservationNack> {
        let mut state = lock(&self.gate.0);
        state.0 = true;
        self.gate.1.notify_all();
        while !state.1 {
            state = self.gate.1.wait(state).unwrap();
        }
        drop(state);
        assert!(
            !record.is_gap_heartbeat(),
            "healthy pressure must not declare a gap"
        );
        lock(&self.records).push((record.stamp().sequence, record.payload.to_vec()));
        Ok(super::super::feedback::accounted_acknowledgement(record))
    }
}
fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
}

#[test]
fn content_delivery_keeps_its_request_frozen_bundle_version() {
    #[derive(Default)]
    struct VersionSink(Mutex<Vec<ObservationSequenceStamp>>);
    impl ObservationRecordSink for VersionSink {
        fn deliver(&self, record: &ObservationRecord) -> Result<ObservationAck, ObservationNack> {
            lock(&self.0).push(record.stamp().clone());
            Ok(super::super::feedback::accounted_acknowledgement(record))
        }
    }
    let sink = Arc::new(VersionSink::default());
    let producer = ByteBoundedObservationProducer::new_content(
        identity("conversation_content"),
        ContentQueueLimits::for_capacity(32 * 1024),
        sink.clone(),
    )
    .unwrap();
    let bundle = Arc::new(super::super::super::wal::WalBundleVersion {
        workspace_id: "workspace-frozen".into(),
        control_epoch: "control-frozen".into(),
        bundle_revision: 19,
        bundle_sha256: vec![19; 32],
    });
    let spool = Arc::new(ContentSpool::default());
    runtime()
        .block_on(producer.publish_content_in_bundle(
            None,
            ContentAdmission {
                estimate: 1024,
                background: false,
                control: false,
            },
            &spool,
            Some(bundle.clone()),
            |_| Ok(b"frozen-content".to_vec()),
        ))
        .unwrap();
    producer.flush(Duration::from_secs(2)).unwrap();
    let records = lock(&sink.0);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].bundle_version.as_ref(), Some(&bundle));
}

#[test]
fn foreground_content_control_uses_its_reserved_credit_when_data_is_full() {
    let sink = Arc::new(BytesSink::default());
    let limits = ContentQueueLimits::for_capacity(128 * 1024);
    let producer = ChannelProducer::new(
        identity("conversation_content"),
        limits.bytes,
        sink.clone(),
        Arc::new(Mutex::new(DiagnosticsPort::default())),
        ObservationChannel::Content,
    );
    let source = producer
        .reserve_work(limits.bytes - limits.control)
        .unwrap();
    let spool = Arc::new(ContentSpool::default());
    crate::server::core_runtime::observation::content_work::inline(producer.publish_content(
        None,
        1024,
        false,
        true,
        &spool,
        |_, _, _| "control",
    ))
    .unwrap();
    sink.wait();
    let snapshot = producer.content_resource_snapshot().unwrap();
    sink.release();
    assert_eq!(
        snapshot.record_slots, 1,
        "control uses an ordinary record slot"
    );
    assert_eq!(snapshot.queued_source_bytes, limits.bytes - limits.control);
    drop(source);
    producer.flush(Duration::from_secs(2));
    assert_eq!(*lock(&sink.records), vec![(1, br#""control""#.to_vec())]);
}

#[test]
fn all_source_credit_can_make_progress_without_a_queue_record_or_disk() {
    let sink = Arc::new(BytesSink::default());
    let limits = ContentQueueLimits::for_capacity(64 * 1024);
    let producer =
        ByteBoundedObservationProducer::new_content(identity("progress"), limits, sink.clone())
            .unwrap();
    let source = producer
        .reserve_work(limits.bytes - limits.control)
        .unwrap();
    let spool = Arc::new(ContentSpool::default());
    let first = vec![b'a'; 20 * 1024];
    runtime()
        .block_on(
            producer.publish_content(None, first.len() + 512, true, false, &spool, |_| {
                Ok(first.clone())
            }),
        )
        .unwrap();
    sink.wait();
    assert!(
        producer
            .shared
            .content
            .as_ref()
            .unwrap()
            .progress_busy
            .load(Ordering::Acquire)
    );
    assert_eq!(producer.stats().dropped, 0);
    // A second task waiting on scratch must suspend the runtime, not block it.
    let release = sink.clone();
    runtime().block_on(async {
        let next =
            producer.publish_content(None, 1024, true, false, &spool, |_| Ok(b"next".to_vec()));
        tokio::pin!(next);
        tokio::select! {
            _ = &mut next => panic!("dedicated workspace was released before ACK"),
            _ = tokio::time::sleep(Duration::from_millis(10)) => {}
        }
        release.release();
        tokio::time::timeout(Duration::from_secs(5), next)
            .await
            .unwrap()
            .unwrap();
    });
    drop(source);
    producer.flush(Duration::from_secs(5)).unwrap();
    assert_eq!(
        *lock(&sink.records),
        vec![(1, first), (2, b"next".to_vec())]
    );
    assert_eq!(producer.stats().queued_bytes, 0);
    assert_eq!(producer.stats().dropped, 0);
}

#[test]
fn spilled_large_record_drains_with_full_source_credit_and_reclaims_consumed_tail() {
    let root = std::fs::canonicalize(std::env::temp_dir())
        .unwrap()
        .join(format!(
            "hiroute-encoded-pressure-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
    let manager = ReplayManager::open(ReplayConfig {
        root: root.clone(),
        memory_threshold_bytes: 1024,
        record_bytes: 31,
        orphan_ttl: Duration::from_secs(60),
    })
    .unwrap();
    let budget = BudgetTree::new(1024 * 1024, 1024 * 1024).unwrap();
    let replay = manager
        .begin_request(budget.stream(1024 * 1024).unwrap())
        .unwrap();
    let spool = Arc::new(ContentSpool::default());
    spool.bind(replay.overflow_factory());
    drop(replay);
    let sink = Arc::new(BytesSink::default());
    let mut limits = ContentQueueLimits::for_capacity(128 * 1024);
    limits.soft = 0;
    let producer =
        ByteBoundedObservationProducer::new_content(identity("spill"), limits, sink.clone())
            .unwrap();
    let source = producer.reserve_work(64 * 1024).unwrap();
    // Exceeds both batch byte quantum and segment size; neither is a legal
    // request/content limit. The original exact payload must still reach ACK.
    let bytes = vec![0xa5; 5 * 1024 * 1024];
    runtime()
        .block_on(
            producer.publish_content(None, bytes.len() + 512, true, false, &spool, |_| {
                Ok(bytes.clone())
            }),
        )
        .unwrap();
    sink.wait();
    let resources = producer.shared.content.as_ref().unwrap();
    assert!(resources.disk_snapshot().retained_file_bytes > bytes.len() as u64);
    sink.release();
    producer.flush(Duration::from_secs(5)).unwrap();
    assert_eq!(*lock(&sink.records), vec![(1, bytes)]);
    assert_eq!(resources.disk_snapshot().reserved_disk_bytes, 0);
    assert_eq!(resources.disk_snapshot().live_segments, 0);
    assert_eq!(resources.disk_snapshot().cleanup_failures, 0);
    assert_eq!(resources.drain_bytes.load(Ordering::Acquire), 0);
    assert_eq!(producer.stats().dropped, 0);
    drop(source);
    drop(producer);
    drop(spool);
    drop(manager);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn foreground_fallback_uses_ram_progress_without_waiting_or_writing_overflow() {
    let root = std::fs::canonicalize(std::env::temp_dir())
        .unwrap()
        .join(format!(
            "hiroute-foreground-progress-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ));
    let manager = ReplayManager::open(ReplayConfig {
        root: root.clone(),
        memory_threshold_bytes: 1024,
        record_bytes: 31,
        orphan_ttl: Duration::from_secs(60),
    })
    .unwrap();
    let budget = BudgetTree::new(1024 * 1024, 1024 * 1024).unwrap();
    let replay = manager
        .begin_request(budget.stream(1024 * 1024).unwrap())
        .unwrap();
    let spool = Arc::new(ContentSpool::default());
    spool.bind(replay.overflow_factory());
    drop(replay);
    let sink = Arc::new(BytesSink::default());
    let mut limits = ContentQueueLimits::for_capacity(64 * 1024);
    limits.soft = 0;
    let producer =
        ByteBoundedObservationProducer::new_content(identity("foreground"), limits, sink.clone())
            .unwrap();
    // A spill descriptor fits, but the body does not. Foreground publication
    // must still avoid optional filesystem work and all background waiters.
    let source = producer
        .reserve_work(limits.bytes - limits.control - 4096)
        .unwrap();
    let bytes = vec![b'f'; 20 * 1024];
    crate::server::core_runtime::observation::content_work::inline(producer.publish_content(
        None,
        bytes.len() + 512,
        false,
        false,
        &spool,
        |_| Ok(bytes.clone()),
    ))
    .unwrap();
    sink.wait();
    let snapshot = producer.content_resource_snapshot().unwrap();
    assert_eq!(snapshot.overflow_created_segments, 0);
    assert_eq!(snapshot.overflow_written_bytes, 0);
    assert!(snapshot.foreground_encode_peak_bytes >= bytes.len());
    sink.release();
    drop(source);
    producer.flush(Duration::from_secs(5)).unwrap();
    assert_eq!(*lock(&sink.records), vec![(1, bytes)]);
    assert_eq!(producer.stats().dropped, 0);
    drop(producer);
    drop(spool);
    drop(manager);
    std::fs::remove_dir_all(root).unwrap();
}
