use super::*;
use std::path::{Path, PathBuf};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub(super) struct Fixture {
    pub(super) manifest: serde_json::Value,
    pub(super) root: PathBuf,
}

impl Fixture {
    pub(super) fn load() -> Self {
        let path = std::env::var_os("HIROUTE_REDIS_FIXTURE_MANIFEST")
            .expect("explicit real Redis tests require HIROUTE_REDIS_FIXTURE_MANIFEST");
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let root = PathBuf::from(manifest["root"].as_str().unwrap());
        assert_eq!(
            std::fs::read_to_string(root.join(".hiroute-redis-fixture"))
                .unwrap()
                .trim(),
            "hiroute.redis-fixture/v1"
        );
        Self { manifest, root }
    }

    pub(super) fn config(&self, role: &str) -> RedisConfig {
        let user = &self.manifest["users"][role];
        let mut config = RedisConfig::new(
            self.manifest["url"].as_str().unwrap().into(),
            user["username"].as_str().unwrap().into(),
            PathBuf::from(user["password_file"].as_str().unwrap()),
            PathBuf::from(self.manifest["tls"]["ca_file"].as_str().unwrap()),
            self.manifest["prefix"].as_str().unwrap().into(),
        );
        config.operation_timeout = Duration::from_millis(500);
        config.connection_timeout = Duration::from_secs(1);
        config.probe_interval = Duration::from_secs(60);
        config
    }

    pub(super) async fn admin(&self) -> redis::aio::MultiplexedConnection {
        self.config("operator")
            .client()
            .await
            .unwrap()
            .get_multiplexed_async_connection()
            .await
            .unwrap()
    }

    pub(super) fn key(&self, label: &str) -> String {
        format!(
            "{}session:t23-{}-{label}",
            self.manifest["prefix"].as_str().unwrap(),
            std::process::id()
        )
    }

    pub(super) fn address(&self) -> std::net::SocketAddr {
        std::net::SocketAddr::new(
            self.manifest["host"].as_str().unwrap().parse().unwrap(),
            self.manifest["port"].as_u64().unwrap() as u16,
        )
    }

    pub(super) async fn control(&self, command: &'static str) {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/redis-fixture.py");
        let root = self.root.clone();
        let output = tokio::task::spawn_blocking(move || {
            std::process::Command::new("python3")
                .arg(script)
                .arg("--root")
                .arg(root)
                .arg(command)
                .output()
                .unwrap()
        })
        .await
        .unwrap();
        assert!(
            output.status.success(),
            "fixture control failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

pub(super) fn scope() -> ExecutionScope {
    ExecutionScope::new(
        Instant::now() + Duration::from_secs(5),
        CancellationToken::new(),
    )
}

pub(super) async fn gateway(client: Arc<SharedRedis>) -> crate::server::ManagedGatewayHandle {
    use crate::server::remote::bundle::{BundleClock, BundleInstaller, SystemBundleClock};
    let installer = Arc::new(
        BundleInstaller::new(
            hiroute_domain::WorkspaceId::default(),
            Arc::new(SystemBundleClock),
            hiroute_domain::NativeProxyEnvironmentV1::from_variables("t23-test".into(), []),
        )
        .unwrap(),
    );
    let response = crate::server::remote::bundle::fixture::full_response(
        1,
        SystemBundleClock.sample().unix_ms,
        120_000,
        None,
    );
    installer.apply_verified_response(&response).unwrap();
    let mut ports = installer.production_ports();
    ports.shared_redis = Some(client);
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = probe.local_addr().unwrap();
    drop(probe);
    crate::server::GatewayLauncher::from_control_plane(
        address,
        "https://controlled-management.invalid".parse().unwrap(),
        crate::server::GatewayLaunchIdentity::default(),
        |_| Ok(ports),
    )
    .unwrap()
    .start_managed()
    .unwrap()
}

pub(super) async fn http(
    handle: &crate::server::ManagedGatewayHandle,
    path: &str,
) -> (u16, serde_json::Value) {
    let mut stream = tokio::net::TcpStream::connect(handle.listen_address())
        .await
        .unwrap();
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer enterprise-client-v1\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut bytes = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), stream.read_to_end(&mut bytes))
        .await
        .unwrap()
        .unwrap();
    let split = bytes
        .windows(4)
        .position(|part| part == b"\r\n\r\n")
        .unwrap();
    let status = std::str::from_utf8(&bytes[..split])
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    (status, serde_json::from_slice(&bytes[split + 4..]).unwrap())
}

pub(super) async fn wait_healthy(client: &Arc<SharedRedis>) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if client.ping(&scope()).await.is_ok()
            && client.diagnostics().status == RedisStatus::Healthy
        {
            return;
        }
        assert!(Instant::now() < deadline, "Redis did not recover");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
