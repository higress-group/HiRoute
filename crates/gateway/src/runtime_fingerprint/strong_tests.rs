use super::*;

#[test]
fn shared_fingerprints_match_hmac_on_original_bytes_and_separate_epochs() {
    let mode = FingerprintMode::shared(9, [23; 32]);
    let content = b"canonical complete content";
    let mut oracle = <Hmac<Sha256> as Mac>::new_from_slice(&[23; 32]).unwrap();
    oracle.update(b"hiroute-shared-equality/hmac-sha256-v1");
    oracle.update(&9u64.to_be_bytes());
    oracle.update(content);
    let expected: [u8; 32] = oracle.finalize().into_bytes().into();
    assert_eq!(mode.digest(content), expected);
    assert_ne!(
        mode.digest(content),
        mode.digest(RuntimeHash::digest(content))
    );
    assert_ne!(
        mode.digest(content),
        FingerprintMode::shared(10, [23; 32]).digest(content)
    );
    assert_ne!(
        mode.digest(content),
        FingerprintMode::shared(9, [24; 32]).digest(content)
    );
    let mut incremental = RuntimeHash::with_mode(&mode);
    for bytes in content.chunks(3) {
        incremental.update(bytes);
    }
    assert_eq!(incremental.finalize(), expected);
    let stamp = mode.stamp().unwrap();
    let json = serde_json::to_value(stamp).unwrap();
    assert_eq!(
        json,
        serde_json::json!({"algorithm":"hmac-sha256", "input_version":1, "key_epoch":9})
    );
    assert_eq!(
        serde_json::from_value::<FingerprintStamp>(json).unwrap(),
        stamp
    );
    assert_eq!(FingerprintMode::Local.stamp(), None);
}

#[test]
fn shared_fingerprints_reference_rereads_original_spilled_bytes_without_local_cache() {
    let (root, manager, replay) = replay();
    let bytes = "完整历史与长参数".repeat(500);
    let reference = replay.store_content(bytes.as_bytes()).unwrap();
    // Warm the Local cache, then prove strong operations do not use/populate it.
    let local = replay.runtime_fingerprint(&reference).unwrap();
    let count = replay.runtime_fingerprint_computations();
    let mode = FingerprintMode::shared(1, [7; 32]);
    assert_eq!(
        mode.reference(&replay, &reference),
        Some(mode.digest(bytes.as_bytes()))
    );
    assert_ne!(
        mode.reference(&replay, &reference),
        Some(mode.digest(local))
    );
    assert_eq!(replay.runtime_fingerprint_computations(), count);
    let unknown = crate::content_ref::ContentRef::new(99999, 0, 5, 5);
    assert_eq!(mode.reference(&replay, &unknown), None);
    drop(replay);
    drop(manager);
    std::fs::remove_dir_all(root).unwrap();
}

pub(crate) fn replay() -> (
    std::path::PathBuf,
    crate::replay::ReplayManager,
    crate::replay::ReplayStore,
) {
    use crate::replay::{ReplayConfig, ReplayManager};
    use hiroute_gateway_core::runtime::body::BudgetTree;
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "hiroute-strong-reference-{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let manager = ReplayManager::open(ReplayConfig {
        root: root.clone(),
        memory_threshold_bytes: 64,
        record_bytes: 31,
        orphan_ttl: std::time::Duration::from_secs(60),
    })
    .unwrap();
    let replay = manager
        .begin_request(
            BudgetTree::new(8 * 1024 * 1024, 8 * 1024 * 1024)
                .unwrap()
                .stream(8 * 1024 * 1024)
                .unwrap(),
        )
        .unwrap();
    (root, manager, replay)
}

#[test]
fn parallel_strong_replay_fixtures_never_share_a_directory() {
    let fixtures = std::thread::scope(|scope| {
        let started = std::sync::Arc::new(std::sync::Barrier::new(16));
        let handles = (0..16)
            .map(|_| {
                let started = started.clone();
                scope.spawn(move || {
                    started.wait();
                    replay()
                })
            })
            .collect::<Vec<_>>();
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect::<Vec<_>>()
    });
    let roots = fixtures
        .iter()
        .map(|(root, _, _)| root)
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(roots.len(), fixtures.len());
    for (root, manager, replay) in fixtures {
        drop(replay);
        drop(manager);
        std::fs::remove_dir_all(root).unwrap();
    }
}
