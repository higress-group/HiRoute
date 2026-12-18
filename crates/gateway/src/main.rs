#![forbid(unsafe_code)]

mod wal_metrics_http;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use clap::Parser;
use hiroute_control_protocol::v1::InstanceIdentity;
use hiroute_diagnostics::{
    DiagnosticLevel,
    event::ProcessRole,
    record::Component,
    runtime::{DiagnosticRuntime, RuntimeConfig},
};
use hiroute_domain::WorkspaceId;
use hiroute_gateway::replay::ReplayConfig;
use hiroute_gateway::server::core_runtime::observation::wal::Tier1Wal;
use hiroute_gateway::server::remote::{
    ControlPlaneOrigin, RemoteSyncOptions, Tier2SenderOptions, channel::ManagementChannel,
};
#[cfg(feature = "e2e-test-control")]
use hiroute_gateway::server::test_control::E2eControlOptions;
use hiroute_gateway::server::{GatewayLaunchIdentity, GatewayLauncher, GatewayLauncherError};
use hiroute_gateway::shared_redis::{RedisConfig, RedisConfigError, SharedRedis};

#[derive(Debug, Parser)]
#[command(name = "hirouted")]
#[command(about = "HiRoute standalone gateway listener")]
struct Cli {
    #[arg(long, default_value = "gateway")]
    role: String,
    #[arg(long, default_value = "127.0.0.1:8317")]
    listen: SocketAddr,
    /// Optional PROCESS-22002 Oracle fixture compatibility mode.
    #[arg(long)]
    fixture: Option<PathBuf>,
    /// Durable aggregate publication LKG used by normal production mode.
    #[arg(long, default_value = "hiroute-gateway-lkg.json")]
    lkg: PathBuf,
    /// HTTPS gRPC origin for remote configuration.
    #[arg(long, conflicts_with_all = ["fixture", "publication", "credentials", "planner", "lkg"])]
    control_plane: Option<ControlPlaneOrigin>,
    /// Public CA bundle in the mounted management trust directory.
    #[arg(long, requires_all = ["control_plane", "wal_directory", "control_plane_token_file", "pod_name", "pod_uid", "pod_namespace", "service_account"])]
    control_plane_ca_file: Option<PathBuf>,
    /// Short-lived ServiceAccount token in the projected volume.
    #[arg(long, requires = "control_plane_ca_file")]
    control_plane_token_file: Option<PathBuf>,
    /// Kubernetes Pod name from the downward API.
    #[arg(long, requires = "control_plane_ca_file")]
    pod_name: Option<String>,
    /// Kubernetes Pod UID from the downward API.
    #[arg(long, requires = "control_plane_ca_file")]
    pod_uid: Option<String>,
    /// Namespace of the Gateway Pod.
    #[arg(long, requires = "control_plane_ca_file")]
    pod_namespace: Option<String>,
    /// ServiceAccount assigned to the Gateway Pod.
    #[arg(long, requires = "control_plane_ca_file")]
    service_account: Option<String>,
    /// Workspace to synchronize (defaults to personal/default).
    #[arg(long, requires = "control_plane_ca_file")]
    sync_workspace: Option<String>,
    /// Delay between completed synchronization attempts in milliseconds (default 5000).
    #[arg(long, requires = "control_plane_ca_file", value_parser = clap::value_parser!(u64).range(1..))]
    sync_interval_ms: Option<u64>,
    /// Exclusive retained Tier 1 WAL directory; never a configuration cache.
    #[arg(long, requires = "control_plane")]
    wal_directory: Option<PathBuf>,
    /// Optional private Prometheus listener for durable WAL delivery statistics.
    #[arg(long, requires_all = ["control_plane_ca_file", "wal_directory"])]
    wal_metrics_listen: Option<SocketAddr>,
    /// Enable optional telemetry with a separate exclusive Content emptyDir.
    #[arg(long, requires_all = ["control_plane_ca_file", "wal_directory", "tier2_timeout_ms"])]
    tier2_content_directory: Option<PathBuf>,
    /// Capture permitted conversation content; lifecycle alone remains enabled otherwise.
    #[arg(long, requires = "tier2_content_directory")]
    tier2_capture_content: bool,
    /// Prepare the content sender and capture only when the pinned management policy permits it.
    #[arg(
        long,
        requires = "tier2_content_directory",
        conflicts_with = "tier2_capture_content"
    )]
    tier2_managed_content: bool,
    /// Original per-call Tier 2 deadline in milliseconds.
    #[arg(long, requires = "tier2_content_directory", value_parser = clap::value_parser!(u64).range(1..))]
    tier2_timeout_ms: Option<u64>,
    /// Optional TLS Redis origin for enterprise shared state. Omitting it selects Local.
    #[arg(long, requires_all = ["control_plane", "redis_username", "redis_password_file", "redis_ca_file", "redis_prefix"])]
    redis_url: Option<String>,
    /// Redis workload ACL user.
    #[arg(long, requires = "redis_url")]
    redis_username: Option<String>,
    /// UTF-8 Redis password file, with an optional final line ending.
    #[arg(long, requires = "redis_url")]
    redis_password_file: Option<PathBuf>,
    /// Redis server CA trust bundle in PEM format.
    #[arg(long, requires = "redis_url")]
    redis_ca_file: Option<PathBuf>,
    /// Literal tenant key prefix ending in a colon.
    #[arg(long, requires = "redis_url")]
    redis_prefix: Option<String>,
    /// Optional file containing a 64-digit hexadecimal AES-256-GCM history key.
    #[arg(long, requires = "redis_url")]
    redis_content_key_file: Option<PathBuf>,
    #[arg(long, requires = "redis_url")]
    redis_max_in_flight: Option<usize>,
    #[arg(long, requires = "redis_url")]
    redis_connect_timeout_ms: Option<u64>,
    #[arg(long, requires = "redis_url")]
    redis_operation_timeout_ms: Option<u64>,
    #[arg(long, requires = "redis_url")]
    redis_probe_interval_ms: Option<u64>,
    /// Optional sealed v2 publication applied through the production feed at
    /// startup. It is never interpreted as an Oracle fixture.
    #[arg(long, conflicts_with = "fixture")]
    publication: Option<PathBuf>,
    /// Exact-key credential authority used by production Provider attempts.
    #[arg(long, conflicts_with = "fixture")]
    credentials: Option<PathBuf>,
    /// Optional sealed static Planner/profile input for production requests.
    #[arg(long, conflicts_with = "fixture")]
    planner: Option<PathBuf>,
    /// Private local diagnostic root for this standalone process.
    #[arg(long)]
    diagnostics_root: Option<PathBuf>,
    /// Temporary diagnostic level; never changes the saved setting.
    #[arg(long, requires = "diagnostics_root")]
    diagnostic_level_override: Option<DiagnosticLevel>,
    #[cfg(feature = "e2e-test-control")]
    /// Explicit, sealed real-process E2E control endpoint. Hidden so normal
    /// production discovery cannot mistake this for a supported operator API.
    #[arg(
        long,
        hide = true,
        conflicts_with = "fixture",
        requires = "e2e_control_nonce_file"
    )]
    e2e_control_listen: Option<SocketAddr>,
    #[cfg(feature = "e2e-test-control")]
    #[arg(
        long,
        hide = true,
        conflicts_with = "fixture",
        requires = "e2e_control_listen"
    )]
    e2e_control_nonce_file: Option<PathBuf>,
}

impl Cli {
    fn sync_options(
        &self,
    ) -> Result<Option<RemoteSyncOptions>, Box<dyn std::error::Error + Send + Sync>> {
        let Some(ca_file) = &self.control_plane_ca_file else {
            return Ok(None);
        };
        let required = |value: &Option<String>| -> Result<String, &'static str> {
            value
                .clone()
                .filter(|s| !s.trim().is_empty())
                .ok_or("missing Gateway workload identity")
        };
        let channel = ManagementChannel::new(
            self.control_plane
                .clone()
                .ok_or("missing management Service origin")?,
            ca_file.clone(),
            self.control_plane_token_file
                .clone()
                .ok_or("missing projected token file")?,
            Duration::from_secs(5),
        )?;
        Ok(Some(RemoteSyncOptions {
            channel,
            workspace: WorkspaceId::parse(
                self.sync_workspace
                    .as_deref()
                    .unwrap_or(WorkspaceId::DEFAULT),
            )?,
            instance: InstanceIdentity {
                namespace: required(&self.pod_namespace)?,
                service_account: required(&self.service_account)?,
                pod_name: required(&self.pod_name)?,
                pod_uid: required(&self.pod_uid)?,
                ..Default::default()
            },
            interval: Duration::from_millis(self.sync_interval_ms.unwrap_or(5_000)),
        }))
    }

    fn shared_redis(&self) -> Result<Option<std::sync::Arc<SharedRedis>>, RedisConfigError> {
        let Some(endpoint) = &self.redis_url else {
            return Ok(None);
        };
        let mut config = RedisConfig::new(
            endpoint.clone(),
            self.redis_username
                .clone()
                .ok_or(RedisConfigError::Credentials)?,
            self.redis_password_file
                .clone()
                .ok_or(RedisConfigError::Credentials)?,
            self.redis_ca_file
                .clone()
                .ok_or(RedisConfigError::Credentials)?,
            self.redis_prefix.clone().ok_or(RedisConfigError::Prefix)?,
        );
        config.content_key_file = self.redis_content_key_file.clone();
        if let Some(value) = self.redis_max_in_flight {
            config.max_in_flight = value;
        }
        if let Some(value) = self.redis_connect_timeout_ms {
            config.connection_timeout = std::time::Duration::from_millis(value);
        }
        if let Some(value) = self.redis_operation_timeout_ms {
            config.operation_timeout = std::time::Duration::from_millis(value);
        }
        if let Some(value) = self.redis_probe_interval_ms {
            config.probe_interval = std::time::Duration::from_millis(value);
        }
        SharedRedis::new(config).map(Some)
    }
}

fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let cli = Cli::parse();
    if cli.role != "gateway" {
        return Err(GatewayLauncherError::UnsupportedRole(cli.role).into());
    }
    let sync = cli.sync_options()?;
    let redis = cli.shared_redis()?;
    let wal = match cli.wal_directory.as_deref() {
        Some(root) => Some(Tier1Wal::open_isolated(
            root,
            &ReplayConfig::from_environment()?.root,
        )?),
        None => None,
    };
    let _wal_metrics = match (cli.wal_metrics_listen, wal.as_ref()) {
        (Some(listen), Some(wal)) => Some(wal_metrics_http::WalMetricsListener::start(
            listen,
            wal.metrics()?,
        )?),
        (Some(_), None) => return Err("WAL metrics require an exclusive WAL".into()),
        (None, _) => None,
    };
    let diagnostics = cli.diagnostics_root.as_ref().map(|root| {
        DiagnosticRuntime::start(RuntimeConfig {
            root: root.clone(),
            role: ProcessRole::Daemon,
            component: Component::Gateway,
            parent_session_id: None,
            level_override: cli.diagnostic_level_override,
        })
    });
    if let Some(runtime) = &diagnostics {
        hiroute_diagnostics::panic::install_panic_hook(runtime.handle().clone());
    }
    let launch_identity = GatewayLaunchIdentity::from_environment()?;
    let launcher = match (cli.control_plane, cli.fixture) {
        (Some(_), None) => {
            eprintln!("gateway configuration source: control-plane");
            if let Some(content_directory) = cli.tier2_content_directory {
                let sync =
                    sync.ok_or("Tier 2 requires authenticated control-plane synchronization")?;
                let options = Tier2SenderOptions {
                    content_directory,
                    capture_content: cli.tier2_capture_content,
                    managed_capture: cli.tier2_managed_content,
                    rpc_timeout: Duration::from_millis(
                        cli.tier2_timeout_ms.ok_or("missing Tier 2 timeout")?,
                    ),
                    port: std::sync::Arc::new(sync.channel.clone()),
                };
                GatewayLauncher::standalone_control_plane_with_tier2(
                    cli.listen,
                    launch_identity,
                    sync,
                    wal.ok_or("Tier 2 requires an exclusive Tier 1 WAL")?,
                    redis,
                    options,
                    #[cfg(feature = "e2e-test-control")]
                    cli.e2e_control_listen
                        .zip(cli.e2e_control_nonce_file)
                        .map(|(listen, nonce_file)| E2eControlOptions { listen, nonce_file }),
                )?
                .0
            } else {
                GatewayLauncher::standalone_control_plane(
                    cli.listen,
                    launch_identity,
                    sync,
                    wal,
                    redis,
                    #[cfg(feature = "e2e-test-control")]
                    cli.e2e_control_listen
                        .zip(cli.e2e_control_nonce_file)
                        .map(|(listen, nonce_file)| E2eControlOptions { listen, nonce_file }),
                )?
            }
        }
        (_, Some(fixture)) => {
            eprintln!("gateway configuration source: fixture");
            GatewayLauncher::from_fixture_with_identity(cli.listen, &fixture, launch_identity)?
        }
        (None, None) => {
            eprintln!("gateway configuration source: files");
            #[cfg(feature = "e2e-test-control")]
            {
                let test_control = cli
                    .e2e_control_listen
                    .zip(cli.e2e_control_nonce_file)
                    .map(|(listen, nonce_file)| E2eControlOptions { listen, nonce_file });
                GatewayLauncher::production_with_runtime_files_planner_test_control_and_identity(
                    cli.listen,
                    &cli.lkg,
                    cli.publication.as_deref(),
                    cli.credentials.as_deref(),
                    cli.planner.as_deref(),
                    test_control,
                    launch_identity,
                )?
            }
            #[cfg(not(feature = "e2e-test-control"))]
            {
                GatewayLauncher::production_with_runtime_files_and_planner_with_identity(
                    cli.listen,
                    &cli.lkg,
                    cli.publication.as_deref(),
                    cli.credentials.as_deref(),
                    cli.planner.as_deref(),
                    launch_identity,
                )?
            }
        }
    };
    let launcher = match &diagnostics {
        Some(runtime) => launcher.with_diagnostics(runtime.port()),
        None => launcher,
    };
    launcher.serve()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn wal_metrics_listener_is_opt_in_and_requires_authenticated_wal_mode() {
        assert!(
            Cli::try_parse_from(["hirouted"])
                .unwrap()
                .wal_metrics_listen
                .is_none()
        );
        assert!(
            Cli::try_parse_from(["hirouted", "--wal-metrics-listen", "127.0.0.1:9090"]).is_err()
        );
        assert!(
            Cli::try_parse_from([
                "hirouted",
                "--control-plane",
                "https://control.example",
                "--wal-directory",
                "/gateway/wal",
                "--wal-metrics-listen",
                "127.0.0.1:9090",
            ])
            .is_err()
        );
        let remote = [
            "hirouted",
            "--control-plane",
            "https://control.example",
            "--control-plane-ca-file",
            "ca.pem",
            "--control-plane-token-file",
            "token",
            "--pod-name",
            "gateway-0",
            "--pod-uid",
            "pod",
            "--pod-namespace",
            "ns",
            "--service-account",
            "gateway",
            "--wal-directory",
            "/gateway/wal",
            "--wal-metrics-listen",
            "127.0.0.1:9090",
        ];
        assert_eq!(
            Cli::try_parse_from(remote).unwrap().wal_metrics_listen,
            Some("127.0.0.1:9090".parse().unwrap())
        );
        assert!(
            Cli::try_parse_from(remote.into_iter().chain(["--fixture", "fixture.json"])).is_err()
        );
    }

    #[test]
    fn redis_configuration_is_complete_secure_and_opt_in() {
        assert!(
            Cli::try_parse_from(["hirouted", "--redis-content-key-file", "history-key"]).is_err()
        );
        let local = Cli::try_parse_from(["hirouted"]).unwrap();
        assert!(local.shared_redis().unwrap().is_none());
        assert!(
            Cli::try_parse_from(["hirouted", "--redis-url", "rediss://localhost:6379"]).is_err()
        );
        let cli = Cli::try_parse_from([
            "hirouted",
            "--control-plane",
            "https://control.example",
            "--redis-url",
            "rediss://localhost:6379",
            "--redis-username",
            "gateway",
            "--redis-password-file",
            "password",
            "--redis-ca-file",
            "ca.pem",
            "--redis-prefix",
            "tenant:",
        ])
        .unwrap();
        assert!(cli.shared_redis().unwrap().is_some());
        let mut insecure = cli;
        insecure.redis_url = Some("redis://localhost:6379".into());
        assert!(matches!(
            insecure.shared_redis(),
            Err(RedisConfigError::Endpoint)
        ));
    }

    #[test]
    fn active_sync_requires_complete_workload_identity_trust_and_wal() {
        let inputs = [
            ("--control-plane", "https://management.ns.svc"),
            ("--control-plane-ca-file", "trust/ca.pem"),
            ("--control-plane-token-file", "identity/token"),
            ("--pod-name", "gateway-0"),
            ("--pod-uid", "uid"),
            ("--pod-namespace", "ns"),
            ("--service-account", "gateway"),
            ("--wal-directory", "/gateway/wal"),
        ];
        let args = |omit: usize| {
            std::iter::once("hirouted").chain(
                inputs
                    .iter()
                    .enumerate()
                    .filter(move |(index, _)| *index != omit)
                    .flat_map(|(_, (key, value))| [*key, *value]),
            )
        };
        for (index, (flag, _)) in inputs.iter().enumerate() {
            assert!(Cli::try_parse_from(args(index)).is_err(), "missing {flag}");
        }
        let sync = Cli::try_parse_from(args(inputs.len()))
            .unwrap()
            .sync_options()
            .unwrap()
            .unwrap();
        assert_eq!(sync.workspace, WorkspaceId::default());
        assert_eq!(sync.interval, Duration::from_secs(5));
        assert_eq!(sync.instance.pod_uid, "uid");
        assert!(
            Cli::try_parse_from(args(inputs.len()).chain(["--sync-interval-ms", "0"])).is_err()
        );
        assert!(
            Cli::try_parse_from(["hirouted", "--control-plane", "https://control"])
                .unwrap()
                .sync_options()
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn tier2_managed_content_requires_sender_and_conflicts_with_legacy_capture() {
        assert!(Cli::try_parse_from(["hirouted", "--tier2-managed-content"]).is_err());
        let sender = [
            "hirouted",
            "--control-plane",
            "https://management.ns.svc",
            "--control-plane-ca-file",
            "trust/ca.pem",
            "--control-plane-token-file",
            "identity/token",
            "--pod-name",
            "gateway-0",
            "--pod-uid",
            "uid",
            "--pod-namespace",
            "ns",
            "--service-account",
            "gateway",
            "--wal-directory",
            "/gateway/wal",
            "--tier2-content-directory",
            "/gateway/content",
            "--tier2-timeout-ms",
            "5000",
        ];
        let lifecycle = Cli::try_parse_from(sender).unwrap();
        assert!(!lifecycle.tier2_managed_content && !lifecycle.tier2_capture_content);
        let legacy =
            Cli::try_parse_from(sender.into_iter().chain(["--tier2-capture-content"])).unwrap();
        assert!(legacy.tier2_capture_content && !legacy.tier2_managed_content);
        let managed =
            Cli::try_parse_from(sender.into_iter().chain(["--tier2-managed-content"])).unwrap();
        assert!(managed.tier2_managed_content && !managed.tier2_capture_content);
        assert!(
            Cli::try_parse_from(
                sender
                    .into_iter()
                    .chain(["--tier2-managed-content", "--tier2-capture-content",])
            )
            .is_err()
        );
    }

    #[test]
    fn e2e_control_flags_are_hidden_from_normal_help() {
        let help = Cli::command().render_long_help().to_string();
        assert!(!help.contains("e2e-control"));
    }

    #[cfg(not(feature = "e2e-test-control"))]
    #[test]
    fn normal_build_rejects_test_control_flags() {
        assert!(
            Cli::try_parse_from(["hirouted", "--e2e-control-listen", "127.0.0.1:8318"]).is_err()
        );
    }
}
