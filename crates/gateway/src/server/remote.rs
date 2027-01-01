//! Standalone control-plane composition. The protocol owner supplies the ports.
mod billing;
pub mod bundle;
pub mod channel;
pub mod sync;
mod sync_service;
mod tier2_service;
mod tier2_wire;
mod upstream_capture_wire;
pub(super) use tier2_service::{Tier2Drain, Tier2Service};
pub use tier2_service::{Tier2SenderMonitor, Tier2SenderOptions};
mod usage_service;
pub use sync_service::RemoteSyncOptions;
pub(super) use sync_service::SyncService;
pub(super) use usage_service::{UsageDrain, UsageService};

use std::net::Ipv6Addr;
use std::str::FromStr;
use std::sync::Arc;

use http::Uri;

use super::composition::ProductionPorts;
use super::core_runtime::observation::{GatewayObservation, direct_usage::DirectUsageBuffer};
use super::{
    GatewayLaunchIdentity, GatewayLauncher, GatewayLauncherError, ProductionGatewayRuntime,
};

#[derive(Debug, Clone)]
pub struct ControlPlaneOrigin(Uri);

impl ControlPlaneOrigin {
    pub fn as_uri(&self) -> &Uri {
        &self.0
    }
}

impl FromStr for ControlPlaneOrigin {
    type Err = &'static str;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        const INVALID: &str = "expected an HTTPS gRPC origin with a host and optional port";
        if input.contains('#') {
            return Err(INVALID);
        }
        let uri: Uri = input.parse().map_err(|_| INVALID)?;
        let authority = uri.authority().ok_or(INVALID)?;
        if uri.scheme() != Some(&http::uri::Scheme::HTTPS)
            || uri.path() != "/"
            || uri.query().is_some()
            || authority.as_str().contains('@')
        {
            return Err(INVALID);
        }
        let host = authority.host();
        if host.starts_with('[') {
            host.strip_prefix('[')
                .and_then(|h| h.strip_suffix(']'))
                .and_then(|h| h.parse::<Ipv6Addr>().ok())
                .ok_or(INVALID)?;
        } else {
            let host = host.strip_suffix('.').unwrap_or(host);
            if host.len() > 253
                || !host.split('.').all(|label| {
                    !label.is_empty()
                        && label.len() <= 63
                        && !label.starts_with('-')
                        && !label.ends_with('-')
                        && label
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                })
            {
                return Err(INVALID);
            }
        }
        let suffix = &authority.as_str()[host.len()..];
        if !suffix.is_empty() {
            let port = suffix.strip_prefix(':').ok_or(INVALID)?;
            if !port.bytes().all(|b| b.is_ascii_digit()) || !matches!(port.parse::<u16>(), Ok(1..))
            {
                return Err(INVALID);
            }
        }
        Ok(Self(uri))
    }
}

fn new_installer(
    workspace: hiroute_domain::WorkspaceId,
    clock: Arc<dyn bundle::BundleClock>,
    redis: Option<Arc<crate::shared_redis::SharedRedis>>,
    tier2: Option<tier2_service::Tier2ScopePublisher>,
    upstream_capture: Option<
        super::core_runtime::observation::upstream_capture::UpstreamCaptureQueue,
    >,
) -> Result<Arc<bundle::BundleInstaller>, GatewayLauncherError> {
    bundle::BundleInstaller::new(workspace, clock, capture_proxy_environment())
        .map(|installer| {
            Arc::new(
                installer
                    .with_shared_redis(redis)
                    .with_tier2(tier2)
                    .with_upstream_capture(upstream_capture),
            )
        })
        .map_err(|error| GatewayLauncherError::Listener(error.to_string()))
}

fn capture_proxy_environment()
-> Result<hiroute_domain::NativeProxyEnvironmentV1, hiroute_domain::NativeNetworkErrorV1> {
    let environment = hiroute_host_runtime::ServiceProxyEnvironment::capture(std::env::vars_os())
        .map_err(|_| hiroute_domain::NativeNetworkErrorV1::InvalidEnvironment)?;
    hiroute_domain::NativeProxyEnvironmentV1::from_variables(
        format!("enterprise-gateway/{}", std::process::id()),
        environment.variables().map(|(key, value)| {
            (
                key.to_string_lossy().into_owned(),
                value.to_string_lossy().into_owned(),
            )
        }),
    )
}

impl GatewayLauncher {
    /// Install synchronized bundles into the same memory root pinned by the HTTP listener.
    pub fn standalone_control_plane(
        listen: std::net::SocketAddr,
        launch_identity: GatewayLaunchIdentity,
        sync: Option<RemoteSyncOptions>,
        buffer: Option<Arc<DirectUsageBuffer>>,
        redis: Option<Arc<crate::shared_redis::SharedRedis>>,
    ) -> Result<Self, GatewayLauncherError> {
        if let Some(sync) = sync {
            return Self::standalone_authenticated_control_plane(
                listen,
                launch_identity,
                sync,
                buffer.unwrap_or_default(),
                redis,
                None,
            );
        }
        Self::compose_remote(listen, launch_identity, None, None, redis, None)
    }

    /// Assemble authenticated sync with direct Tier 1 delivery and optional Tier 2.
    pub fn standalone_authenticated_control_plane(
        listen: std::net::SocketAddr,
        launch_identity: GatewayLaunchIdentity,
        sync: RemoteSyncOptions,
        buffer: Arc<DirectUsageBuffer>,
        redis: Option<Arc<crate::shared_redis::SharedRedis>>,
        tier2: Option<Tier2SenderOptions>,
    ) -> Result<Self, GatewayLauncherError> {
        if let Some(options) = tier2 {
            return Self::compose_remote_with_tier2(
                listen,
                launch_identity,
                sync,
                buffer,
                redis,
                options,
            )
            .map(|(launcher, _)| launcher);
        }
        let observation = GatewayObservation::with_direct_usage(buffer.clone());
        Self::compose_remote(
            listen,
            launch_identity,
            Some((sync, buffer)),
            Some(Arc::new(observation)),
            redis,
            None,
        )
    }

    fn compose_remote(
        listen: std::net::SocketAddr,
        launch_identity: GatewayLaunchIdentity,
        sync: Option<(RemoteSyncOptions, Arc<DirectUsageBuffer>)>,
        observation: Option<Arc<GatewayObservation>>,
        redis: Option<Arc<crate::shared_redis::SharedRedis>>,
        tier2: Option<tier2_service::Tier2ScopePublisher>,
    ) -> Result<Self, GatewayLauncherError> {
        let clock: Arc<dyn bundle::BundleClock> = Arc::new(bundle::SystemBundleClock);
        let workspace = sync
            .as_ref()
            .map(|(options, _)| options.workspace.clone())
            .unwrap_or_default();
        let tier2_enabled = tier2.is_some();
        let (upstream_capture, upstream_worker) = if sync.is_some() {
            let (queue, worker) =
                super::core_runtime::observation::upstream_capture::UpstreamCaptureQueue::new();
            (Some(queue), Some(worker))
        } else {
            (None, None)
        };
        let installer = new_installer(workspace, clock, redis.clone(), tier2, upstream_capture)?;
        let ports = installer.production_ports().with_shared_redis(redis);
        let mut runtime = match observation.clone() {
            Some(observation) => {
                ProductionGatewayRuntime::compose_control_plane_with_observation(ports, observation)
            }
            None => ProductionGatewayRuntime::compose_control_plane(ports),
        };
        if let Some(digest) = launch_identity.executable_sha256() {
            runtime = runtime.with_executable_sha256(Arc::clone(digest));
        }
        if tier2_enabled {
            runtime.set_content_capture(false);
        }
        let control_sync = sync
            .map(|(options, buffer)| {
                sync_service::management_services(
                    options,
                    buffer,
                    installer,
                    &mut runtime,
                    upstream_worker,
                )
            })
            .transpose()?;
        Ok(Self {
            listen,
            mode: super::GatewayMode::Production {
                runtime: Arc::new(runtime),
                #[cfg(feature = "e2e-test-control")]
                test_control: None,
            },
            launch_identity,
            listener_worker_threads: super::DEFAULT_LISTENER_WORKER_THREADS,
            control_sync,
            tier2: None,
        })
    }

    pub fn from_control_plane(
        listen: std::net::SocketAddr,
        origin: ControlPlaneOrigin,
        launch_identity: GatewayLaunchIdentity,
        assemble: impl FnOnce(&ControlPlaneOrigin) -> Result<ProductionPorts, GatewayLauncherError>,
    ) -> Result<Self, GatewayLauncherError> {
        Self::from_control_plane_and_observation(listen, origin, launch_identity, assemble, None)
    }

    pub fn from_control_plane_and_observation(
        listen: std::net::SocketAddr,
        origin: ControlPlaneOrigin,
        launch_identity: GatewayLaunchIdentity,
        assemble: impl FnOnce(&ControlPlaneOrigin) -> Result<ProductionPorts, GatewayLauncherError>,
        observation: Option<Arc<super::core_runtime::observation::GatewayObservation>>,
    ) -> Result<Self, GatewayLauncherError> {
        let ports = assemble(&origin)?;
        let mut runtime = match observation {
            Some(observation) => {
                ProductionGatewayRuntime::compose_control_plane_with_observation(ports, observation)
            }
            None => ProductionGatewayRuntime::compose_control_plane(ports),
        };
        if let Some(digest) = launch_identity.executable_sha256() {
            runtime = runtime.with_executable_sha256(Arc::clone(digest));
        }
        Self::from_runtime(listen, Arc::new(runtime))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authenticated_launcher_composes_direct_usage() {
        use hiroute_control_protocol::v1::InstanceIdentity;
        use std::time::Duration;

        let launcher = GatewayLauncher::standalone_control_plane(
            "127.0.0.1:8317".parse().unwrap(),
            GatewayLaunchIdentity::default(),
            Some(RemoteSyncOptions {
                channel: channel::ManagementChannel::new(
                    "https://localhost:9443".parse().unwrap(),
                    "ca.pem".into(),
                    "token".into(),
                    Duration::from_secs(1),
                )
                .unwrap(),
                workspace: Default::default(),
                instance: InstanceIdentity {
                    node_id: "a".repeat(64),
                    ..Default::default()
                },
                interval: Duration::from_secs(1),
            }),
            None,
            None,
        )
        .unwrap();
        let (_, usage) = launcher.control_sync.as_ref().unwrap();
        assert_eq!(usage.buffer.metrics().queue_batches(), 0);
        assert!(!usage.identity.process_epoch.is_empty());
        assert!(usage.generations.borrow().is_none());
        let super::super::GatewayMode::Production { runtime, .. } = launcher.mode else {
            panic!("expected production runtime");
        };
        assert!(runtime.observation().is_enabled());
    }

    #[test]
    fn accepts_https_origins_with_dns_ipv4_ipv6_and_optional_ports() {
        for origin in [
            "https://control.example",
            "https://control.example/",
            "https://control.example.:9443/",
            "https://127.0.0.1:9443",
            "https://[::1]",
            "https://[::1]:443/",
        ] {
            let parsed: ControlPlaneOrigin = origin.parse().unwrap();
            assert_eq!(parsed.as_uri().scheme_str(), Some("https"));
        }
    }

    #[test]
    fn rejects_malformed_hosts_ports_and_non_origin_urls() {
        for origin in [
            "https://control.example:0",
            "https://control.example:65536",
            "https://control.example:port",
            "https://-control.example",
            "https://control..example",
            "https://control.example/sync",
            "http://control.example",
            "https://user:secret@control.example",
            "https://control.example?workspace=one",
            "https://control.example#fragment",
        ] {
            assert!(origin.parse::<ControlPlaneOrigin>().is_err(), "{origin}");
        }
    }

    #[test]
    fn supplies_validated_origin_to_remote_assembly_and_propagates_failure() {
        let origin = "https://[::1]:8443/".parse().unwrap();
        let result = GatewayLauncher::from_control_plane(
            "127.0.0.1:8317".parse().unwrap(),
            origin,
            GatewayLaunchIdentity::default(),
            |origin| {
                assert_eq!(origin.as_uri().authority().unwrap().as_str(), "[::1]:8443");
                Err(GatewayLauncherError::Listener("assembly failed".into()))
            },
        );
        assert!(
            matches!(result, Err(GatewayLauncherError::Listener(message)) if message == "assembly failed")
        );
    }
}
