//! Assembled startup uses the installer's accepted scope and process identity.
use super::*;

use crate::server::remote::bundle::fixture;
use hiroute_control_protocol::v1::{BundleVersion, InstanceIdentity};
use hiroute_control_protocol::v1::{DeletionCursor, DeletionPage};
use pingora_core::services::background::BackgroundService;
use tokio::sync::{mpsc, watch};

use crate::server::core_runtime::observation::{
    ObservationFeedbackIdentityV1,
    direct_usage::{DirectUsageBuffer, ReportGeneration},
    tier2::{Tier2Feedback, Tier2ProducerRun, Tier2ReportPort, Tier2Unavailable},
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
    let connection = Fixture::start_response(Some(response)).await;
    let management = connection.channel();
    let (node_id, workspace) = management.initialize(None).await.unwrap();
    let usage_buffer = Arc::new(DirectUsageBuffer::default());
    let supplied = InstanceIdentity {
        node_id,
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
            workspace,
            instance: supplied.clone(),
            interval: Duration::from_secs(30),
        },
        usage_buffer,
        None,
        Tier2SenderOptions {
            content_directory: connection.root.join("content"),
            managed_capture: true,
            rpc_timeout: Duration::from_secs(5),
            port: port.clone(),
        },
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
        let syncs = connection.peer.sync_requests.lock().unwrap();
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
    assert_eq!(connection.peer.business.load(Ordering::SeqCst), 1);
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
    drop((launcher, observation));
    assert!(monitor.content_resources().is_none());
    assert!(monitor.lifecycle_queue().is_none());
}
