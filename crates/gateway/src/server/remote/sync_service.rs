//! The sync loop follows the same startup and shutdown signal as the Gateway listener.
use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use hiroute_control_protocol::v1::InstanceIdentity;
use hiroute_domain::WorkspaceId;
use pingora_core::{server::ShutdownWatch, services::background::BackgroundService};
use tokio::sync::Mutex;

use super::{
    GatewayLauncherError, ProductionGatewayRuntime, UsageService, bundle::BundleInstaller,
    channel::ManagementChannel, sync::SyncConfigClient,
};
use crate::server::core_runtime::observation::direct_usage::DirectUsageBuffer;
use crate::server::core_runtime::observation::upstream_capture::UpstreamCaptureWorker;

pub struct RemoteSyncOptions {
    pub channel: ManagementChannel,
    pub workspace: WorkspaceId,
    pub instance: InstanceIdentity,
    pub interval: Duration,
}

pub(in crate::server) struct SyncService {
    client: Mutex<SyncConfigClient>,
    installer: Arc<BundleInstaller>,
    interval: Duration,
    rpc_budget: Duration,
    upstream_capture: Mutex<
        Option<(
            UpstreamCaptureWorker,
            super::channel::ManagementChannel,
            InstanceIdentity,
        )>,
    >,
}

pub(super) fn management_services(
    options: RemoteSyncOptions,
    buffer: Arc<DirectUsageBuffer>,
    installer: Arc<BundleInstaller>,
    runtime: &mut ProductionGatewayRuntime,
    upstream_capture: Option<UpstreamCaptureWorker>,
) -> Result<(SyncService, UsageService), GatewayLauncherError> {
    if options.interval.is_zero() {
        return Err(GatewayLauncherError::Listener(
            "sync interval must be positive".into(),
        ));
    }
    runtime.set_node_readiness(
        options
            .channel
            .readiness(&options.instance.node_id, options.workspace.as_str()),
    );
    let rpc_budget = options.channel.sync_timeout_budget();
    let client = SyncConfigClient::new(
        options.channel,
        installer.clone(),
        options.workspace,
        options.instance,
        runtime.local_mirror_invalidator(),
    )
    .map_err(|error| GatewayLauncherError::Listener(error.to_string()))?;
    let usage = client.usage_service(buffer);
    Ok((
        SyncService {
            client: Mutex::new(client),
            installer,
            interval: options.interval,
            rpc_budget,
            upstream_capture: Mutex::new(
                upstream_capture
                    .map(|worker| (worker, usage.channel.clone(), usage.identity.clone())),
            ),
        },
        usage,
    ))
}

impl SyncService {
    async fn log_upstream_capture_pressure(&self) {
        let mut tick = tokio::time::interval(Duration::from_secs(30));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last = (0, 0);
        loop {
            tick.tick().await;
            let Some(stats) = self.installer.upstream_capture_resources() else {
                return;
            };
            let counts = (stats.admission_slot_dropped, stats.admission_byte_dropped);
            if counts != last {
                let _ = writeln!(
                    std::io::stderr().lock(),
                    "gateway upstream capture admission: admission_slot_dropped={} \
                     admission_byte_dropped={} active_slots={} active_reserved_bytes={} \
                     active_peak_slots={} active_peak_reserved_bytes={} queue_dropped={}",
                    stats.admission_slot_dropped,
                    stats.admission_byte_dropped,
                    stats.active_slots,
                    stats.active_reserved_bytes,
                    stats.active_peak_slots,
                    stats.active_peak_reserved_bytes,
                    stats.queue_dropped,
                );
                last = counts;
            }
        }
    }
}

#[async_trait]
impl BackgroundService for SyncService {
    async fn start(&self, mut shutdown: ShutdownWatch) {
        let upstream_capture = self.upstream_capture.lock().await.take();
        let upload = async move {
            match upstream_capture {
                Some((worker, channel, instance)) => worker.run(&channel, &instance).await,
                None => std::future::pending::<()>().await,
            }
        };
        let mut client = self.client.lock().await;
        let run = async {
            let mut last_error = None;
            loop {
                let started = std::time::Instant::now();
                let result = client.sync_once().await;
                let succeeded = result.is_ok();
                match result {
                    Ok(_) => {
                        last_error = None;
                    }
                    Err(error) => {
                        let reason = error.to_string();
                        if last_error.as_ref() != Some(&reason) {
                            eprintln!("gateway configuration sync: {reason}");
                            last_error = Some(reason);
                        }
                    }
                }
                if !client.last_progress().is_some_and(|page| page.has_more) {
                    tokio::time::sleep(sync_delay(
                        self.interval,
                        started.elapsed(),
                        self.installer.renewal_remaining(),
                        self.rpc_budget,
                        succeeded,
                    ))
                    .await;
                }
            }
        };
        tokio::select! {
            biased;
            _ = shutdown.wait_for(|shutdown| *shutdown) => {}
            _ = async { tokio::join!(run, upload, self.log_upstream_capture_pressure()); } => {}
        }
    }
}

// Measure the normal interval from the start of an attempt. Near expiry, reserve
// preparation and RPC time, while bounding polling after unchanged responses.
fn sync_delay(
    interval: Duration,
    elapsed: Duration,
    remaining: Option<Duration>,
    rpc_budget: Duration,
    succeeded: bool,
) -> Duration {
    if !succeeded || remaining.is_some_and(|remaining| remaining.is_zero()) {
        return interval;
    }
    let floor = interval.min(Duration::from_secs(1));
    let normal = interval.saturating_sub(elapsed);
    let delay = remaining.map_or(normal, |remaining| {
        normal.min(remaining.saturating_sub(rpc_budget))
    });
    delay.max(floor)
}

#[cfg(test)]
#[path = "sync_service_tests.rs"]
mod tests;
