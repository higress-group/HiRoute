use super::*;
use crate::replay::{ReplayConfig, ReplayManager};
use hiroute_gateway_core::runtime::body::BudgetTree;
use std::time::Duration;

struct TestRoot(std::path::PathBuf);

impl TestRoot {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        Self(
            std::fs::canonicalize(std::env::temp_dir())
                .unwrap()
                .join(format!(
                    "hiroute-overflow-test-{}-{}-{}",
                    std::process::id(),
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_nanos(),
                    NEXT.fetch_add(1, Ordering::Relaxed),
                )),
        )
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TestRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn factory(root: &std::path::Path) -> OverflowFactory {
    let root = root.join("overflow");
    let manager = ReplayManager::open(ReplayConfig {
        root,
        memory_threshold_bytes: 1024,
        record_bytes: 31,
        orphan_ttl: Duration::from_secs(60),
    })
    .unwrap();
    let tree = BudgetTree::new(1024 * 1024, 1024 * 1024).unwrap();
    let request = manager
        .begin_request(tree.stream(1024 * 1024).unwrap())
        .unwrap();
    // The factory must survive without retaining the original business request.
    request.overflow_factory()
}

#[test]
fn consumed_segments_release_without_waiting_for_the_long_request() {
    let root = TestRoot::new();
    let factory = factory(root.path());
    let quota = OverflowQuota::new(4096);
    let writer = factory.writer(Arc::clone(&quota), 128);
    let first = writer.append(1, &[1; 64]).unwrap();
    let second = writer.append(2, &[2; 64]).unwrap();
    let third = writer.append(3, &[3; 64]).unwrap();
    assert_eq!(quota.snapshot().live_segments, 3);
    let pin = first.clone();
    drop(first);
    assert_eq!(quota.snapshot().live_segments, 3);
    assert_eq!(pin.read().unwrap(), vec![1; 64]);
    drop(pin);
    assert_eq!(quota.snapshot().live_segments, 2);
    assert_eq!(second.read().unwrap(), vec![2; 64]);
    drop(second);
    assert_eq!(quota.snapshot().live_segments, 1);
    assert_eq!(third.read().unwrap(), vec![3; 64]);
    writer.seal();
    drop(third);
    let stats = quota.snapshot();
    assert_eq!(stats.live_segments, 0);
    assert_eq!(stats.reserved_disk_bytes, 0);
    assert_eq!(stats.retained_file_bytes, 0);
    assert_eq!(stats.cleanup_failures, 0);
    assert_eq!(stats.created_segments, 3);
    assert!(stats.written_bytes > 3 * 64);
    assert_eq!(stats.read_bytes, stats.written_bytes);
}

#[test]
fn quota_exhaustion_does_not_acknowledge_or_prevent_later_recovery() {
    let root = TestRoot::new();
    let quota = OverflowQuota::new(192);
    let writer = factory(root.path()).writer(Arc::clone(&quota), 128);
    let first = writer.append(41, &[4; 64]).unwrap();
    assert!(matches!(
        writer.append(42, &[5; 64]),
        Err(ReplayError::StructureLimit)
    ));
    assert_eq!(quota.snapshot().reserved_disk_bytes, 120);
    drop(first);
    assert_eq!(quota.snapshot().reserved_disk_bytes, 0);
    let recovered = writer.append(43, &[6; 64]).unwrap();
    assert_eq!(recovered.read().unwrap(), vec![6; 64]);
    writer.seal();
    drop(recovered);
    assert_eq!(quota.snapshot().reserved_disk_bytes, 0);
}

#[test]
fn corrupt_and_truncated_ranges_fail_closed_through_the_held_handle() {
    let root = TestRoot::new();
    let quota = OverflowQuota::new(4096);
    let writer = factory(root.path()).writer(Arc::clone(&quota), 1024);
    let corrupt = writer.append(1, b"unchanged accepted content").unwrap();
    corrupt
        .segment
        .write_at(corrupt.offset + HEADER_BYTES as u64, b"!")
        .unwrap();
    assert!(matches!(corrupt.read(), Err(ReplayError::Integrity)));
    let truncated = writer.append(2, b"another accepted content").unwrap();
    {
        let handle = lock(&truncated.segment.file);
        handle
            .as_ref()
            .unwrap()
            .set_len(truncated.offset + HEADER_BYTES as u64 + 2)
            .unwrap();
    }
    assert!(
        matches!(truncated.read(), Err(ReplayError::Io(error)) if error.kind() == std::io::ErrorKind::UnexpectedEof)
    );
    writer.seal();
    drop((corrupt, truncated));
    assert_eq!(quota.snapshot().reserved_disk_bytes, 0);
}

#[test]
fn a_legal_record_larger_than_the_segment_target_is_read_exactly() {
    let root = TestRoot::new();
    let quota = OverflowQuota::new(16 * 1024 * 1024);
    let writer = factory(root.path()).writer(Arc::clone(&quota), 4 * 1024 * 1024);
    let bytes = vec![b'x'; 5 * 1024 * 1024];
    let record = writer.append(99, &bytes).unwrap();
    assert_eq!(record.len(), bytes.len());
    assert_eq!(record.read().unwrap(), bytes);
    writer.seal();
    drop(record);
    assert_eq!(quota.snapshot().retained_file_bytes, 0);
}

#[cfg(unix)]
#[test]
fn dedicated_content_does_not_reuse_a_slot_after_uncertain_cleanup() {
    use crate::server::core_runtime::observation::tier2::spill::Tier2ContentSpill;

    let root = TestRoot::new();
    let spill =
        Tier2ContentSpill::open(&root.path().join("content"), &root.path().join("wal")).unwrap();
    let quota = spill.factory().quota().unwrap();
    let writer = spill.factory().writer(Arc::clone(&quota), 128);
    let range = writer.append(1, b"retained").unwrap();
    let directory = range.segment.directory.directory.path();
    let entry = std::fs::read_dir(directory)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    std::fs::rename(&entry, directory.join("renamed.content")).unwrap();
    std::fs::write(&entry, b"replacement").unwrap();
    // A nested foreign entry makes whole-directory cleanup refuse deletion.
    std::fs::create_dir(directory.join("foreign")).unwrap();
    writer.seal();
    drop(range);
    assert_eq!(quota.snapshot().live_segments, 1);
    assert!(quota.snapshot().reserved_disk_bytes > 0);
    drop(writer);
    assert_eq!(quota.snapshot().live_segments, 1);
    assert!(quota.snapshot().reserved_disk_bytes > 0);
    assert!(quota.snapshot().cleanup_failures > 0);
}

#[test]
fn dedicated_content_generations_share_bytes_until_old_ranges_are_released() {
    use crate::server::core_runtime::observation::tier2::spill::Tier2ContentSpill;

    let root = TestRoot::new();
    let spill =
        Tier2ContentSpill::open(&root.path().join("content"), &root.path().join("wal")).unwrap();
    let mut factory = spill.factory();
    // The byte admission algorithm is independent of the production 512 MiB
    // setting. A small quota makes overlapping generation ownership observable.
    factory.content_quota = Some(OverflowQuota::new(192));
    let quota = factory.quota().unwrap();
    let old = factory.writer(OverflowQuota::new(4096), 128);
    let newer = factory.clone().writer(OverflowQuota::new(4096), 128);
    let range = old.append(1, &[1; 64]).unwrap();
    assert_eq!(quota.snapshot().reserved_disk_bytes, 120);
    assert!(matches!(
        newer.append(1, &[2; 64]),
        Err(ReplayError::StructureLimit)
    ));
    old.seal();
    drop(old);
    assert_eq!(range.read().unwrap(), vec![1; 64]);
    assert_eq!(quota.snapshot().reserved_disk_bytes, 120);
    drop(range);
    assert_eq!(quota.snapshot().reserved_disk_bytes, 0);
    let current = newer.append(2, &[3; 64]).unwrap();
    assert_eq!(current.read().unwrap(), vec![3; 64]);
    assert_eq!(quota.snapshot().reserved_disk_bytes, 120);
}

#[cfg(unix)]
#[test]
fn a_substituted_content_root_is_rejected_before_foreign_scratch_cleanup() {
    use hiroute_diagnostics::files::{PrivateDir, WRITER_LOCK_FILE};

    let root = TestRoot::new();
    let content = root.path().join("content");
    let directory = PrivateDir::open_or_create(&content).unwrap();
    let expected = directory.storage_identity().unwrap();
    let lock = directory.open_lock(WRITER_LOCK_FILE).unwrap();
    lock.try_lock_exclusive().unwrap();
    std::fs::rename(&content, root.path().join("original")).unwrap();
    let replacement = PrivateDir::open_or_create(&content).unwrap();
    let foreign = replacement
        .child_dir("req-0123456789abcdef0123456789abcdef")
        .unwrap();
    let marker = foreign
        .path()
        .join("stream-0123456789abcdef01234567.content");
    std::fs::write(&marker, b"foreign scratch").unwrap();
    assert!(matches!(
        OverflowFactory::open_content_root(
            &content,
            Arc::new(lock),
            OverflowQuota::new(4096),
            expected
        ),
        Err(ReplayError::UnsafePath)
    ));
    assert_eq!(std::fs::read(marker).unwrap(), b"foreign scratch");
}

#[cfg(unix)]
#[test]
fn replacing_the_path_after_open_cannot_redirect_held_content_cleanup() {
    use crate::server::core_runtime::observation::tier2::spill::Tier2ContentSpill;
    use hiroute_diagnostics::files::PrivateDir;
    use hiroute_platform::private_fs;

    let root = TestRoot::new();
    let content = root.path().join("content");
    let spill = Tier2ContentSpill::open(&content, &root.path().join("wal")).unwrap();
    let factory = spill.factory();
    let name = "req-0123456789abcdef0123456789abcdef";
    let original = PrivateDir::open_existing(&content)
        .unwrap()
        .child_dir(name)
        .unwrap();
    let expected = original.storage_identity().unwrap();
    let marker_name = "stream-0123456789abcdef01234567.content";
    std::fs::write(original.path().join(marker_name), b"original scratch").unwrap();
    let retired = root.path().join("retired");
    std::fs::rename(&content, &retired).unwrap();
    private_fs::prepare_storage_directory(&content).unwrap();
    let replacement = PrivateDir::open_existing(&content)
        .unwrap()
        .child_dir(name)
        .unwrap();
    std::fs::write(replacement.path().join(marker_name), b"replacement scratch").unwrap();
    assert!(factory.discard_content_orphan(name, expected).is_err());
    assert_eq!(
        std::fs::read(retired.join(name).join(marker_name)).unwrap(),
        b"original scratch"
    );
    assert_eq!(
        std::fs::read(replacement.path().join(marker_name)).unwrap(),
        b"replacement scratch"
    );
}
