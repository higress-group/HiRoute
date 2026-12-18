use super::*;
use crate::replay::OverflowQuota;
use std::sync::atomic::{AtomicUsize, Ordering};

struct TestRoot(PathBuf);

impl TestRoot {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        Self(
            fs::canonicalize(std::env::temp_dir())
                .unwrap()
                .join(format!(
                    "hiroute-tier2-spill-{}-{}-{}",
                    std::process::id(),
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_nanos(),
                    NEXT.fetch_add(1, Ordering::Relaxed),
                )),
        )
    }

    fn open(&self) -> Tier2ContentSpill {
        Tier2ContentSpill::open(&self.0.join("content"), &self.0.join("wal")).unwrap()
    }
}

impl Drop for TestRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn content_root_is_exclusive_until_the_final_factory_clone_closes() {
    let root = TestRoot::new();
    let spill = root.open();
    let factory = spill.factory();
    drop(spill);
    assert!(Tier2ContentSpill::open(&root.0.join("content"), &root.0.join("wal")).is_err());
    drop(factory);
    let reopened = root.open();
    assert!(reopened.recovery().possible_tail_gap);
}

#[test]
fn content_rejects_the_wal_root_and_both_nested_arrangements() {
    let root = TestRoot::new();
    let wal = root.0.join("wal");
    for content in [&wal, &wal.join("content"), &root.0] {
        assert!(matches!(
            Tier2ContentSpill::open(content, &wal),
            Err(ContentSpillError::InvalidRoot)
        ));
    }
    let spill = root.open();
    assert!(spill.check_tier1_root(&root.0.join("content")).is_err());
    assert!(spill.check_tier1_root(&wal).is_ok());
}

#[test]
fn restart_discards_owned_scratch_and_reports_unknown_tail() {
    let root = TestRoot::new();
    drop(root.open());
    let orphan = root.0.join("content/req-0123456789abcdef0123456789abcdef");
    private_fs::prepare_storage_directory(&orphan).unwrap();
    private_fs::write_material(
        &orphan.join("stream-0123456789abcdef01234567.content"),
        &[7; 256],
        private_fs::FileMode::Data,
    )
    .unwrap();
    let spill = root.open();
    let recovery = spill.recovery();
    assert_eq!(recovery.discarded_directories, 1);
    assert_eq!(recovery.discarded_file_bytes, 256);
    assert!(recovery.possible_tail_gap);
    assert!(!orphan.exists());
    let quota = spill.factory().quota().unwrap();
    let writer = spill.factory().writer(Arc::clone(&quota), 1024);
    let range = writer.append(1, b"fresh content").unwrap();
    assert_eq!(range.read().unwrap(), b"fresh content");
    assert!(quota.snapshot().retained_file_bytes <= CONTENT_EMPTY_DIR_BYTES as u64);
}

#[test]
fn foreign_entries_are_preserved_and_prevent_unaccounted_new_writes() {
    let root = TestRoot::new();
    drop(root.open());
    let foreign = root.0.join("content/foreign.txt");
    fs::write(&foreign, b"keep").unwrap();
    assert!(matches!(
        Tier2ContentSpill::open(&root.0.join("content"), &root.0.join("wal")),
        Err(ContentSpillError::RecoveryPending)
    ));
    assert_eq!(fs::read(foreign).unwrap(), b"keep");
}

#[test]
fn live_segment_limit_recovers_after_consumers_release_backing() {
    let root = TestRoot::new();
    let spill = root.open();
    let factory = spill.factory().with_segment_limit_for_test(3);
    let quota = factory.quota().unwrap();
    let writer = factory.writer(Arc::clone(&quota), 56);
    let ranges = (0..3)
        .map(|sequence| writer.append(sequence as u64, b"x").unwrap())
        .collect::<Vec<_>>();
    assert!(matches!(
        writer.append(3, b"x"),
        Err(ReplayError::StructureLimit)
    ));
    assert_eq!(quota.snapshot().live_segments, 3);
    // A new generation uses the same root accounting even if its caller
    // accidentally supplies a fresh quota.
    let second = factory.writer(OverflowQuota::new(CONTENT_EMPTY_DIR_BYTES), 56);
    assert!(matches!(
        second.append(4, b"x"),
        Err(ReplayError::StructureLimit)
    ));
    drop(ranges);
    let range = second.append(5, b"next").unwrap();
    assert_eq!(range.read().unwrap(), b"next");
}

#[cfg(unix)]
#[test]
fn a_replaced_empty_dir_invalidates_held_content_backing() {
    let root = TestRoot::new();
    let spill = root.open();
    let quota = spill.factory().quota().unwrap();
    let writer = spill.factory().writer(quota, 1024);
    let range = writer.append(1, b"old").unwrap();
    fs::rename(root.0.join("content"), root.0.join("retired")).unwrap();
    private_fs::prepare_storage_directory(&root.0.join("content")).unwrap();
    assert!(range.read().is_err());
    assert!(writer.append(2, b"new").is_err());
}

#[test]
fn replay_overlap_is_rejected_before_any_scratch_is_removed() {
    let root = TestRoot::new();
    let content = root.0.join("content");
    private_fs::prepare_storage_directory(&content).unwrap();
    let marker = content.join("keep.raw");
    fs::write(&marker, b"Replay bytes").unwrap();
    assert!(matches!(
        Tier2ContentSpill::open_isolated(&content, &root.0.join("wal"), &content),
        Err(ContentSpillError::InvalidRoot)
    ));
    assert_eq!(fs::read(&marker).unwrap(), b"Replay bytes");
    assert!(!content.join(WRITER_LOCK_FILE).exists());
}

#[test]
fn wal_replay_overlap_is_rejected_before_content_orphan_cleanup() {
    let root = TestRoot::new();
    let content = root.0.join("content");
    let orphan = content.join("req-0123456789abcdef0123456789abcdef");
    private_fs::prepare_storage_directory(&orphan).unwrap();
    let marker = orphan.join("stream-0123456789abcdef01234567.content");
    private_fs::write_material(&marker, b"retained content", private_fs::FileMode::Data).unwrap();
    let wal = root.0.join("wal");
    assert!(matches!(
        Tier2ContentSpill::open_isolated(&content, &wal, &wal),
        Err(ContentSpillError::InvalidRoot)
    ));
    assert_eq!(fs::read(&marker).unwrap(), b"retained content");
    assert!(!content.join(WRITER_LOCK_FILE).exists());
}

#[cfg(unix)]
#[test]
fn a_replay_alias_cannot_share_the_content_root() {
    let root = TestRoot::new();
    let content = root.0.join("content");
    private_fs::prepare_storage_directory(&content).unwrap();
    let alias = root.0.join("alias");
    std::os::unix::fs::symlink(&content, &alias).unwrap();
    assert!(matches!(
        Tier2ContentSpill::open_isolated(&content, &root.0.join("wal"), &alias),
        Err(ContentSpillError::InvalidRoot)
    ));
    assert!(!content.join(WRITER_LOCK_FILE).exists());
}

#[cfg(unix)]
#[test]
fn a_borrowed_public_directory_is_rejected_without_permission_repair() {
    use std::os::unix::fs::PermissionsExt;

    let root = TestRoot::new();
    let content = root.0.join("content");
    private_fs::prepare_storage_directory(&content).unwrap();
    fs::set_permissions(&content, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(matches!(
        Tier2ContentSpill::open(&content, &root.0.join("wal")),
        Err(ContentSpillError::InvalidRoot)
    ));
    assert_eq!(
        fs::metadata(&content).unwrap().permissions().mode() & 0o777,
        0o755
    );
    assert!(!content.join(WRITER_LOCK_FILE).exists());
}
