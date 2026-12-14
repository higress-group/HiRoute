use super::*;

use super::super::super::tests::PrivateWalRoot;

#[test]
fn confirmed_prefix_is_monotonic_durable_and_scoped_to_every_identity_field() {
    let root = PrivateWalRoot::new();
    let wal = Tier1Wal::open(root.path()).unwrap();
    assert_eq!(
        wal.confirmed_prefix("ws", "epoch", "producer", 1).unwrap(),
        0
    );
    wal.record_confirmed_prefix("ws", "epoch", "producer", 1, 0)
        .unwrap();
    assert_eq!(entries(root.path()).unwrap().len(), 1);
    wal.record_confirmed_prefix("ws", "epoch", "producer", 1, 10)
        .unwrap();
    let file = root
        .path()
        .join(prefix_file("ws", "epoch", "producer", 1).unwrap());
    let bytes = fs::read(&file).unwrap();
    wal.record_confirmed_prefix("ws", "epoch", "producer", 1, 5)
        .unwrap();
    wal.record_confirmed_prefix("ws", "epoch", "producer", 1, 10)
        .unwrap();
    assert_eq!(fs::read(&file).unwrap(), bytes);
    drop(wal);
    let reopened = Tier1Wal::open(root.path()).unwrap();
    assert_eq!(
        reopened
            .confirmed_prefix("ws", "epoch", "producer", 1)
            .unwrap(),
        10
    );
    for (workspace, epoch, producer, stream) in [
        ("other", "epoch", "producer", 1),
        ("ws", "restored", "producer", 1),
        ("ws", "epoch", "other", 1),
        ("ws", "epoch", "producer", 2),
    ] {
        assert_eq!(
            reopened
                .confirmed_prefix(workspace, epoch, producer, stream)
                .unwrap(),
            0
        );
    }
    reopened
        .record_confirmed_prefix("ws", "epoch", "producer", 1, 11)
        .unwrap();
    assert_eq!(
        reopened
            .confirmed_prefix("ws", "epoch", "producer", 1)
            .unwrap(),
        11
    );
}

#[test]
fn corrupt_and_wrong_scope_prefix_checkpoints_fail_closed_and_are_preserved() {
    let root = PrivateWalRoot::new();
    let wal = Tier1Wal::open(root.path()).unwrap();
    wal.record_confirmed_prefix("ws", "epoch", "producer", 1, 10)
        .unwrap();
    let file = root
        .path()
        .join(prefix_file("ws", "epoch", "producer", 1).unwrap());
    let original = fs::read(&file).unwrap();
    let other = root
        .path()
        .join(prefix_file("ws", "restored", "producer", 1).unwrap());
    durable::write_private_atomic(&other, &original).unwrap();
    assert!(
        wal.confirmed_prefix("ws", "restored", "producer", 1)
            .is_err()
    );
    assert!(
        wal.record_confirmed_prefix("ws", "restored", "producer", 1, 11)
            .is_err()
    );
    assert_eq!(fs::read(&other).unwrap(), original);
    let mut value: serde_json::Value = serde_json::from_slice(&original).unwrap();
    value["through"] = serde_json::json!(100);
    let corrupt = serde_json::to_vec(&value).unwrap();
    durable::write_private_atomic(&file, &corrupt).unwrap();
    assert!(wal.confirmed_prefix("ws", "epoch", "producer", 1).is_err());
    assert!(
        wal.record_confirmed_prefix("ws", "epoch", "producer", 1, 101)
            .is_err()
    );
    assert_eq!(fs::read(file).unwrap(), corrupt);
}

#[test]
fn invalid_scope_or_stream_cannot_create_a_confirmed_prefix() {
    let root = PrivateWalRoot::new();
    let wal = Tier1Wal::open(root.path()).unwrap();
    for (workspace, epoch, producer, stream) in [
        ("", "epoch", "producer", 1),
        ("ws", "", "producer", 1),
        ("ws", "epoch", "", 1),
        ("ws", "epoch", "producer", 0),
        ("ws", "epoch", "producer", 4),
    ] {
        assert!(
            wal.record_confirmed_prefix(workspace, epoch, producer, stream, 1)
                .is_err()
        );
    }
    assert_eq!(entries(root.path()).unwrap().len(), 1);
}
