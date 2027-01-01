use super::*;
use crate::server::core_runtime::observation::RequestBundleVersion;

struct HeldSink {
    entered: SyncSender<()>,
    release: Mutex<Receiver<()>>,
    captured: CapturingSink,
}

impl ObservationRecordSink for HeldSink {
    fn deliver(&self, record: &ObservationRecord) -> Result<ObservationAck, ObservationNack> {
        if record.stamp().sequence == 1 {
            self.entered.send(()).unwrap();
            let _ = self.release.lock().unwrap().recv();
        }
        self.captured.deliver(record)
    }
}

fn source(revision: u64) -> Arc<RequestBundleVersion> {
    Arc::new(RequestBundleVersion {
        workspace_id: "workspace".into(),
        control_epoch: "bound-epoch".into(),
        bundle_revision: revision,
        bundle_sha256: vec![revision as u8; 32],
    })
}

fn held_lifecycle(
    bytes: usize,
) -> (
    ByteBoundedObservationProducer,
    Arc<HeldSink>,
    SyncSender<()>,
) {
    let (entered, entering) = sync_channel(1);
    let (release, holding) = sync_channel(1);
    let sink = Arc::new(HeldSink {
        entered,
        release: Mutex::new(holding),
        captured: CapturingSink::default(),
    });
    let producer = ByteBoundedObservationProducer::new(
        identity("lifecycle"),
        bytes,
        bytes / RECORD_ACCOUNTING_BYTES,
        sink.clone(),
    )
    .unwrap();
    assert!(producer.bind_tier2_scope("workspace", "bound-epoch"));
    assert_eq!(
        producer.publish_in_bundle(None, None, 0, Some(source(1)), |_| vec![1]),
        ObservationPublishOutcome::Enqueued { sequence: 1 }
    );
    entering.recv_timeout(Duration::from_secs(5)).unwrap();
    (producer, sink, release)
}

#[test]
fn lifecycle_retains_intervening_records_across_many_concurrent_loss_ranges() {
    const WORKERS: u64 = 4;
    const PAIRS: u64 = 24;
    const CAPACITY: usize = 128 * 1024;
    let (producer, sink, release) = held_lifecycle(CAPACITY);
    let expected = std::thread::scope(|scope| {
        let publishers: Vec<_> = (0..WORKERS)
            .map(|worker| {
                let producer = &producer;
                scope.spawn(move || {
                    let mut accepted = Vec::new();
                    let bundle = source(worker + 2);
                    for _ in 0..PAIRS {
                        assert!(matches!(
                            producer.publish_in_bundle(None, None, 0, Some(bundle.clone()), |_| {
                                vec![0; CAPACITY]
                            }),
                            ObservationPublishOutcome::Dropped { .. }
                        ));
                        let ObservationPublishOutcome::Enqueued { sequence } = producer
                            .publish_in_bundle(None, None, 0, Some(bundle.clone()), |_| vec![1])
                        else {
                            panic!("a boundary fits the queue");
                        };
                        accepted.push(sequence);
                    }
                    accepted
                })
            })
            .collect();
        let mut expected = vec![1];
        for publisher in publishers {
            expected.extend(publisher.join().unwrap());
        }
        expected.sort_unstable();
        expected
    });
    let before = producer.lifecycle_queue_snapshot().unwrap();
    assert_eq!(before.publish_dropped, (WORKERS * PAIRS) as usize);
    assert!(before.peak_pending_gap_ranges > MAX_PENDING_LOSS_RANGES);
    assert!(before.high_water_bytes <= CAPACITY);
    assert_eq!(
        producer.drain(Duration::ZERO),
        Err(ObservationError::Unavailable)
    );
    release.send(()).unwrap();
    producer.drain(Duration::from_secs(5)).unwrap();

    let records = sink.captured.records.lock().unwrap();
    assert_eq!(
        records
            .iter()
            .map(|stamp| stamp.sequence)
            .collect::<Vec<_>>(),
        expected
    );
    let gaps = sink.captured.gaps.lock().unwrap();
    let covered: Vec<_> = gaps
        .iter()
        .flat_map(|gap| {
            let loss = gap.loss_watermark.unwrap();
            loss.first_sequence..=loss.last_sequence
        })
        .collect();
    assert_eq!(
        covered,
        (1..=1 + 2 * WORKERS * PAIRS)
            .filter(|sequence| expected.binary_search(sequence).is_err())
            .collect::<Vec<_>>()
    );
    let after = producer.lifecycle_queue_snapshot().unwrap();
    assert_eq!(after.settled_gap_ranges, gaps.len());
    assert_eq!(after.settled_gap_sequences, WORKERS * PAIRS);
    assert_eq!(after.data_dropped, before.publish_dropped);
    assert_eq!(after.queued_bytes, 0);
}

#[test]
fn lifecycle_frame_pressure_skips_encoding_and_leaves_capacity_for_boundaries() {
    const CAPACITY: usize = 4096;
    let (producer, sink, release) = held_lifecycle(CAPACITY);
    let frame_source = source(2);
    let base = RECORD_ACCOUNTING_BYTES + frame_source.accounted_bytes();
    let remaining = (CAPACITY - CAPACITY / 8) - producer.stats().queued_bytes;
    producer.publish_bulk_frame(None, Some(frame_source), |_| vec![1; remaining - base]);
    for revision in 3..=100 {
        producer.publish_bulk_frame(None, Some(source(revision)), |_| {
            panic!("saturated stream should refuse before building an envelope");
        });
    }
    assert_eq!(
        producer.publish_in_bundle(None, None, 0, Some(source(101)), |_| vec![1]),
        ObservationPublishOutcome::Enqueued { sequence: 101 }
    );
    let stats = producer.lifecycle_queue_snapshot().unwrap();
    assert_eq!(stats.enqueued, 3);
    assert_eq!(stats.publish_dropped, 98);
    assert_eq!(stats.frame_pressure_dropped, 98);
    assert_eq!(stats.peak_pending_gap_ranges, 1);
    assert!(stats.high_water_bytes <= CAPACITY);
    release.send(()).unwrap();
    producer.drain(Duration::from_secs(5)).unwrap();

    let gaps = sink.captured.gaps.lock().unwrap();
    assert_eq!(gaps.len(), 1);
    assert_eq!(gaps[0].bundle_version, Some(source(100)));
    assert_eq!(
        gaps[0].loss_watermark,
        Some(ObservationLossWatermark {
            first_sequence: 3,
            last_sequence: 100,
            reason: ObservationLossReason::QueueBytesExceeded,
        })
    );
    assert_eq!(
        *sink.captured.deliveries.lock().unwrap(),
        [(1, false), (2, false), (100, true), (101, false)]
    );
}

#[test]
fn an_attempted_lifecycle_gap_remains_stable_when_more_losses_arrive() {
    struct FirstGap {
        started: SyncSender<()>,
        release: Mutex<Receiver<()>>,
        attempts: Mutex<Vec<(ObservationSequenceStamp, Vec<u8>)>>,
    }

    impl ObservationRecordSink for FirstGap {
        fn deliver(&self, record: &ObservationRecord) -> Result<ObservationAck, ObservationNack> {
            if record.is_gap_heartbeat() {
                let first = {
                    let mut attempts = self.attempts.lock().unwrap();
                    attempts.push((record.stamp().clone(), record.payload().to_vec()));
                    attempts.len() == 1
                };
                if first {
                    self.started.send(()).unwrap();
                    let _ = self.release.lock().unwrap().recv();
                    return Err(receiver_unavailable_nack(record, true));
                }
            }
            Ok(accounted_acknowledgement(record))
        }
    }

    let (started, starting) = sync_channel(1);
    let (release, holding) = sync_channel(1);
    let sink = Arc::new(FirstGap {
        started,
        release: Mutex::new(holding),
        attempts: Mutex::default(),
    });
    let producer =
        ByteBoundedObservationProducer::new(identity("lifecycle"), 4096, 32, sink.clone()).unwrap();
    assert!(producer.bind_tier2_scope("workspace", "bound-epoch"));
    for revision in 1..=2 {
        assert_eq!(
            producer.publish_in_bundle(None, None, 0, Some(source(revision)), |_| vec![0; 4096]),
            ObservationPublishOutcome::Dropped { sequence: revision }
        );
        if revision == 1 {
            starting.recv_timeout(Duration::from_secs(5)).unwrap();
        }
    }
    release.send(()).unwrap();
    producer.drain(Duration::from_secs(5)).unwrap();
    let attempts = sink.attempts.lock().unwrap();
    assert_eq!(attempts.len(), 3);
    assert_eq!(attempts[0], attempts[1]);
    assert_eq!(attempts[2].0.sequence, 2);
    assert_eq!(attempts[2].0.bundle_version, Some(source(2)));
    assert_eq!(
        producer
            .lifecycle_queue_snapshot()
            .unwrap()
            .settled_gap_sequences,
        2
    );
}
