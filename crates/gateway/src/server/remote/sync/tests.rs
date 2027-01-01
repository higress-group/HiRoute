use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::*;
use crate::server::remote::bundle::{SystemBundleClock, fixture};

#[derive(Default)]
struct Mirrors {
    aligned: AtomicBool,
    fail: AtomicBool,
    operations: Mutex<Vec<String>>,
}

#[async_trait]
impl LocalMirrorInvalidator for Mirrors {
    fn set_aligned(&self, aligned: bool) {
        self.aligned.store(aligned, Ordering::SeqCst);
    }

    async fn clear_all(&self, workspace_id: &str) -> Result<(), MirrorClearError> {
        self.operations
            .lock()
            .unwrap()
            .push(format!("all:{workspace_id}"));
        self.result()
    }

    async fn clear_sessions(&self, barriers: &[DeletionBarrier]) -> Result<(), MirrorClearError> {
        self.operations
            .lock()
            .unwrap()
            .extend(barriers.iter().map(|barrier| barrier.session_id.clone()));
        self.result()
    }
}

impl Mirrors {
    fn result(&self) -> Result<(), MirrorClearError> {
        if self.fail.load(Ordering::SeqCst) {
            Err(MirrorClearError)
        } else {
            Ok(())
        }
    }
}

fn client() -> (SyncConfigClient, Arc<Mirrors>) {
    let installer = Arc::new(
        BundleInstaller::new(
            WorkspaceId::default(),
            Arc::new(SystemBundleClock),
            hiroute_domain::NativeProxyEnvironmentV1::from_variables("sync-test".into(), []),
        )
        .unwrap(),
    );
    let channel = ManagementChannel::new(
        "https://management.default.svc:9443".parse().unwrap(),
        "unused-ca.pem".into(),
        "unused-token".into(),
        Duration::from_secs(5),
    )
    .unwrap();
    let mirrors = Arc::new(Mirrors::default());
    let client = SyncConfigClient::new(
        channel,
        installer,
        WorkspaceId::default(),
        InstanceIdentity {
            node_id: "a".repeat(64),
            process_epoch: "caller-supplied-epoch".into(),
        },
        mirrors.clone(),
    )
    .unwrap();
    (client, mirrors)
}

fn cursor(sequence: u64) -> DeletionCursor {
    DeletionCursor {
        control_epoch: "enterprise-control-a".into(),
        sequence,
    }
}

fn page(after: Option<u64>, through: u64, has_more: bool) -> DeletionPage {
    let start = after.unwrap_or(0);
    DeletionPage {
        after: after.map(cursor),
        barriers: (start + 1..=through)
            .map(|sequence| DeletionBarrier {
                sequence,
                workspace_id: WorkspaceId::default().as_str().into(),
                session_id: format!("session-{sequence}"),
                session_generation: 1,
                operation_id: format!("operation-{sequence}"),
            })
            .collect(),
        next: Some(cursor(through)),
        has_more,
        reset_required: false,
    }
}

fn response(revision: u64, deletions: DeletionPage) -> SyncConfigResponse {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let mut response = fixture::full_response(revision, now, 120_000, None);
    response.deletions = Some(deletions);
    response
}

#[tokio::test]
async fn confirms_only_installed_versions_and_reports_bounded_rejection() {
    let (mut client, mirrors) = client();
    let report = |request: &SyncConfigRequest| {
        serde_json::json!({
            "confirmed": request.confirmed_version.as_ref().map(|v| v.bundle_revision),
            "rejected": request.rejected_version.as_ref().map(|v| v.bundle_revision),
            "rejection_reason": request.rejection_reason,
        })
    };
    let cold = client.request();
    let mut reports = vec![report(&cold)];
    assert!(cold.confirmed_version.is_none());
    assert!(cold.deletion_cursor.is_none());
    assert!(!mirrors.aligned.load(Ordering::SeqCst));
    assert_ne!(
        cold.instance.unwrap().process_epoch,
        "caller-supplied-epoch"
    );

    client
        .accept_response(response(1, page(None, 0, false)))
        .await
        .unwrap();
    assert_eq!(
        client.request().confirmed_version.unwrap().bundle_revision,
        1
    );
    assert!(mirrors.aligned.load(Ordering::SeqCst));

    reports.push(report(&client.request()));
    let mut corrupt = response(2, page(Some(0), 0, false));
    if let Some(hiroute_control_protocol::v1::sync_config_response::Configuration::FullBundle(
        bundle,
    )) = &mut corrupt.configuration
    {
        bundle.publication.as_mut().unwrap().sha256[0] ^= 1;
    }
    assert!(matches!(
        client.accept_response(corrupt).await,
        Err(SyncConfigError::Bundle(BundleError::DigestMismatch))
    ));
    let request = client.request();
    reports.push(report(&request));
    assert_eq!(request.confirmed_version.unwrap().bundle_revision, 1);
    assert_eq!(request.rejected_version.unwrap().bundle_revision, 2);
    assert_eq!(
        request.rejection_reason,
        i32::from(RejectionReason::DigestMismatch)
    );
    assert!(mirrors.aligned.load(Ordering::SeqCst));
    client
        .accept_response(response(2, page(Some(0), 0, false)))
        .await
        .unwrap();
    let repaired = client.request();
    assert_eq!(
        repaired.confirmed_version.as_ref().unwrap().bundle_revision,
        2
    );
    assert!(repaired.rejected_version.is_none());
    reports.push(report(&repaired));
    println!(
        "{}",
        serde_json::json!({"event": "installer_request_sequence", "reports": reports})
    );
}

#[tokio::test]
async fn callbacks_complete_before_ack_and_failed_clearing_is_retried() {
    let (mut client, mirrors) = client();
    mirrors.fail.store(true, Ordering::SeqCst);
    assert!(matches!(
        client
            .accept_response(response(1, page(None, 1, false)))
            .await,
        Err(SyncConfigError::Mirror(_))
    ));
    assert!(client.request().deletion_cursor == Some(cursor(1)));
    assert!(client.request().cleared_through.is_none());
    assert_eq!(
        client.request().confirmed_version.unwrap().bundle_revision,
        1
    );
    assert!(!mirrors.aligned.load(Ordering::SeqCst));

    mirrors.fail.store(false, Ordering::SeqCst);
    client.clear_pending().await.unwrap();
    assert!(client.request().cleared_through == Some(cursor(1)));
    assert_eq!(
        client.request().confirmed_version.unwrap().bundle_revision,
        1
    );
    assert_eq!(
        *mirrors.operations.lock().unwrap(),
        ["session-1", "session-1"]
    );
    client
        .accept_response(response(2, page(Some(1), 1, false)))
        .await
        .unwrap();
    assert!(mirrors.aligned.load(Ordering::SeqCst));
}

#[tokio::test]
async fn pagination_stays_fenced_until_last_page_and_replayed_request_is_idempotent() {
    let (mut client, mirrors) = client();
    let first = client
        .accept_response(response(1, page(None, 1, true)))
        .await
        .unwrap();
    assert!(first.has_more);
    assert!(!mirrors.aligned.load(Ordering::SeqCst));
    assert!(client.request().cleared_through == Some(cursor(1)));
    let final_page = client
        .accept_response(response(2, page(Some(1), 2, false)))
        .await
        .unwrap();
    assert!(!final_page.has_more);
    assert!(mirrors.aligned.load(Ordering::SeqCst));
    assert!(client.request().cleared_through == Some(cursor(2)));
    let request = client.request();
    assert!(request == client.request());
    assert_eq!(
        *mirrors.operations.lock().unwrap(),
        ["session-1", "session-2"]
    );
}

#[tokio::test]
async fn reset_ack_waits_for_full_alignment_across_pages() {
    let (mut client, mirrors) = client();
    client
        .accept_response(response(1, page(None, 0, false)))
        .await
        .unwrap();
    let mut reset = page(Some(0), 0, true);
    reset.reset_required = true;
    reset.next = Some(cursor(500));
    client.accept_response(response(2, reset)).await.unwrap();
    assert!(client.request().deletion_cursor == Some(cursor(500)));
    assert!(client.request().cleared_through == Some(cursor(0)));
    assert!(!mirrors.aligned.load(Ordering::SeqCst));
    client
        .accept_response(response(3, page(Some(500), 501, false)))
        .await
        .unwrap();
    assert!(client.request().cleared_through == Some(cursor(501)));
    assert!(mirrors.aligned.load(Ordering::SeqCst));
    assert_eq!(mirrors.operations.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn reset_clears_all_before_acknowledging_retained_history_watermark() {
    let (mut client, mirrors) = client();
    let mut reset = page(None, 0, false);
    reset.next = Some(cursor(500));
    reset.reset_required = true;
    mirrors.fail.store(true, Ordering::SeqCst);
    assert!(matches!(
        client.accept_response(response(1, reset)).await,
        Err(SyncConfigError::Mirror(_))
    ));
    assert!(client.request().cleared_through.is_none());
    mirrors.fail.store(false, Ordering::SeqCst);
    client.clear_pending().await.unwrap();
    assert!(client.request().cleared_through == Some(cursor(500)));
    assert_eq!(mirrors.operations.lock().unwrap().len(), 2);
    assert!(
        mirrors
            .operations
            .lock()
            .unwrap()
            .iter()
            .all(|operation| operation.starts_with("all:"))
    );
}

#[tokio::test]
async fn missing_sequence_or_cursor_mismatch_never_advances_ack_or_installs() {
    for mutation in 0..4 {
        let (mut client, mirrors) = client();
        let mut invalid = page(None, 2, false);
        match mutation {
            0 => {
                invalid.barriers.remove(0);
            }
            1 => invalid.after = Some(cursor(1)),
            2 => invalid.next.as_mut().unwrap().control_epoch = "other-epoch".into(),
            _ => invalid.next.as_mut().unwrap().sequence = 3,
        }
        assert!(matches!(
            client.accept_response(response(1, invalid)).await,
            Err(SyncConfigError::DeletionPage)
        ));
        assert!(client.request().deletion_cursor.is_none());
        assert!(client.request().cleared_through.is_none());
        assert!(client.request().confirmed_version.is_none());
        assert!(mirrors.operations.lock().unwrap().is_empty());
    }
}

#[test]
fn epoch_change_requires_reset_and_reset_still_requires_exact_after_cursor() {
    let mut page = page(Some(3), 3, false);
    page.next = Some(DeletionCursor {
        control_epoch: "restored".into(),
        sequence: 20,
    });
    let workspace = WorkspaceId::default();
    assert!(
        validate_page(
            &page,
            Some(&cursor(3)),
            workspace.as_str(),
            workspace.as_str(),
            "restored"
        )
        .is_err()
    );
    page.reset_required = true;
    assert!(
        validate_page(
            &page,
            Some(&cursor(3)),
            workspace.as_str(),
            workspace.as_str(),
            "restored"
        )
        .is_ok()
    );
    assert!(
        validate_page(
            &page,
            Some(&cursor(4)),
            workspace.as_str(),
            workspace.as_str(),
            "restored"
        )
        .is_err()
    );
}

#[test]
fn canonical_wire_sample_accepts_cold_reset_zero_anchor() {
    let encoded = hiroute_control_protocol::bundles::encode_sync_response(&SyncConfigResponse {
        target_version: Some(hiroute_control_protocol::v1::BundleVersion {
            workspace_id: "personal/default".into(),
            control_epoch: "enterprise-control-a".into(),
            bundle_revision: 1,
            bundle_sha256: vec![0xaa; 32],
        }),
        deletions: Some(DeletionPage {
            after: Some(cursor(0)),
            next: Some(cursor(0)),
            has_more: false,
            reset_required: true,
            barriers: Vec::new(),
        }),
        ..Default::default()
    });
    let response = hiroute_control_protocol::bundles::decode_sync_response(&encoded).unwrap();
    let target = response.target_version.unwrap();
    let page = response.deletions.unwrap();
    assert!(page.reset_required);
    assert_eq!(page.after.as_ref().unwrap().sequence, 0);
    assert!(
        validate_page(
            &page,
            None,
            &target.workspace_id,
            &target.workspace_id,
            &target.control_epoch
        )
        .is_ok()
    );
}

#[test]
fn same_epoch_reset_never_regresses_received_cursor() {
    let mut reset = page(Some(50), 50, false);
    reset.reset_required = true;
    reset.next = Some(cursor(49));
    let workspace = WorkspaceId::default();
    assert!(
        validate_page(
            &reset,
            Some(&cursor(50)),
            workspace.as_str(),
            workspace.as_str(),
            "enterprise-control-a"
        )
        .is_err()
    );
}

#[tokio::test]
async fn cold_normal_page_accepts_zero_anchor_without_skipping_barriers() {
    let (mut client, mirrors) = client();
    let mut genesis = page(None, 1, false);
    genesis.after = Some(cursor(0));
    client.accept_response(response(1, genesis)).await.unwrap();
    assert!(client.request().cleared_through == Some(cursor(1)));
    assert_eq!(*mirrors.operations.lock().unwrap(), ["session-1"]);
}

#[path = "tests/recovery.rs"]
mod recovery;

#[tokio::test]
async fn corrupt_cold_candidate_never_confirms_or_acknowledges_reset() {
    let (mut client, mirrors) = client();
    let mut reset = page(None, 0, false);
    reset.reset_required = true;
    reset.next = Some(cursor(50));
    let mut corrupt = response(1, reset);
    if let Some(hiroute_control_protocol::v1::sync_config_response::Configuration::FullBundle(
        bundle,
    )) = &mut corrupt.configuration
    {
        bundle.publication.as_mut().unwrap().sha256[0] ^= 1;
    }
    assert!(matches!(
        client.accept_response(corrupt).await,
        Err(SyncConfigError::Bundle(BundleError::DigestMismatch))
    ));
    let request = client.request();
    assert!(request.confirmed_version.is_none());
    assert!(request.deletion_cursor.is_none());
    assert!(request.cleared_through.is_none());
    assert!(request.rejected_version.is_some());
    assert!(mirrors.operations.lock().unwrap().is_empty());
    assert!(!mirrors.aligned.load(Ordering::SeqCst));
}

#[tokio::test]
async fn corrupt_candidate_still_clears_valid_deletions_in_accepted_epoch() {
    let (mut client, mirrors) = client();
    client
        .accept_response(response(1, page(None, 0, false)))
        .await
        .unwrap();
    let mut corrupt = response(2, page(Some(0), 1, true));
    if let Some(hiroute_control_protocol::v1::sync_config_response::Configuration::FullBundle(
        bundle,
    )) = &mut corrupt.configuration
    {
        bundle.publication.as_mut().unwrap().sha256[0] ^= 1;
    }
    assert!(matches!(
        client.accept_response(corrupt).await,
        Err(SyncConfigError::Bundle(BundleError::DigestMismatch))
    ));
    assert!(client.request().cleared_through == Some(cursor(1)));
    assert_eq!(
        client.request().confirmed_version.unwrap().bundle_revision,
        1
    );
    assert_eq!(*mirrors.operations.lock().unwrap(), ["session-1"]);
    assert!(!mirrors.aligned.load(Ordering::SeqCst));
    assert_eq!(
        client.last_progress(),
        Some(SyncProgress { has_more: true })
    );
    assert!(matches!(
        client.sync_once().await,
        Err(SyncConfigError::Channel(_))
    ));
    assert_eq!(client.last_progress(), None);
}

#[tokio::test]
async fn busy_clearing_preserves_contact_configuration_and_all_pending_barriers() {
    let (mut client, mirrors) = client();
    client
        .accept_response(response(1, page(None, 0, false)))
        .await
        .unwrap();
    mirrors.fail.store(true, Ordering::SeqCst);

    assert!(matches!(
        client
            .accept_response(response(2, page(Some(0), 1, true)))
            .await,
        Err(SyncConfigError::Mirror(_))
    ));
    let request = client.request();
    assert_eq!(request.confirmed_version.unwrap().bundle_revision, 2);
    assert!(request.deletion_cursor == Some(cursor(1)));
    assert!(request.cleared_through == Some(cursor(0)));
    assert_eq!(
        client.last_progress(),
        Some(SyncProgress { has_more: true })
    );
    assert!(!mirrors.aligned.load(Ordering::SeqCst));

    // Even a busy pending callback must reach channel preparation on the next poll.
    assert!(matches!(
        client.sync_once().await,
        Err(SyncConfigError::Channel(_))
    ));
    assert_eq!(client.last_progress(), None);
    assert!(client.request().cleared_through == Some(cursor(0)));

    assert!(matches!(
        client
            .accept_response(response(3, page(Some(1), 2, false)))
            .await,
        Err(SyncConfigError::Mirror(_))
    ));
    assert_eq!(
        client.request().confirmed_version.unwrap().bundle_revision,
        3
    );
    assert!(client.request().deletion_cursor == Some(cursor(2)));
    assert!(client.request().cleared_through == Some(cursor(0)));
    let pending = client.pending.as_ref().unwrap();
    assert!(pending.reset_required);
    assert!(pending.barriers.is_empty());
    assert!(pending.next == Some(cursor(2)));

    // An empty contact keeps the full clearing obligation and still applies V4.
    assert!(matches!(
        client
            .accept_response(response(4, page(Some(2), 2, false)))
            .await,
        Err(SyncConfigError::Mirror(_))
    ));
    assert_eq!(
        client.request().confirmed_version.unwrap().bundle_revision,
        4
    );
    assert!(client.pending.as_ref().unwrap().reset_required);
    assert_eq!(
        client.last_progress(),
        Some(SyncProgress { has_more: false })
    );
    assert!(client.request().cleared_through == Some(cursor(0)));

    mirrors.fail.store(false, Ordering::SeqCst);
    client
        .accept_response(response(5, page(Some(2), 3, false)))
        .await
        .unwrap();
    assert_eq!(
        client.request().confirmed_version.unwrap().bundle_revision,
        5
    );
    assert!(client.request().deletion_cursor == Some(cursor(3)));
    assert!(client.request().cleared_through == Some(cursor(3)));
    assert!(client.pending.is_none());
    assert!(mirrors.aligned.load(Ordering::SeqCst));
    assert!(
        mirrors
            .operations
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .starts_with("all:")
    );
}

#[tokio::test]
async fn empty_poll_retains_original_uncleared_session_action() {
    let (mut client, mirrors) = client();
    client
        .accept_response(response(1, page(None, 0, false)))
        .await
        .unwrap();
    mirrors.fail.store(true, Ordering::SeqCst);
    assert!(matches!(
        client
            .accept_response(response(2, page(Some(0), 1, false)))
            .await,
        Err(SyncConfigError::Mirror(_))
    ));
    assert!(matches!(
        client
            .accept_response(response(3, page(Some(1), 1, false)))
            .await,
        Err(SyncConfigError::Mirror(_))
    ));
    let pending = client.pending.as_ref().unwrap();
    assert!(!pending.reset_required);
    assert_eq!(pending.barriers[0].session_id, "session-1");
    assert!(client.request().cleared_through == Some(cursor(0)));
    mirrors.fail.store(false, Ordering::SeqCst);
    client.clear_pending().await.unwrap();
    assert!(client.request().cleared_through == Some(cursor(1)));
    assert!(!mirrors.aligned.load(Ordering::SeqCst));
    assert!(
        mirrors
            .operations
            .lock()
            .unwrap()
            .iter()
            .all(|operation| operation == "session-1")
    );
}

#[tokio::test]
async fn failed_contact_fences_mirrors_even_after_pending_clear_completes() {
    let (mut client, mirrors) = client();
    client
        .accept_response(response(1, page(None, 0, false)))
        .await
        .unwrap();
    assert!(mirrors.aligned.load(Ordering::SeqCst));
    assert!(matches!(
        client.sync_once().await,
        Err(SyncConfigError::Channel(_))
    ));
    assert!(!mirrors.aligned.load(Ordering::SeqCst));
    assert_eq!(
        client.request().confirmed_version.unwrap().bundle_revision,
        1
    );

    mirrors.fail.store(true, Ordering::SeqCst);
    assert!(matches!(
        client
            .accept_response(response(2, page(Some(0), 1, false)))
            .await,
        Err(SyncConfigError::Mirror(_))
    ));
    assert!(client.request().cleared_through == Some(cursor(0)));
    mirrors.fail.store(false, Ordering::SeqCst);
    assert!(matches!(
        client.sync_once().await,
        Err(SyncConfigError::Channel(_))
    ));
    assert!(client.request().cleared_through == Some(cursor(1)));
    assert!(client.pending.is_none());
    assert!(!mirrors.aligned.load(Ordering::SeqCst));
    assert_eq!(
        client.request().confirmed_version.unwrap().bundle_revision,
        2
    );
}
