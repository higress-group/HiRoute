#![forbid(unsafe_code)]

mod usage_metrics_http;

use std::net::SocketAddr;
use std::num::NonZeroU8;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use hiroute_control_protocol::v1::InstanceIdentity;
use hiroute_diagnostics::{
    DiagnosticLevel,
    event::ProcessRole,
    record::Component,
    runtime::{DiagnosticRuntime, RuntimeConfig},
};
use hiroute_gateway::server::core_runtime::observation::direct_usage::DirectUsageBuffer;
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
#[command(group(clap::ArgGroup::new("node_credentials").args(["join_token_file", "node_identity_dir"]).multiple(true)))]
struct Cli {
    #[arg(long, default_value = "gateway")]
    role: String,
    #[arg(long, default_value = "127.0.0.1:8317")]
    listen: SocketAddr,
    /// Override HTTP workers (1-255). Authenticated sync uses available CPUs, other modes use 2.
    #[arg(long)]
    listener_worker_threads: Option<NonZeroU8>,
    /// Optional PROCESS-22002 Oracle fixture compatibility mode.
    #[arg(long)]
    fixture: Option<PathBuf>,
    /// Durable aggregate publication LKG used by normal production mode.
    #[arg(long, default_value = "hiroute-gateway-lkg.json")]
    lkg: PathBuf,
    /// HTTPS gRPC origin for remote configuration.
    #[arg(long, conflicts_with_all = ["fixture", "publication", "credentials", "planner", "lkg"])]
    control_plane: Option<ControlPlaneOrigin>,
    /// Management server CA bundle obtained through a trusted channel.
    #[arg(long, requires_all = ["control_plane", "node_credentials"])]
    control_plane_ca_file: Option<PathBuf>,
    /// Reusable gateway credential for enrollment. Disable it to block new registrations.
    #[arg(long, requires = "control_plane_ca_file")]
    join_token_file: Option<PathBuf>,
    /// Optional private identity directory for a fixed host. Never share it across nodes.
    #[arg(long, requires = "control_plane_ca_file")]
    node_identity_dir: Option<PathBuf>,
    /// Optional expected workspace. Enrollment determines the actual authorized workspace.
    #[arg(long, requires = "control_plane_ca_file")]
    sync_workspace: Option<String>,
    /// Maximum normal synchronization period in milliseconds (default 5000).
    #[arg(long, requires = "control_plane_ca_file", value_parser = clap::value_parser!(u64).range(1..))]
    sync_interval_ms: Option<u64>,
    /// Enable optional telemetry with a separate exclusive Content emptyDir.
    #[arg(long, requires_all = ["control_plane_ca_file", "tier2_timeout_ms"])]
    tier2_content_directory: Option<PathBuf>,
    /// Prepare the content sender and capture only when the pinned management policy permits it.
    #[arg(long, requires = "tier2_content_directory")]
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
    fn listener_workers(&self, authenticated: bool, cpus: Option<usize>) -> NonZeroU8 {
        self.listener_worker_threads
            .or_else(|| {
                cpus.filter(|_| authenticated)
                    .and_then(|n| NonZeroU8::new(n.min(u8::MAX as usize) as u8))
            })
            .unwrap_or(hiroute_gateway::server::DEFAULT_LISTENER_WORKER_THREADS)
    }

    async fn sync_options(
        &self,
    ) -> Result<Option<RemoteSyncOptions>, Box<dyn std::error::Error + Send + Sync>> {
        let Some(ca_file) = &self.control_plane_ca_file else {
            return Ok(None);
        };
        let mut channel = ManagementChannel::new(
            self.control_plane
                .clone()
                .ok_or("missing management origin")?,
            ca_file.clone(),
            self.join_token_file.clone().unwrap_or_default(),
            Duration::from_secs(5),
        )?;
        if let Some(directory) = &self.node_identity_dir {
            channel = channel.with_identity_directory(directory.clone())?;
        }
        let (node_id, workspace) = channel.initialize(self.sync_workspace.as_deref()).await?;
        Ok(Some(RemoteSyncOptions {
            channel,
            workspace,
            instance: InstanceIdentity {
                node_id,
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
    // Keep the startup runtime alive for the shared tonic channel while Pingora
    // owns its listener threads and background-service runtimes.
    let control_runtime = cli
        .control_plane_ca_file
        .as_ref()
        .map(|_| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
        })
        .transpose()?;
    let sync = match &control_runtime {
        Some(runtime) => runtime.block_on(cli.sync_options())?,
        None => None,
    };
    let workers = cli.listener_workers(
        sync.is_some(),
        std::thread::available_parallelism().ok().map(|n| n.get()),
    );
    let redis = cli.shared_redis()?;
    let direct = sync
        .as_ref()
        .map(|_| Arc::new(DirectUsageBuffer::default()));
    // Keep the metrics socket on the same interface as the model listener.
    // A loopback-only instance must not start a wildcard listener.
    let _usage_metrics = if let Some(buffer) = &direct {
        let mut listen = cli.listen;
        listen.set_port(usage_metrics_http::PORT);
        if listen == cli.listen {
            return Err(format!(
                "Gateway model listener conflicts with internal metrics at {listen}"
            )
            .into());
        }
        let metrics = buffer.metrics();
        Some(
            usage_metrics_http::MetricsListener::start_renderer(listen, move || {
                metrics.render_prometheus()
            })
            .map_err(|err| format!("Cannot start Gateway metrics at {listen}: {err}"))?,
        )
    } else {
        None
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
            match sync {
                Some(sync) => {
                    let tier2 =
                        cli.tier2_content_directory
                            .map(|content_directory| Tier2SenderOptions {
                                content_directory,
                                managed_capture: cli.tier2_managed_content,
                                rpc_timeout: Duration::from_millis(
                                    cli.tier2_timeout_ms
                                        .expect("required with Tier 2 directory"),
                                ),
                                port: Arc::new(sync.channel.clone()),
                            });
                    GatewayLauncher::standalone_authenticated_control_plane(
                        cli.listen,
                        launch_identity,
                        sync,
                        direct.expect("authenticated usage buffer"),
                        redis,
                        tier2,
                    )?
                }
                None => GatewayLauncher::standalone_control_plane(
                    cli.listen,
                    launch_identity,
                    None,
                    None,
                    redis,
                )?,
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
    launcher.with_listener_worker_threads(workers).serve()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn authenticated_listener_uses_available_cpus_and_preserves_local_defaults() {
        let cli = Cli::try_parse_from(["hirouted"]).unwrap();
        assert_eq!(cli.listener_workers(false, Some(8)).get(), 2);
        assert_eq!(cli.listener_workers(true, None).get(), 2);
        for (cpus, expected) in [(1, 1), (2, 2), (8, 8), (256, 255)] {
            assert_eq!(cli.listener_workers(true, Some(cpus)).get(), expected);
        }
    }

    #[test]
    fn listener_worker_threads_have_a_bounded_explicit_override() {
        let parse = |s: &str| Cli::try_parse_from(["hirouted", "--listener-worker-threads", s]);
        for workers in [1, 4, 255] {
            let cli = parse(&workers.to_string()).unwrap();
            for authenticated in [true, false] {
                assert_eq!(cli.listener_workers(authenticated, Some(8)).get(), workers);
            }
        }
        for invalid in ["0", "-1", "256", "1.5"] {
            assert!(parse(invalid).is_err());
        }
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
    fn active_sync_requires_registration_credential_and_trust() {
        let inputs = [
            ("--control-plane", "https://management.ns.svc"),
            ("--control-plane-ca-file", "trust/ca.pem"),
            ("--join-token-file", "identity/join.token"),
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
        let cli = Cli::try_parse_from(args(inputs.len())).unwrap();
        for (flag, value) in [
            ("--usage-metrics-listen", "127.0.0.1:0"),
            ("--usage-buffer-max-bytes", "8192"),
            ("--usage-buffer-max-batches", "5"),
        ] {
            assert!(Cli::try_parse_from(["hirouted", flag, value]).is_err());
            assert!(Cli::try_parse_from(args(inputs.len()).chain([flag, value])).is_err());
        }
        assert!(cli.sync_workspace.is_none());
        assert!(cli.node_identity_dir.is_none());
        let restored = Cli::try_parse_from([
            "hirouted",
            "--control-plane",
            "https://management.test",
            "--control-plane-ca-file",
            "ca.pem",
            "--node-identity-dir",
            "node-private",
        ])
        .unwrap();
        assert!(restored.join_token_file.is_none());
        assert!(restored.node_identity_dir.is_some());
        assert!(
            Cli::try_parse_from(args(inputs.len()).chain(["--sync-interval-ms", "0"])).is_err()
        );
        for flag in [
            "--control-plane-token-file",
            "--pod-name",
            "--pod-uid",
            "--pod-namespace",
            "--service-account",
        ] {
            assert!(Cli::try_parse_from(args(inputs.len()).chain([flag, "retired"])).is_err());
        }
    }

    #[test]
    fn tier2_managed_content_requires_sender_and_legacy_flag_is_rejected() {
        assert!(Cli::try_parse_from(["hirouted", "--tier2-managed-content"]).is_err());
        let sender = [
            "hirouted",
            "--control-plane",
            "https://management.ns.svc",
            "--control-plane-ca-file",
            "trust/ca.pem",
            "--join-token-file",
            "identity/join.token",
            "--tier2-content-directory",
            "/gateway/content",
            "--tier2-timeout-ms",
            "5000",
        ];
        let lifecycle = Cli::try_parse_from(sender).unwrap();
        assert!(!lifecycle.tier2_managed_content);
        let managed =
            Cli::try_parse_from(sender.into_iter().chain(["--tier2-managed-content"])).unwrap();
        assert!(managed.tier2_managed_content);
        let error =
            Cli::try_parse_from(sender.into_iter().chain(["--tier2-capture-content"])).unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::UnknownArgument);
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
