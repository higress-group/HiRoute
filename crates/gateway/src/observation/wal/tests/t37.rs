// Adapted from T37-loss-contract-ato/producer/t37_tests.rs.
// These source-only host vectors retain their WAL and replay evidence.
use super::super::super::{
    ObservationFeedbackIdentityV1, ProducerDescriptorV1, producer::receiver_unavailable_nack,
};
use super::*;

fn t37_native(producer: ProducerDescriptorV1, sequence: u64) -> serde_json::Value {
    let mut envelope = native(producer, sequence);
    // T94's native receiver requires an absent proof to remain incomplete.
    envelope["complete"] = json!(false);
    assert!(hiroute_domain::WorkspaceId::parse("workspace-1").is_ok());
    envelope
}

fn t37_root(name: &str) -> PathBuf {
    let base = PathBuf::from(std::env::var_os("HIROUTE_T37_EVIDENCE").expect("evidence root"));
    assert!(base.is_absolute());
    let root = base.join(name);
    fs::create_dir(&root).expect("fresh case directory required");
    fs::canonicalize(root).unwrap()
}

fn t37_register(wal: &Tier1Wal, channel: &ChannelProducer) {
    let native = channel.identity().unwrap();
    let identities = ["execution_fact", "run_relation"]
        .into_iter()
        .map(|channel| ObservationFeedbackIdentityV1 {
            channel: channel.into(),
            producer_id: format!("t37-{channel}"),
            producer_epoch: format!("t37-epoch-{channel}"),
            stream_id: format!("t37-stream-{channel}"),
        })
        .chain(std::iter::once(native))
        .collect();
    wal.register_producers(identities).unwrap();
}

fn t37_export(wal: &Tier1Wal, name: &str) -> Vec<WalRecord> {
    use std::io::Write;
    let base = PathBuf::from(std::env::var_os("HIROUTE_T37_EVIDENCE").unwrap());
    let mut output = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(base.join(format!("{name}.jsonl")))
        .unwrap();
    writeln!(
        output,
        "{}",
        serde_json::to_string(&wal.producer_registrations().unwrap()).unwrap()
    )
    .unwrap();
    let mut recovered = Vec::new();
    wal.visit_pending(|records| {
        for record in records {
            writeln!(output, "{}", serde_json::to_string(record).unwrap())?;
            recovered.push(record.clone());
        }
        Ok(())
    })
    .unwrap();
    output.sync_all().unwrap();
    recovered
}

#[test]
#[ignore = "requires fresh HIROUTE_T37_EVIDENCE and explicit host vector driver"]
fn t37_exact_event_too_large() {
    let root = t37_root("exact-event-too-large");
    let wal = Tier1Wal::open(&root).unwrap();
    let channel = producer(wal.clone(), "native_continuation");
    t37_register(&wal, &channel);
    channel.publish(|p, s, _| t37_native(p, s));
    channel.drain(Duration::from_secs(5)).unwrap();
    // The existing producer allocates sequence 2 before rejecting its encoded size.
    channel.publish(|p, s, _| {
        let mut envelope = t37_native(p, s);
        envelope["ids"] = json!(["x".repeat(2 * 1024 * 1024)]);
        envelope
    });
    channel.drain(Duration::from_secs(5)).unwrap();
    channel.publish(|p, s, _| t37_native(p, s));
    channel.drain(Duration::from_secs(5)).unwrap();
    let records = t37_export(&wal, "exact-event-too-large");
    assert_eq!(
        records
            .iter()
            .filter(|r| !r.gap)
            .map(|r| r.sequence)
            .collect::<Vec<_>>(),
        [1, 3]
    );
    let gaps = records.iter().filter(|r| r.gap).collect::<Vec<_>>();
    assert_eq!(gaps.len(), 1);
    assert!(gaps[0].bundle_version.is_none());
    let gap: serde_json::Value = serde_json::from_slice(&gaps[0].envelope().unwrap()).unwrap();
    assert_eq!(
        gap["loss_watermark"],
        json!({"first_sequence":2,"last_sequence":2,"reason":"event_too_large"})
    );
}

struct T37WriteThenLoseAck {
    wal: Arc<Tier1Wal>,
}

impl ObservationRecordSink for T37WriteThenLoseAck {
    fn deliver(&self, record: &ObservationRecord) -> Result<ObservationAck, ObservationNack> {
        let acknowledgement = self.wal.deliver(record)?;
        if !record.is_gap_heartbeat() && record.stamp().sequence == 2 {
            // Real segment and durable barriers completed before the injected lost reply.
            return Err(receiver_unavailable_nack(record, true));
        }
        Ok(acknowledgement)
    }
}

#[test]
#[ignore = "requires fresh HIROUTE_T37_EVIDENCE and explicit host vector driver"]
fn t37_recovered_data_overlaps_uncertain_write_loss() {
    let root = t37_root("uncertain-write");
    let wal = Tier1Wal::open(&root).unwrap();
    let channel = ChannelProducer::new(
        ObservationProducerIdentity {
            channel: "native_continuation".into(),
            component: "t37".into(),
            revision: "1".into(),
            producer_id: "t37-native".into(),
            producer_epoch: "t37-native-epoch".into(),
            stream_id: "t37-native-stream".into(),
        },
        512 * 1024,
        Arc::new(T37WriteThenLoseAck { wal: wal.clone() }),
        Default::default(),
        hiroute_diagnostics::event::ObservationChannel::Facts,
    )
    .in_bundle(Some(bundle(1)));
    t37_register(&wal, &channel);
    for _ in 0..3 {
        channel.publish(|p, s, _| t37_native(p, s));
        channel.drain(Duration::from_secs(5)).unwrap();
    }
    let records = t37_export(&wal, "uncertain-write");
    assert_eq!(
        records
            .iter()
            .filter(|r| !r.gap)
            .map(|r| r.sequence)
            .collect::<Vec<_>>(),
        [1, 2, 3]
    );
    let gaps = records.iter().filter(|r| r.gap).collect::<Vec<_>>();
    assert_eq!(gaps.len(), 1);
    assert_eq!(gaps[0].sequence, 2);
    assert!(gaps[0].bundle_version.is_none());
    let gap: serde_json::Value = serde_json::from_slice(&gaps[0].envelope().unwrap()).unwrap();
    assert_eq!(gap["loss_watermark"]["first_sequence"], 2);
    assert_eq!(gap["loss_watermark"]["last_sequence"], 2);
}

#[test]
#[ignore = "SIGKILL child, run only through the explicit T37 host vector driver"]
fn t37_registration_crash_child() {
    if std::env::var_os("HIROUTE_T37_CRASH_CHILD").is_none() {
        return;
    }
    let root = t37_root("registered-before-first-event");
    let wal = Tier1Wal::open(&root).unwrap();
    let channel = ChannelProducer::new(
        ObservationProducerIdentity {
            channel: "native_continuation".into(),
            component: "t37".into(),
            revision: "1".into(),
            producer_id: "t37-crash-native".into(),
            producer_epoch: "t37-crash-native-epoch".into(),
            stream_id: "t37-crash-native-stream".into(),
        },
        512 * 1024,
        Arc::new(T37BlockBeforeFirstWrite { wal: wal.clone() }),
        Default::default(),
        hiroute_diagnostics::event::ObservationChannel::Facts,
    )
    .in_bundle(Some(bundle(1)));
    t37_register(&wal, &channel);
    channel.publish(|p, s, _| t37_native(p, s));
    loop {
        std::thread::park();
    }
}

struct T37BlockBeforeFirstWrite {
    wal: Arc<Tier1Wal>,
}

impl ObservationRecordSink for T37BlockBeforeFirstWrite {
    fn deliver(&self, record: &ObservationRecord) -> Result<ObservationAck, ObservationNack> {
        assert!(!record.is_gap_heartbeat());
        assert_eq!(record.stamp().sequence, 1);
        assert_eq!(self.wal.producer_registrations().unwrap().len(), 1);
        // The real queue delivered this volatile record to its worker. Pause before
        // invoking the durable sink, and let the driver kill this whole process.
        fs::write(
            self.wal
                .root
                .parent()
                .unwrap()
                .join("t37-registration-ready"),
            b"registered-and-first-record-blocked-before-wal-write",
        )
        .unwrap();
        loop {
            std::thread::park();
        }
    }
}

#[test]
#[ignore = "requires the completed SIGKILL phase from the T37 host vector driver"]
fn t37_recover_registered_empty() {
    let base = PathBuf::from(std::env::var_os("HIROUTE_T37_EVIDENCE").unwrap());
    let wal = Tier1Wal::open(&base.join("registered-before-first-event")).unwrap();
    let registrations = wal.producer_registrations().unwrap();
    assert_eq!(registrations.len(), 1);
    assert_eq!(registrations[0].identities.len(), 3);
    assert!(registrations[0].possible_tail_gap);
    assert!(t37_export(&wal, "registered-before-first-event").is_empty());
}

struct T37GateFirstRecord {
    wal: Arc<Tier1Wal>,
    ready: std::sync::mpsc::SyncSender<()>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
}

impl ObservationRecordSink for T37GateFirstRecord {
    fn deliver(&self, record: &ObservationRecord) -> Result<ObservationAck, ObservationNack> {
        if !record.is_gap_heartbeat() && record.stamp().sequence == 1 {
            self.ready.send(()).unwrap();
            self.release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
        }
        self.wal.deliver(record)
    }
}

#[test]
#[ignore = "requires fresh HIROUTE_T37_EVIDENCE and explicit host vector driver"]
fn t37_exact_queue_bytes_exceeded() {
    let root = t37_root("queue-full");
    let wal = Tier1Wal::open(&root).unwrap();
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let channel = ChannelProducer::new(
        ObservationProducerIdentity {
            channel: "native_continuation".into(),
            component: "t37".into(),
            revision: "1".into(),
            producer_id: "t37-queue-native".into(),
            producer_epoch: "t37-queue-native-epoch".into(),
            stream_id: "t37-queue-native-stream".into(),
        },
        4096,
        Arc::new(T37GateFirstRecord {
            wal: wal.clone(),
            ready: ready_tx,
            release: Mutex::new(release_rx),
        }),
        Default::default(),
        hiroute_diagnostics::event::ObservationChannel::Facts,
    )
    .in_bundle(Some(bundle(1)));
    t37_register(&wal, &channel);
    channel.publish(|p, s, _| t37_native(p, s));
    ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let mut admitted = vec![1];
    // Every envelope individually fits the byte limit. The blocked first sink
    // keeps the production queue's credits occupied until a later publish drops.
    let dropped = (2..=32)
        .find(|sequence| {
            if channel.publish_with_credit(None, None, 0, |p, s, _| {
                assert_eq!(s, *sequence);
                t37_native(p, s)
            }) {
                admitted.push(*sequence);
                false
            } else {
                true
            }
        })
        .expect("bounded queue must refuse a record before its 32nd publish");
    release_tx.send(()).unwrap();
    channel.drain(Duration::from_secs(5)).unwrap();
    channel.publish(|p, s, _| {
        assert_eq!(s, dropped + 1);
        t37_native(p, s)
    });
    channel.drain(Duration::from_secs(5)).unwrap();
    admitted.push(dropped + 1);
    let records = t37_export(&wal, "queue-full");
    assert_eq!(
        records
            .iter()
            .filter(|row| !row.gap)
            .map(|row| row.sequence)
            .collect::<Vec<_>>(),
        admitted
    );
    let gaps = records.iter().filter(|row| row.gap).collect::<Vec<_>>();
    assert_eq!(gaps.len(), 1);
    let gap: serde_json::Value = serde_json::from_slice(&gaps[0].envelope().unwrap()).unwrap();
    assert_eq!(
        gap["loss_watermark"],
        json!({
            "first_sequence": dropped,
            "last_sequence": dropped,
            "reason": "queue_bytes_exceeded"
        })
    );
}

#[cfg(unix)]
#[test]
#[ignore = "fills an explicitly supplied dedicated filesystem of at most 128 MiB"]
fn t37_real_wal_enospc() {
    use std::io::Write;
    use std::os::unix::fs::MetadataExt;
    use std::time::Instant;

    let evidence = PathBuf::from(std::env::var_os("HIROUTE_T37_EVIDENCE").unwrap());
    let mount = PathBuf::from(
        std::env::var_os("HIROUTE_T37_WAL_FULL_MOUNT").expect("dedicated small filesystem"),
    );
    assert!(mount.is_absolute());
    let mount = fs::canonicalize(mount).unwrap();
    assert_ne!(
        fs::metadata(&mount).unwrap().dev(),
        fs::metadata(&evidence).unwrap().dev()
    );
    let parent = mount
        .parent()
        .expect("a dedicated test mount below the filesystem root");
    assert_ne!(
        fs::metadata(parent).unwrap().dev(),
        fs::metadata(&mount).unwrap().dev(),
        "supply the mountpoint itself"
    );
    assert!(
        fs::read_dir(&mount)
            .unwrap()
            .all(|entry| entry.unwrap().file_name() == "lost+found"),
        "dedicated test mount must be empty"
    );
    let info = rustix::fs::statvfs(&mount).unwrap();
    let size = u128::from(info.f_blocks) * u128::from(info.f_frsize);
    assert!(
        size > 0 && size <= 128 * 1024 * 1024,
        "dedicated filesystem must be <=128 MiB"
    );
    let root = mount.join("t37-wal-full");
    fs::create_dir(&root).expect("fresh exclusively owned mount case directory");
    let wal = Tier1Wal::open(&root.join("wal")).unwrap();
    let channel = producer(wal.clone(), "native_continuation");
    t37_register(&wal, &channel);
    channel.publish(|p, s, _| t37_native(p, s));
    channel.drain(Duration::from_secs(5)).unwrap();

    let filler_path = root.join("owned-enospc-filler");
    let mut filler = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&filler_path)
        .unwrap();
    // Release only this test's filler even when a pressure assertion panics.
    struct RemoveOnDrop(PathBuf);
    impl Drop for RemoveOnDrop {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }
    let cleanup = RemoveOnDrop(filler_path);
    let block = vec![0; 4096];
    let failure = (0..=128 * 1024 * 1024 / block.len())
        .find_map(|_| {
            filler
                .write_all(&block)
                .and_then(|()| filler.sync_all())
                .err()
        })
        .expect("bounded dedicated filesystem must reach ENOSPC");
    assert_eq!(failure.raw_os_error(), Some(libc::ENOSPC));
    channel.publish(|p, s, _| t37_native(p, s));
    let deadline = Instant::now() + Duration::from_secs(5);
    let live = loop {
        let declarations = wal.pending_loss_declarations().unwrap();
        if !declarations.is_empty() {
            break declarations;
        }
        assert!(
            Instant::now() < deadline,
            "full WAL must expose live exact loss"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    for declaration in &live {
        let gap: serde_json::Value =
            serde_json::from_slice(&declaration.envelope().unwrap()).unwrap();
        assert_eq!(gap["loss_watermark"]["first_sequence"], 2);
        assert_eq!(gap["loss_watermark"]["last_sequence"], 2);
        assert!(declaration.bundle_version.is_none());
    }
    let before = t37_export(&wal, "wal-full-before-release");
    assert_eq!(before.iter().filter(|row| row.gap).count(), 0);
    assert_eq!(
        before
            .iter()
            .filter(|row| !row.gap)
            .map(|row| row.sequence)
            .collect::<Vec<_>>(),
        [1]
    );
    let mut output = fs::OpenOptions::new()
        .append(true)
        .open(evidence.join("wal-full-before-release.jsonl"))
        .unwrap();
    for declaration in live {
        writeln!(output, "{}", serde_json::to_string(&declaration).unwrap()).unwrap();
    }
    output.sync_all().unwrap();
    // Release only this test's filler. Its WAL and captured evidence remain intact.
    drop(filler);
    drop(cleanup);
    channel.drain(Duration::from_secs(5)).unwrap();
    channel.publish(|p, s, _| t37_native(p, s));
    channel.drain(Duration::from_secs(5)).unwrap();
    let recovered = t37_export(&wal, "wal-full-after-release");
    assert_eq!(
        recovered
            .iter()
            .filter(|row| !row.gap)
            .map(|row| row.sequence)
            .collect::<Vec<_>>(),
        [1, 3]
    );
    assert!(recovered.iter().any(|row| row.gap && row.sequence == 2));
}
