//! Scope survives best-effort loss without borrowing a newer request's bundle.
use super::*;

fn bundle(epoch: &str, revision: u64) -> Arc<super::super::super::super::RequestBundleVersion> {
    Arc::new(super::super::super::super::RequestBundleVersion {
        workspace_id: "workspace".into(),
        control_epoch: epoch.into(),
        bundle_revision: revision,
        bundle_sha256: vec![revision as u8; 32],
    })
}

#[test]
fn oversized_tier2_record_keeps_its_original_source_on_gap() {
    let sink = Arc::new(CapturingSink::default());
    let producer =
        ByteBoundedObservationProducer::new(identity("lifecycle"), 4096, 8, sink.clone()).unwrap();
    let original = bundle("old-epoch", 1);
    producer.publish_in_bundle(None, None, 0, Some(original.clone()), |_| vec![0; 8192]);
    producer.publish_in_bundle(None, None, 0, Some(bundle("new-epoch", 2)), |_| vec![1]);
    producer.flush(Duration::from_secs(1)).unwrap();

    let gaps = sink.gaps.lock().unwrap();
    assert_eq!(gaps.len(), 1);
    assert_eq!(gaps[0].bundle_version.as_ref(), Some(&original));
    assert_eq!(gaps[0].loss_watermark.unwrap().first_sequence, 1);
    assert_eq!(
        sink.records.lock().unwrap()[0]
            .bundle_version
            .as_ref()
            .unwrap()
            .control_epoch,
        "new-epoch"
    );
}

#[derive(Default)]
struct RetryingGapSink {
    gaps: Mutex<Vec<ObservationSequenceStamp>>,
}

impl ObservationRecordSink for RetryingGapSink {
    fn deliver(&self, record: &ObservationRecord) -> Result<ObservationAck, ObservationNack> {
        if !record.is_gap_heartbeat() {
            return Err(receiver_unavailable_nack(record, true));
        }
        let mut gaps = self.gaps.lock().unwrap();
        gaps.push(record.stamp().clone());
        if gaps.len() == 1 {
            return Err(receiver_unavailable_nack(record, true));
        }
        Ok(accounted_acknowledgement(record))
    }
}

#[test]
fn tier2_sink_failure_and_heartbeat_retry_retain_one_source() {
    let sink = Arc::new(RetryingGapSink::default());
    let producer = ByteBoundedObservationProducer::new(
        identity("conversation_content"),
        4096,
        8,
        sink.clone(),
    )
    .unwrap();
    let original = bundle("original-epoch", 3);
    producer.publish_in_bundle(None, None, 0, Some(original.clone()), |_| vec![1]);
    producer.flush(Duration::from_secs(1)).unwrap();

    let gaps = sink.gaps.lock().unwrap();
    assert_eq!(gaps.len(), 2);
    assert!(
        gaps.iter()
            .all(|gap| gap.bundle_version.as_ref() == Some(&original))
    );
    assert_eq!(gaps[0].loss_watermark, gaps[1].loss_watermark);
}

#[test]
fn adjacent_tier2_loss_merges_only_with_the_same_source() {
    let producer = ByteBoundedObservationProducer::new(
        identity("lifecycle"),
        4096,
        8,
        Arc::new(CapturingSink::default()),
    )
    .unwrap();
    let original = bundle("old-epoch", 1);
    let next = bundle("new-epoch", 2);
    for (sequence, source) in [(10, &original), (11, &original), (12, &next)] {
        record_loss_in_bundle(
            &producer.shared,
            ObservationLossWatermark {
                first_sequence: sequence,
                last_sequence: sequence,
                reason: ObservationLossReason::SinkNack,
            },
            Some(source.clone()),
        );
    }
    // The worker is still waiting for sequence 1, so these later ranges remain owned.
    let pending = lock(&producer.shared.pending_loss);
    assert_eq!(pending.len(), 2);
    assert_eq!(pending[0].watermark.first_sequence, 10);
    assert_eq!(pending[0].watermark.last_sequence, 11);
    assert_eq!(pending[0].bundle_version.as_ref(), Some(&original));
    assert_eq!(pending[1].bundle_version.as_ref(), Some(&next));
}

#[test]
fn compacted_tier2_loss_cannot_claim_a_bundle_for_unknown_records() {
    let producer = ByteBoundedObservationProducer::new(
        identity("conversation_content"),
        4096,
        8,
        Arc::new(CapturingSink::default()),
    )
    .unwrap();
    for offset in 0..=MAX_PENDING_LOSS_RANGES {
        let sequence = 10 + offset as u64;
        record_loss_in_bundle(
            &producer.shared,
            ObservationLossWatermark {
                first_sequence: sequence,
                last_sequence: sequence,
                reason: ObservationLossReason::SinkNack,
            },
            Some(bundle("epoch", 1 + (offset % 2) as u64)),
        );
    }
    let pending = lock(&producer.shared.pending_loss);
    assert_eq!(pending.len(), 1);
    assert_eq!(
        pending[0].watermark.reason,
        ObservationLossReason::Compacted
    );
    assert!(pending[0].bundle_version.is_none());
}

#[test]
fn tier1_gap_keeps_its_existing_unversioned_semantics() {
    let sink = Arc::new(CapturingSink::default());
    let producer =
        ByteBoundedObservationProducer::new(identity("execution_fact"), 4096, 8, sink.clone())
            .unwrap();
    producer.publish_in_bundle(None, None, 0, Some(bundle("epoch", 1)), |_| vec![0; 8192]);
    producer.flush(Duration::from_secs(1)).unwrap();
    let gaps = sink.gaps.lock().unwrap();
    assert_eq!(gaps.len(), 1);
    assert!(gaps[0].bundle_version.is_none());
}

#[test]
fn tier1_replayed_and_overlapping_gap_receipts_do_not_count_as_records() {
    use super::super::super::super::direct_usage::DirectUsageBuffer;

    struct LoseFirstAck {
        direct: Arc<DirectUsageBuffer>,
        attempts: AtomicUsize,
    }

    impl ObservationRecordSink for LoseFirstAck {
        fn deliver(&self, record: &ObservationRecord) -> Result<ObservationAck, ObservationNack> {
            assert!(record.is_gap_heartbeat());
            let ack = self.direct.deliver(record)?;
            if self.attempts.fetch_add(1, Ordering::Relaxed) == 0 {
                return Err(receiver_unavailable_nack(record, true));
            }
            Ok(ack)
        }
    }

    let direct = Arc::new(DirectUsageBuffer::default());
    let sink = Arc::new(LoseFirstAck {
        direct: direct.clone(),
        attempts: AtomicUsize::new(0),
    });
    let identity = identity("execution_fact");
    let producer = ByteBoundedObservationProducer::new_with_drop_counter(
        identity.clone(),
        4096,
        8,
        sink.clone(),
        direct
            .metrics()
            .producer_drop_counter("execution_fact")
            .unwrap(),
    )
    .unwrap();
    for sequence in 1..=2 {
        assert_eq!(
            producer.try_publish(|_| vec![0; 8192]),
            ObservationPublishOutcome::Dropped { sequence }
        );
    }
    producer.drain(Duration::from_secs(3)).unwrap();
    let stats = producer.stats();
    assert_eq!(stats.gap_heartbeat_failures, 1);
    assert!(sink.attempts.load(Ordering::Relaxed) >= 2);
    assert_eq!(stats.delivered, 0);
    assert_eq!(stats.dropped, 2);

    for (first_sequence, last_sequence) in [(1, 2), (1, 2), (2, 3)] {
        let gap = gap_heartbeat_record(
            &identity,
            ObservationLossWatermark {
                first_sequence,
                last_sequence,
                reason: ObservationLossReason::Compacted,
            },
        );
        let ack = direct.deliver(&gap).unwrap();
        assert_eq!(ack.highest_accounted_sequence, last_sequence);
        assert_eq!(ack.highest_contiguous_sequence, 0);
    }
    let metrics = direct.metrics();
    assert_eq!(metrics.queue_batches(), 0);
    assert_eq!(metrics.queue_bytes(), 0);
    assert_eq!(metrics.rejected_total(), 0);
    assert_eq!(metrics.dropped_total(), 0);
    assert!(metrics.render_prometheus().lines().any(|line| {
        line == "hiroute_usage_producer_dropped_total{channel=\"execution_fact\"} 2"
    }));
}

#[test]
fn compaction_retains_source_only_for_a_fully_covered_interval() {
    for spacing in [1, 2] {
        let producer = ByteBoundedObservationProducer::new(
            identity("conversation_content"),
            4096,
            8,
            Arc::new(CapturingSink::default()),
        )
        .unwrap();
        let original = bundle("epoch", 7);
        for offset in 0..=MAX_PENDING_LOSS_RANGES {
            let sequence = 10 + (offset * spacing) as u64;
            let reason = if offset % 2 == 0 {
                ObservationLossReason::SinkNack
            } else {
                ObservationLossReason::QueueBytesExceeded
            };
            record_loss_in_bundle(
                &producer.shared,
                ObservationLossWatermark {
                    first_sequence: sequence,
                    last_sequence: sequence,
                    reason,
                },
                Some(original.clone()),
            );
        }
        let pending = lock(&producer.shared.pending_loss);
        assert_eq!(pending.len(), 1);
        assert_eq!(
            pending[0].watermark.reason,
            ObservationLossReason::Compacted
        );
        if spacing == 1 {
            assert_eq!(pending[0].bundle_version.as_ref(), Some(&original));
        } else {
            assert!(pending[0].bundle_version.is_none());
        }
    }
}

#[test]
fn generation_bound_compaction_keeps_the_final_lost_sequences_exact_bundle() {
    for mismatched_publication in [false, true] {
        let producer = ByteBoundedObservationProducer::new(
            identity("conversation_content"),
            4096,
            8,
            Arc::new(CapturingSink::default()),
        )
        .unwrap();
        assert!(producer.bind_tier2_scope("workspace", "bound-epoch"));
        let initial = bundle("bound-epoch", 1);
        producer.reserve_sequence(Some(initial.as_ref()));
        assert!(!producer.bind_tier2_scope("workspace", "another-epoch"));
        if mismatched_publication {
            producer.reserve_sequence(Some(bundle("other-epoch", 2).as_ref()));
        }
        let final_source = bundle("bound-epoch", 1 + MAX_PENDING_LOSS_RANGES as u64);
        for offset in 0..=MAX_PENDING_LOSS_RANGES {
            let sequence = 10 + 2 * offset as u64;
            let source = bundle("bound-epoch", 1 + offset as u64);
            record_loss_in_bundle(
                &producer.shared,
                ObservationLossWatermark {
                    first_sequence: sequence,
                    last_sequence: sequence,
                    reason: ObservationLossReason::SinkNack,
                },
                Some(source),
            );
        }
        let pending = lock(&producer.shared.pending_loss);
        assert_eq!(pending.len(), 1);
        assert_eq!(
            pending[0].watermark.last_sequence,
            10 + 2 * MAX_PENDING_LOSS_RANGES as u64
        );
        if mismatched_publication {
            assert!(pending[0].bundle_version.is_none());
        } else {
            assert_eq!(pending[0].bundle_version.as_ref(), Some(&final_source));
        }
    }
}
