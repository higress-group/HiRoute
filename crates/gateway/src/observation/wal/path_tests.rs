use super::tests::PrivateWalRoot;
use super::*;

#[test]
fn isolated_open_rejects_shared_and_nested_replay_before_creating_wal_files() {
    let root = PrivateWalRoot::new();
    let wal = root.path().join("wal");
    for (wal_root, replay_root) in [
        (wal.clone(), wal.clone()),
        (wal.clone(), wal.join("replay")),
        (wal.join("nested"), wal.clone()),
    ] {
        assert!(matches!(
            Tier1Wal::open_isolated(&wal_root, &replay_root),
            Err(WalError::Invalid)
        ));
        assert!(!wal.exists());
    }
}

#[test]
fn isolated_open_keeps_sibling_wal_and_replay_directories_independent() {
    let root = PrivateWalRoot::new();
    let replay = root.path().join("replay");
    private_fs::prepare_storage_directory(&replay).unwrap();
    let marker = replay.join("keep.raw");
    fs::write(&marker, b"request-owned replay").unwrap();
    let wal_root = root.path().join("wal");
    let wal = Tier1Wal::open_isolated(&wal_root, &replay).unwrap();
    assert_eq!(fs::read(&marker).unwrap(), b"request-owned replay");
    assert!(wal.pending_segments().unwrap().is_empty());
    assert!(wal.check_replay_root(&wal_root).is_err());
    assert!(wal.check_replay_root(&replay).is_ok());
}

#[cfg(unix)]
#[test]
fn isolated_open_rejects_a_replay_alias_without_changing_existing_files() {
    let root = PrivateWalRoot::new();
    let wal_root = root.path().join("wal");
    private_fs::prepare_storage_directory(&wal_root).unwrap();
    let marker = wal_root.join("keep.raw");
    fs::write(&marker, b"preserved bytes").unwrap();
    let replay = root.path().join("replay-alias");
    std::os::unix::fs::symlink(&wal_root, &replay).unwrap();
    assert!(matches!(
        Tier1Wal::open_isolated(&wal_root, &replay),
        Err(WalError::Invalid)
    ));
    assert_eq!(fs::read(&marker).unwrap(), b"preserved bytes");
    assert!(!wal_root.join(WRITER_LOCK_FILE).exists());
}
