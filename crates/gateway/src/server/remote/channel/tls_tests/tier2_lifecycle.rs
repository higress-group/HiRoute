//! Assembled startup uses the installer's accepted scope and process identity.
use super::*;

use hiroute_control_protocol::v1::{DeletionCursor, DeletionPage};
use hiroute_domain::WorkspaceId;
use pingora_core::services::background::BackgroundService;
use tokio::sync::watch;

use crate::server::core_runtime::observation::{
    ObservationFeedbackIdentityV1,
    tier2::{Tier2Feedback, Tier2ProducerRun, Tier2ReportPort, Tier2Unavailable},
    wal::{Tier1Wal, reporter::ReportGeneration},
};
use crate::server::remote::{RemoteSyncOptions, Tier2SenderOptions};
use crate::server::{GatewayLaunchIdentity, GatewayLauncher};

struct AnnouncedRun {
    instance: InstanceIdentity,
    generation: ReportGeneration,
    anchor: BundleVersion,
    streams: Vec<ObservationFeedbackIdentityV1>,
    possible_tail_gap: bool,
}

struct StartupPort {
    announcements: mpsc::UnboundedSender<AnnouncedRun>,
    announces: AtomicUsize,
    sends: AtomicUsize,
}

#[async_trait::async_trait]
impl Tier2ReportPort for StartupPort {
    async fn announce(
        &self,
        instance: &InstanceIdentity,
        generation: &ReportGeneration,
        run: &Tier2ProducerRun,
    ) -> Result<(), Tier2Unavailable> {
        if self.announces.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(Tier2Unavailable);
        }
        self.announcements
            .send(AnnouncedRun {
                instance: instance.clone(),
                generation: generation.clone(),
                anchor: run.anchor.clone(),
                streams: run.streams.clone(),
                possible_tail_gap: run.recovery.possible_tail_gap,
            })
            .unwrap();
        Ok(())
    }

    async fn send(
        &self,
        _: &InstanceIdentity,
        _: &BundleVersion,
        _: &[u8],
    ) -> Result<Tier2Feedback, Tier2Unavailable> {
        self.sends.fetch_add(1, Ordering::SeqCst);
        Err(Tier2Unavailable)
    }
}

#[tokio::test]
async fn managed_tier2_retries_announcement_without_capture_and_stops_with_listener() {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let mut response = fixture::full_response(1, now, 120_000, None);
    let Some(hiroute_control_protocol::v1::sync_config_response::Configuration::FullBundle(
        manifest,
    )) = response.configuration.as_mut()
    else {
        panic!("expected full bundle");
    };
    manifest.managed_content_capture_enabled = Some(false);
    fixture::seal(manifest);
    response.target_version = manifest.version.clone();
    let version = response.target_version.clone().unwrap();
    response.deletions = Some(DeletionPage {
        after: None,
        next: Some(DeletionCursor {
            control_epoch: version.control_epoch.clone(),
            sequence: 0,
        }),
        barriers: Vec::new(),
        has_more: false,
        reset_required: false,
    });
    let root = CertificateAuthority::new();
    let connection = connect(&root.pem(), &root.leaf("management.ns.svc"), response)
        .await
        .unwrap();
    let directory = CredentialDirectory::new();
    directory.replace("ca.pem", &root.pem());
    directory.replace("token", b"projected-v1\n");
    let management = ManagementChannel::new(
        "https://management.ns.svc".parse().unwrap(),
        directory.0.join("ca.pem"),
        directory.0.join("token"),
        Duration::from_secs(5),
    )
    .unwrap();
    *management.inner.connection.lock().await = Some(TrustedConnection {
        ca_bundle: root.pem(),
        channel: connection.channel.clone(),
    });
    *connection.expected_token.lock().unwrap() = Some("Bearer projected-v1".into());
    let wal = Tier1Wal::open(&directory.0.join("wal")).unwrap();
    let supplied = InstanceIdentity {
        namespace: "default".into(),
        service_account: "gateway".into(),
        pod_name: "gateway-0".into(),
        pod_uid: "pod-uid".into(),
        process_epoch: "caller-epoch-must-be-replaced".into(),
    };
    let (announcements, mut announced) = mpsc::unbounded_channel();
    let port = Arc::new(StartupPort {
        announcements,
        announces: AtomicUsize::new(0),
        sends: AtomicUsize::new(0),
    });
    let (mut launcher, monitor) = GatewayLauncher::standalone_control_plane_with_tier2(
        "127.0.0.1:0".parse().unwrap(),
        GatewayLaunchIdentity::default(),
        RemoteSyncOptions {
            channel: management,
            workspace: WorkspaceId::default(),
            instance: supplied.clone(),
            interval: Duration::from_secs(30),
        },
        wal.clone(),
        None,
        Tier2SenderOptions {
            content_directory: directory.0.join("content"),
            capture_content: false,
            managed_capture: true,
            rpc_timeout: Duration::from_secs(5),
            port: port.clone(),
        },
        None,
    )
    .unwrap();
    let crate::server::GatewayMode::Production { runtime, .. } = &launcher.mode else {
        panic!("assembled launcher did not use the production runtime");
    };
    let observation = runtime.observation().clone();
    let (sync, usage) = launcher.control_sync.take().unwrap();
    let tier2 = launcher.tier2.take().unwrap();
    let (shutdown, stopped) = watch::channel(false);
    let tier2_stop = stopped.clone();
    let tier2_task = tokio::spawn(async move { tier2.start(tier2_stop).await });
    let usage_stop = stopped.clone();
    let usage_task = tokio::spawn(async move { usage.start(usage_stop).await });
    tokio::task::yield_now().await;
    assert!(announced.try_recv().is_err());
    let sync_task = tokio::spawn(async move { sync.start(stopped).await });
    let run = tokio::time::timeout(Duration::from_secs(5), announced.recv())
        .await
        .expect("Tier2 startup did not announce the installed scope")
        .unwrap();
    {
        let syncs = connection.sync_requests.lock().unwrap();
        assert_eq!(syncs.len(), 1);
        assert!(syncs[0].instance.as_ref() == Some(&run.instance));
    }
    assert_ne!(run.instance.process_epoch, supplied.process_epoch);
    assert!(!run.instance.process_epoch.is_empty());
    assert_eq!(run.generation.workspace_id, version.workspace_id);
    assert_eq!(run.generation.control_epoch, version.control_epoch);
    assert!(run.anchor == version);
    assert_eq!(run.streams, observation.tier2_producer_identities());
    assert_eq!(run.streams.len(), 2);
    assert!(run.streams.iter().all(|stream| stream.validate().is_ok()));
    let channels = run
        .streams
        .iter()
        .map(|stream| stream.channel.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        channels,
        std::collections::BTreeSet::from(["conversation_content", "lifecycle"])
    );
    assert!(run.possible_tail_gap);
    assert_eq!(port.announces.load(Ordering::SeqCst), 2);
    assert_eq!(port.sends.load(Ordering::SeqCst), 0);
    // The independent WAL reporter registers the producer even without a
    // loss declaration. Its RPC can race with the Tier2 announcement.
    tokio::time::timeout(Duration::from_secs(5), async {
        while connection.loss_reports.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("WAL producer registration did not reach management");
    {
        let reports = connection.loss_reports.lock().unwrap();
        assert_eq!(reports.len(), 1);
        assert!(reports[0].instance.as_ref() == Some(&run.instance));
        assert_eq!(reports[0].workspace_id, run.generation.workspace_id);
        assert_eq!(reports[0].control_epoch, run.generation.control_epoch);
        assert!(!reports[0].registration.is_empty());
        assert!(reports[0].declarations.is_empty());
    }
    assert!(connection.reports.lock().unwrap().is_empty());
    {
        let receipts = connection.token_receipts.lock().unwrap();
        assert_eq!(receipts.len(), 2);
        assert!(receipts.iter().all(|(_, accepted)| *accepted));
    }
    assert_eq!(connection.connections.load(Ordering::SeqCst), 1);
    assert!(monitor.content_resources().is_some());
    let lifecycle = monitor.lifecycle_queue().unwrap();
    assert_eq!(lifecycle.capacity_bytes, 512 * 1024);
    assert_eq!(lifecycle.enqueued, 0);
    assert_eq!(lifecycle.settled_gap_sequences, 0);

    shutdown.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        sync_task.await.unwrap();
        usage_task.await.unwrap();
        tier2_task.await.unwrap();
    })
    .await
    .expect("assembled management tasks did not stop with listener shutdown");
    drop((launcher, observation, wal));
    assert!(monitor.content_resources().is_none());
    assert!(monitor.lifecycle_queue().is_none());
}
