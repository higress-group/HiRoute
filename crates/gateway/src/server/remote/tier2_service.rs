//! The transport owner supplies the authenticated T35 adapter. Stream workers,
//! ephemeral Content backing and shutdown belong to this Gateway process.
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use hiroute_control_protocol::v1::{BundleVersion, InstanceIdentity};
use pingora_core::{server::ShutdownWatch, services::background::BackgroundService};
use tokio::sync::{Mutex, Notify, watch};

use super::{GatewayLaunchIdentity, GatewayLauncher, GatewayLauncherError, RemoteSyncOptions};
use crate::server::core_runtime::observation::{
    ContentResourceSnapshot, GatewayObservation,
    tier2::{
        LifecycleQueueSnapshot, Tier2Lanes, Tier2ProducerRun, Tier2ReportPort, lanes,
        spill::{ContentSpillRecovery, Tier2ContentSpill},
    },
    wal::{Tier1Wal, reporter::ReportGeneration},
};

pub struct Tier2SenderOptions {
    pub content_directory: PathBuf,
    pub capture_content: bool,
    pub managed_capture: bool,
    pub rpc_timeout: Duration,
    pub port: Arc<dyn Tier2ReportPort>,
}

/// This reader does not retain the observation workers after listener shutdown.
pub struct Tier2SenderMonitor {
    observation: Weak<GatewayObservation>,
    retired: Arc<AtomicU64>,
}

impl Tier2SenderMonitor {
    pub fn content_resources(&self) -> Option<ContentResourceSnapshot> {
        self.observation.upgrade()?.content_resource_snapshot()
    }

    pub fn lifecycle_queue(&self) -> Option<LifecycleQueueSnapshot> {
        self.observation.upgrade()?.lifecycle_queue_snapshot()
    }

    /// Includes records retired on fencing/shutdown without a receiver outcome.
    /// These are local retirements, not counts of management-proven loss.
    pub fn retired_without_feedback(&self) -> u64 {
        self.retired.load(Ordering::Relaxed)
    }
}

impl GatewayLauncher {
    /// Use the ordinary authenticated listener and WAL with a separate Tier 2
    /// transport. The caller supplies the management adapter and Content mount.
    pub fn standalone_control_plane_with_tier2(
        listen: std::net::SocketAddr,
        launch_identity: GatewayLaunchIdentity,
        sync: RemoteSyncOptions,
        wal: Arc<Tier1Wal>,
        redis: Option<Arc<crate::shared_redis::SharedRedis>>,
        options: Tier2SenderOptions,
        #[cfg(feature = "e2e-test-control")] test_control: Option<
            crate::server::test_control::E2eControlOptions,
        >,
    ) -> Result<(Self, Tier2SenderMonitor), GatewayLauncherError> {
        if options.capture_content && options.managed_capture {
            return Err(GatewayLauncherError::Listener(
                "legacy and managed Tier 2 content capture are mutually exclusive".into(),
            ));
        }
        if options.rpc_timeout.is_zero()
            || std::time::Instant::now()
                .checked_add(options.rpc_timeout)
                .is_none()
        {
            return Err(GatewayLauncherError::Listener(
                "invalid Tier 2 timeout".into(),
            ));
        }
        let replay = crate::replay::ReplayConfig::from_environment()
            .map_err(|error| GatewayLauncherError::Listener(error.to_string()))?;
        let spill =
            Tier2ContentSpill::open_isolated(&options.content_directory, wal.root(), &replay.root)
                .map_err(|error| GatewayLauncherError::Listener(error.to_string()))?;
        let recovery = spill.recovery();
        let provision_content = options.capture_content || options.managed_capture;
        let (sink, lanes) = lanes(provision_content);
        let retired = sink.retired.clone();
        let mut observation = wal
            .observation_with_tier2(512 * 1024, 128 * 1024 * 1024, sink, spill)
            .map_err(|error| GatewayLauncherError::Listener(error.to_string()))?;
        if options.managed_capture {
            observation.require_managed_content_policy();
        }
        let observation = Arc::new(observation);
        let monitor = Tier2SenderMonitor {
            observation: Arc::downgrade(&observation),
            retired,
        };
        let (publisher, generations) = watch::channel(None);
        let scope = Tier2ScopePublisher {
            observation: Arc::downgrade(&observation),
            publisher,
        };
        let mut launcher = Self::compose_remote(
            listen,
            launch_identity,
            Some((sync, wal)),
            Some(observation),
            redis,
            Some((options.capture_content, scope)),
            #[cfg(feature = "e2e-test-control")]
            test_control,
        )?;
        // Use the process identity minted by the installer, including its
        // actual process epoch, and the same committed configuration scope.
        let (_, usage) = launcher
            .control_sync
            .as_ref()
            .expect("constructed with sync");
        launcher.tier2 = Some(Tier2Service {
            instance: usage.identity.clone(),
            generations,
            observation: monitor.observation.clone(),
            recovery,
            provision_content,
            drain_wake: lanes.drain_wake(),
            delivery: Mutex::new(Some(lanes)),
            port: options.port,
            timeout: options.rpc_timeout,
        });
        Ok((launcher, monitor))
    }
}

pub(super) struct Tier2ScopePublisher {
    observation: Weak<GatewayObservation>,
    publisher: watch::Sender<Option<ReportGeneration>>,
}

impl Tier2ScopePublisher {
    /// The bundle installer calls this after validation and immediately before
    /// making a new request snapshot visible. A revision in the same accounting
    /// epoch keeps its streams and their counters.
    pub(super) fn install(&self, version: &BundleVersion) {
        if self.publisher.borrow().as_ref().is_some_and(|scope| {
            scope.workspace_id == version.workspace_id
                && scope.control_epoch == version.control_epoch
        }) {
            return;
        }
        let Some(observation) = self.observation.upgrade() else {
            return;
        };
        observation.install_tier2_scope(version);
        let scope = ReportGeneration {
            workspace_id: version.workspace_id.clone(),
            control_epoch: version.control_epoch.clone(),
        };
        // If a worker could not be created, fence old deliveries and let the
        // next verified sync retry the new pair without delaying model service.
        let next = observation.tier2_registration(&scope).map(|_| scope);
        self.publisher.send_replace(next);
    }
}

pub(in crate::server) struct Tier2Service {
    instance: InstanceIdentity,
    generations: watch::Receiver<Option<ReportGeneration>>,
    observation: Weak<GatewayObservation>,
    recovery: ContentSpillRecovery,
    provision_content: bool,
    delivery: Mutex<Option<Tier2Lanes>>,
    port: Arc<dyn Tier2ReportPort>,
    timeout: Duration,
    drain_wake: Arc<Notify>,
}

pub(in crate::server) struct Tier2Drain {
    observation: Weak<GatewayObservation>,
    wake: Arc<Notify>,
}

impl Tier2Service {
    pub(in crate::server) fn drain_handle(&self) -> Tier2Drain {
        Tier2Drain {
            observation: self.observation.clone(),
            wake: self.drain_wake.clone(),
        }
    }

    async fn log_lifecycle_pressure(&self) {
        let mut tick = tokio::time::interval(Duration::from_secs(30));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last = (0, 0, 0);
        loop {
            tick.tick().await;
            let Some(observation) = self.observation.upgrade() else {
                return;
            };
            let Some(stats) = observation.lifecycle_queue_snapshot() else {
                continue;
            };
            let counts = (
                stats.data_dropped,
                stats.sink_nacks,
                stats.settled_gap_ranges,
            );
            if counts != last && counts != (0, 0, 0) {
                eprintln!("gateway Tier2 lifecycle queue: {stats:?}");
            }
            last = counts;
        }
    }
}

impl Tier2Drain {
    pub(in crate::server) async fn drain(&self, duration: Duration) -> bool {
        let Some(observation) = self.observation.upgrade() else {
            return true;
        };
        self.wake.notify_waiters();
        self.wake.notify_one();
        observation.drain_tier2(duration).await
    }
}

#[async_trait]
impl BackgroundService for Tier2Service {
    async fn start(&self, mut shutdown: ShutdownWatch) {
        let Some(lanes) = self.delivery.lock().await.take() else {
            return;
        };
        let lookup = |generation: &ReportGeneration| {
            let (anchor, mut streams) =
                self.observation.upgrade()?.tier2_registration(generation)?;
            if !self.provision_content {
                streams.retain(|stream| stream.channel == "lifecycle");
            }
            Some(Tier2ProducerRun {
                anchor,
                streams,
                recovery: self.recovery,
            })
        };
        tokio::select! {
            biased;
            _ = shutdown.wait_for(|stop| *stop) => {}
            _ = lanes.run(self.port.clone(), self.instance.clone(), lookup, self.generations.clone(), self.timeout) => {}
            _ = self.log_lifecycle_pressure() => {}
        }
    }
}
