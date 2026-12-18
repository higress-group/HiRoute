use super::*;
use base64::Engine;
use serde_json::json;

use super::super::tests::PrivateWalRoot;

fn record(sequence: u64) -> WalRecord {
    let event = format!("event-{sequence}");
    let envelope = serde_json::to_vec(&json!({
        "workspace_id":"workspace", "request_id":"request", "task_id":"task", "run_id":"run",
        "producer_epoch":"producer-epoch", "source_event_id":event,
        "plan_id":"plan", "plan_revision":"1", "publication_ref":"publication",
        "harness_id":"test", "protocol_kind":"responses"
    }))
    .unwrap();
    WalRecord {
        identity: ObservationFeedbackIdentityV1 {
            channel: "run_relation".into(),
            producer_id: "producer".into(),
            producer_epoch: "producer-epoch".into(),
            stream_id: "stream".into(),
        },
        sequence,
        event_id: event,
        request_id: Some("request".into()),
        bundle_version: Some(WalBundleVersion {
            workspace_id: "workspace".into(),
            control_epoch: "control".into(),
            bundle_revision: 1,
            bundle_sha256: vec![1; 32],
        }),
        envelope_schema: "hiroute.domain.run-observation-link/v1".into(),
        envelope_sha256: digest(&envelope),
        envelope_base64: base64::engine::general_purpose::STANDARD.encode(envelope),
        gap: false,
    }
}

#[test]
fn partial_ack_survives_reopen_and_full_ack_reclaims_exact_segment() {
    let root = PrivateWalRoot::new();
    let wal = Tier1Wal::open(root.path()).unwrap();
    let original = vec![record(1), record(2), record(3)];
    wal.write_segment(original.clone()).unwrap();
    let path = wal.pending_segments().unwrap().remove(0);
    let sent = wal.read_segment(&path).unwrap();
    let immutable = fs::read(&path).unwrap();
    wal.acknowledge_segment(&sent, &BTreeSet::from([0]))
        .unwrap();
    assert_eq!(fs::read(&path).unwrap(), immutable);
    drop(wal);
    let reopened = Tier1Wal::open(root.path()).unwrap();
    let sent = reopened.read_segment(&path).unwrap();
    assert_eq!(sent.records, original);
    assert_eq!(sent.acknowledged, BTreeSet::from([0]));
    let mut pending = Vec::new();
    reopened
        .visit_pending(|records| {
            pending.extend_from_slice(records);
            Ok(())
        })
        .unwrap();
    assert_eq!(pending, original[1..]);
    reopened
        .acknowledge_segment(&sent, &BTreeSet::from([1, 2]))
        .unwrap();
    assert!(reopened.pending_segments().unwrap().is_empty());
    assert!(!path.exists());
    drop(reopened);
    assert!(
        Tier1Wal::open(root.path())
            .unwrap()
            .pending_segments()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn fully_acknowledged_crash_checkpoint_finishes_reclamation_after_reopen() {
    let root = PrivateWalRoot::new();
    let wal = Tier1Wal::open(root.path()).unwrap();
    wal.write_segment(vec![record(1)]).unwrap();
    let path = wal.pending_segments().unwrap().remove(0);
    let name = path.file_name().unwrap().to_str().unwrap();
    let mut ack = SegmentAck {
        schema_version: ACK_SCHEMA.into(),
        segment: name.into(),
        acknowledged: BTreeSet::from([0]),
        sha256: String::new(),
    };
    ack.sha256 = ack.checksum().unwrap();
    // Exact durable checkpoint immediately before unlinking the fully ACKed segment.
    wal.publish_ack(&format!("{name}.ack"), &serde_json::to_vec(&ack).unwrap())
        .unwrap();
    drop(wal);
    let reopened = Tier1Wal::open(root.path()).unwrap();
    let sent = reopened.read_segment(&path).unwrap();
    assert_eq!(sent.acknowledged, BTreeSet::from([0]));
    let mut count = 0;
    reopened
        .visit_pending(|records| {
            count += records.len();
            Ok(())
        })
        .unwrap();
    assert_eq!(count, 0);
    reopened
        .acknowledge_segment(&sent, &BTreeSet::new())
        .unwrap();
    assert!(!path.exists());
}

#[test]
fn invalid_ack_indices_and_corrupt_checkpoint_preserve_original_data() {
    let root = PrivateWalRoot::new();
    let wal = Tier1Wal::open(root.path()).unwrap();
    wal.write_segment(vec![record(1)]).unwrap();
    let path = wal.pending_segments().unwrap().remove(0);
    let sent = wal.read_segment(&path).unwrap();
    let original = fs::read(&path).unwrap();
    assert!(
        wal.acknowledge_segment(&sent, &BTreeSet::from([1]))
            .is_err()
    );
    let ack_path = PathBuf::from(format!("{}.ack", path.display()));
    durable::write_private_atomic(&ack_path, b"damaged").unwrap();
    assert!(wal.read_segment(&path).is_err());
    assert!(
        wal.acknowledge_segment(&sent, &BTreeSet::from([0]))
            .is_err()
    );
    assert_eq!(fs::read(&path).unwrap(), original);
    assert_eq!(fs::read(ack_path).unwrap(), b"damaged");
}

#[test]
fn a_replacement_segment_cannot_be_deleted_using_an_earlier_send_token() {
    let root = PrivateWalRoot::new();
    let wal = Tier1Wal::open(root.path()).unwrap();
    wal.write_segment(vec![record(1)]).unwrap();
    let path = wal.pending_segments().unwrap().remove(0);
    let sent = wal.read_segment(&path).unwrap();
    let bytes = fs::read(&path).unwrap();
    durable::write_private_atomic(&path, &bytes).unwrap();
    assert!(
        wal.acknowledge_segment(&sent, &BTreeSet::from([0]))
            .is_err()
    );
    assert_eq!(fs::read(&path).unwrap(), bytes);
}

#[test]
fn orphan_ack_reserves_its_ordinal_and_cannot_hide_new_records() {
    let root = PrivateWalRoot::new();
    let wal = Tier1Wal::open(root.path()).unwrap();
    wal.write_segment(vec![record(1)]).unwrap();
    let path = wal.pending_segments().unwrap().remove(0);
    let name = path.file_name().unwrap().to_str().unwrap();
    let mut ack = SegmentAck {
        schema_version: ACK_SCHEMA.into(),
        segment: name.into(),
        acknowledged: BTreeSet::from([0]),
        sha256: String::new(),
    };
    ack.sha256 = ack.checksum().unwrap();
    wal.publish_ack(&format!("{name}.ack"), &serde_json::to_vec(&ack).unwrap())
        .unwrap();
    let (held, _) = wal.read_held(name, MAX_SEGMENT_BYTES).unwrap();
    wal.directory
        .remove_verified(name, held.identity())
        .unwrap();
    wal.directory.sync().unwrap();
    drop(wal);
    let reopened = Tier1Wal::open(root.path()).unwrap();
    reopened.write_segment(vec![record(1)]).unwrap();
    let next = reopened.pending_segments().unwrap().remove(0);
    assert_eq!(segment_name(&next).unwrap().0, 2);
    assert!(
        reopened
            .read_segment(&next)
            .unwrap()
            .acknowledged
            .is_empty()
    );
}
