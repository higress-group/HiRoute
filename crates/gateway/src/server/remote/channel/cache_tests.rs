use super::*;
use std::sync::atomic::{AtomicU64, Ordering};
struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "hiroute-node-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&p).unwrap();
        Self(p)
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn registration_token_is_bounded_and_never_becomes_bearer_metadata() {
    let directory = Directory::new();
    let path = directory.0.join("join.token");
    std::fs::write(&path, "secret-token\n").unwrap();
    assert_eq!(
        read_join_token(&path).await.unwrap().as_str(),
        "secret-token"
    );
    for invalid in ["", "a b", "line\nbreak", "非ASCII"] {
        std::fs::write(&path, invalid).unwrap();
        assert!(read_join_token(&path).await.is_err());
    }
    std::fs::write(&path, vec![b'a'; 4097]).unwrap();
    assert!(read_join_token(&path).await.is_err());
    let channel = ManagementChannel::new(
        "https://localhost".parse().unwrap(),
        "ca".into(),
        path,
        Duration::from_secs(1),
    )
    .unwrap();
    assert!(!channel.request(()).metadata().contains_key("authorization"));
}

#[test]
fn fixed_identity_is_private_origin_bound_and_exclusively_owned() {
    let directory = Directory::new();
    let path = directory.0.join("identity");
    let channel = ManagementChannel::new(
        "https://management.test".parse().unwrap(),
        "ca".into(),
        "join".into(),
        Duration::from_secs(1),
    )
    .unwrap()
    .with_identity_directory(path.clone())
    .unwrap();
    assert!(matches!(
        IdentityDirectory::open(&path),
        Err(ManagementChannelError::IdentityInUse)
    ));
    let first = channel.load_identity().unwrap();
    channel.persist(&first).unwrap();
    let second = channel.load_identity().unwrap();
    assert_eq!(first.key.node_id, second.key.node_id);
    assert!(second.workspace.is_none());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(path.join("node.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o077,
            0
        );
    }
    drop(channel);
    let another = ManagementChannel::new(
        "https://other.test".parse().unwrap(),
        "ca".into(),
        "join".into(),
        Duration::from_secs(1),
    )
    .unwrap()
    .with_identity_directory(path)
    .unwrap();
    assert!(matches!(
        another.load_identity(),
        Err(ManagementChannelError::IdentityInvalid)
    ));
}

#[test]
fn malformed_saved_identity_is_preserved_and_never_registers_over_it() {
    let directory = Directory::new();
    let path = directory.0.join("identity");
    let channel = ManagementChannel::new(
        "https://management.test".parse().unwrap(),
        "ca".into(),
        "join".into(),
        Duration::from_secs(1),
    )
    .unwrap()
    .with_identity_directory(path.clone())
    .unwrap();
    hiroute_platform::durable::write_private_new(&path.join("node.json"), b"damaged").unwrap();
    assert!(channel.load_identity().is_err());
    assert_eq!(std::fs::read(path.join("node.json")).unwrap(), b"damaged");
}

#[tokio::test]
async fn an_expired_identity_stops_readiness_and_cannot_fall_back_to_registration() {
    let directory = Directory::new();
    let ca = directory.0.join("ca.pem");
    std::fs::write(&ca, include_bytes!("fixtures/root.pem")).unwrap();
    let channel = ManagementChannel::new(
        "https://management.test".parse().unwrap(),
        ca,
        "absent-token".into(),
        Duration::from_secs(1),
    )
    .unwrap();
    let mut node = channel.load_identity().unwrap();
    node.workspace = Some(WorkspaceId::parse("team/a").unwrap());
    node.expires_at_ms = now_ms() - 1;
    let ready = channel.readiness(&node.key.node_id, "team/a");
    *channel.inner.state.write().await = Some(node);
    assert!(!ready.valid());
    assert!(matches!(
        channel.prepare_rpc(()).await,
        Err(ManagementChannelError::Expired)
    ));
    assert!(matches!(
        channel.initialize(None).await,
        Err(ManagementChannelError::Expired)
    ));
}

#[test]
fn business_rejections_do_not_revoke_the_node_and_renewal_cannot_restore_revocation() {
    let channel = ManagementChannel::new(
        "https://management.test".parse().unwrap(),
        "ca".into(),
        "join".into(),
        Duration::from_secs(1),
    )
    .unwrap();
    let ready = channel.readiness(&"a".repeat(64), "enterprise/test");
    channel.accept_lifetime(now_ms() + 60_000);
    assert!(ready.valid());
    channel.observe_status(&tonic::Status::permission_denied("capture policy denied"));
    assert!(ready.valid());
    channel.observe_status(&tonic::Status::invalid_argument("invalid batch"));
    assert!(ready.valid());
    let mut revoked = tonic::Status::permission_denied("node revoked");
    revoked
        .metadata_mut()
        .insert("hiroute-node-revoked", "1".parse().unwrap());
    channel.observe_status(&revoked);
    channel.accept_lifetime(now_ms() + 60_000);
    assert!(!ready.valid(), "a racing renewal must not undo revocation");
}

#[test]
fn monotonic_certificate_deadline_cannot_be_extended_by_wall_clock_rollback() {
    let channel = ManagementChannel::new(
        "https://management.test".parse().unwrap(),
        "ca".into(),
        "join".into(),
        Duration::from_secs(1),
    )
    .unwrap();
    let ready = channel.readiness(&"a".repeat(64), "enterprise/test");
    channel.accept_lifetime(now_ms() + 60_000);
    assert!(ready.valid());
    channel
        .inner
        .valid_until_elapsed_ms
        .store(0, Ordering::Release);
    assert!(!ready.valid());
}
