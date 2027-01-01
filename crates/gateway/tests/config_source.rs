//! Standalone source-selection regressions. Released-input replay belongs to T02.

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const DEFAULT_LKG: &str = "hiroute-gateway-lkg.json";
const NONCE: &str = "source-selection-fixture-nonce-00000001";

#[test]
fn removed_reporting_options_are_rejected_before_startup() {
    for flag in [
        "--wal-directory",
        "--wal-metrics-listen",
        "--usage-buffer-max-bytes",
        "--usage-buffer-max-batches",
        "--usage-metrics-listen",
    ] {
        let root = TestRoot::new();
        let listen = available_address();
        let output = failure(
            &root,
            listen,
            &[
                "--control-plane",
                "https://control.example:9443",
                flag,
                "unused",
            ],
        );
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(
            error.contains("unexpected argument") && error.contains(flag),
            "{error}"
        );
        assert_eq!(root.entries(), 0);
    }
}

#[test]
fn explicit_control_plane_conflicts_with_every_local_source_before_listening() {
    for (flag, value) in [
        ("--fixture", "missing-local-input.json"),
        ("--publication", "missing-local-input.json"),
        ("--credentials", "missing-local-input.json"),
        ("--planner", "missing-local-input.json"),
        ("--lkg", "missing-local-input.json"),
        ("--lkg", DEFAULT_LKG),
    ] {
        let root = TestRoot::new();
        let reservation = TcpListener::bind("127.0.0.1:0").unwrap();
        let listen = reservation.local_addr().unwrap();
        let output = failure(
            &root,
            listen,
            &[
                "--control-plane",
                "https://control.example:9443",
                flag,
                value,
                "--diagnostics-root",
                "diagnostics",
            ],
        );
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains("--control-plane"), "{flag}: {error}");
        assert!(error.contains(flag), "{flag}: {error}");
        assert_eq!(root.entries(), 0, "{flag} initialized local state");
    }
}

#[test]
fn control_plane_accepts_only_an_https_grpc_origin() {
    for origin in [
        "http://control.example:9443",
        "control.example:9443",
        "https://user:secret@control.example:9443",
        "https://control.example:9443/sync",
        "https://control.example:9443?tenant=one",
        "https://control.example:9443#fragment",
    ] {
        let root = TestRoot::new();
        let output = failure(&root, available_address(), &["--control-plane", origin]);
        assert!(!output.status.success(), "accepted {origin}");
        assert_eq!(root.entries(), 0, "invalid origin initialized local state");
    }
}

#[test]
fn remote_cold_start_is_not_ready_and_never_opens_default_lkg() {
    // An invalid local LKG would refuse file-mode startup if accidentally read.
    let root = TestRoot::new();
    let sentinel = b"retained local deployment bytes";
    fs::write(root.path().join(DEFAULT_LKG), sentinel).unwrap();
    let address = available_address();
    let mut process = Process::spawn(&root, address, &["--control-plane", "https://127.0.0.1:1"]);
    let response = process.wait_response(address, "/_hiroute/ready", "");
    assert!(response.starts_with("HTTP/1.1 503"), "{response}");
    assert!(response.contains("not_ready"), "{response}");
    let models = process.wait_response(address, "/v1/models", "");
    assert!(models.starts_with("HTTP/1.1 503"), "{models}");
    assert_eq!(fs::read(root.path().join(DEFAULT_LKG)).unwrap(), sentinel);
    assert_eq!(root.entries(), 1, "remote startup created local state");
}

#[test]
fn remote_cold_start_without_lkg_creates_no_files() {
    let root = TestRoot::new();
    let address = available_address();
    let mut process = Process::spawn(&root, address, &["--control-plane", "https://127.0.0.1:1/"]);
    let response = process.wait_response(address, "/_hiroute/ready", "");
    assert!(response.starts_with("HTTP/1.1 503"), "{response}");
    assert_eq!(root.entries(), 0, "remote startup created a local LKG");
}

const AUTHENTICATED_REMOTE: &[&str] = &[
    "--control-plane",
    "https://localhost:1",
    "--control-plane-ca-file",
    "ca.pem",
    "--join-token-file",
    "join.token",
];

#[test]
fn remote_registration_fails_before_opening_listeners_or_creating_content_state() {
    let root = TestRoot::new();
    let address = available_address();
    let content = root.path().canonicalize().unwrap().join("content");
    let mut args = AUTHENTICATED_REMOTE.to_vec();
    args.extend([
        "--tier2-content-directory",
        content.to_str().unwrap(),
        "--tier2-timeout-ms",
        "1000",
        "--tier2-managed-content",
    ]);
    let output = failure(&root, address, &args);
    assert!(String::from_utf8_lossy(&output.stderr).contains("TrustBundleRead"));
    assert!(!content.exists());
    assert_eq!(root.entries(), 0);
    assert!(TcpListener::bind(address).is_ok());
}

#[test]
fn retired_kubernetes_credentials_and_pod_parameters_are_rejected() {
    let root = TestRoot::new();
    for option in [
        "--control-plane-token-file",
        "--pod-name",
        "--pod-uid",
        "--pod-namespace",
        "--service-account",
    ] {
        let output = failure(&root, available_address(), &[option, "unused"]);
        assert!(String::from_utf8_lossy(&output.stderr).contains("unexpected argument"));
        assert_eq!(root.entries(), 0);
    }
}

#[test]
fn file_mode_keeps_default_lkg_and_explicit_lkg_selection() {
    let root = TestRoot::new();
    let sentinel = b"invalid default LKG must still refuse startup";
    fs::write(root.path().join(DEFAULT_LKG), sentinel).unwrap();
    failure(&root, available_address(), &[]);
    assert_eq!(fs::read(root.path().join(DEFAULT_LKG)).unwrap(), sentinel);

    let address = available_address();
    let mut process = Process::spawn(&root, address, &["--lkg", "explicit-missing.json"]);
    let response = process.wait_response(address, "/_hiroute/ready", "");
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.contains("\"status\":\"ready\""), "{response}");
    let (_, body) = response.split_once("\r\n\r\n").unwrap();
    let ready: Value = serde_json::from_str(body).unwrap();
    assert_eq!(ready["schema_version"], "hiroute.gateway.ready/v2");
    assert!(ready.get("node_id").is_none());
    assert!(ready.get("workspace_id").is_none());
    assert!(!root.path().join("explicit-missing.json").exists());
    assert_eq!(fs::read(root.path().join(DEFAULT_LKG)).unwrap(), sentinel);
}

#[test]
fn old_planner_sidecar_still_refuses_startup() {
    let root = TestRoot::new();
    fs::write(root.path().join("planner.json"), b"{}").unwrap();
    let output = failure(&root, available_address(), &["--planner", "planner.json"]);
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("RuntimeAuthority"), "{error}");
    assert!(!root.path().join(DEFAULT_LKG).exists());
}

#[test]
fn fixture_with_explicit_lkg_keeps_fixture_semantics_and_ignores_lkg() {
    let root = TestRoot::new();
    let sentinel = b"fixture mode ignores this invalid LKG";
    fs::write(root.path().join("ignored-lkg.json"), sentinel).unwrap();
    fs::write(root.path().join("ready.json"), b"").unwrap();
    fs::write(
        root.path().join("fixture.json"),
        serde_json::to_vec(&fixture(root.path())).unwrap(),
    )
    .unwrap();
    let address = available_address();
    let mut process = Process::spawn(
        &root,
        address,
        &["--fixture", "fixture.json", "--lkg", "ignored-lkg.json"],
    );
    let response = process.wait_response(
        address,
        &format!("/_hiroute/oracle-ready/{NONCE}"),
        &format!("x-hiroute-oracle-nonce: {NONCE}\r\n"),
    );
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.contains(NONCE), "{response}");
    assert_eq!(
        fs::read(root.path().join("ignored-lkg.json")).unwrap(),
        sentinel
    );
    assert!(!root.path().join(DEFAULT_LKG).exists());
}

fn fixture(root: &Path) -> Value {
    // Match the frozen envelope's serialization order with either serde map feature.
    let mut publication = json!({
        "schema_version": "hiroute.gateway.publication-snapshot/v1",
        "authority": {"issuer": "source-test", "subject": "gateway", "policy_revision": "1"},
        "epoch": 1,
        "revision": "1",
        "payload_digest": "",
        "protocol_routes": [{}],
        "alias_index": [{}],
        "grant_index": [{}],
        "agent_plans": [{}],
        "adapter_catalog": [{}],
        "model_catalog": {}
    });
    let mut unsigned = publication.clone();
    unsigned.as_object_mut().unwrap().remove("payload_digest");
    let digest = format!(
        "sha256:{:x}",
        Sha256::digest(serde_json::to_vec(&unsigned).unwrap())
    );
    publication["payload_digest"] = digest.into();
    json!({
        "schema_version": "hiroute.gateway.e2e-fixture/v2",
        "oracle_version": "p0-gateway-oracle-v1",
        "contract_digest": format!("sha256:{}", "a".repeat(64)),
        "publication": publication,
        "provider_bindings": [{
            "binding_ref": "source-test", "credential_ref": "test-key",
            "endpoint": "http://127.0.0.1:1", "protocol": "responses"
        }],
        "secret_store": {"client_grants": {"test": "grant"}, "credentials": {"test-key": "key"}},
        "observation": {
            "directory": root, "run_nonce": NONCE, "terminal_receipt": root.join("receipt.json")
        },
        "readiness": {"nonce": NONCE, "path": root.join("ready.json")}
    })
}

fn available_address() -> SocketAddr {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

fn read_startup_response(stream: &mut TcpStream, response: &mut Vec<u8>) -> std::io::Result<()> {
    while !response.ends_with(b"\r\n\r\n") {
        if response.len() >= 16 * 1024 {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        let mut byte = [0];
        stream.read_exact(&mut byte)?;
        response.push(byte[0]);
    }
    let head = std::str::from_utf8(response).map_err(|_| std::io::ErrorKind::InvalidData)?;
    let length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .filter(|length| *length <= 64 * 1024)
        .ok_or(std::io::ErrorKind::InvalidData)?;
    let expected = response.len() + length;
    stream.take(length as u64).read_to_end(response)?;
    if response.len() != expected {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

#[test]
fn startup_receipt_does_not_depend_on_peer_eof() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (release, wait) = std::sync::mpsc::channel();
    let peer = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 2\r\n\r\n{}")
            .unwrap();
        wait.recv_timeout(Duration::from_secs(2)).unwrap();
    });
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    let mut response = Vec::new();
    read_startup_response(&mut stream, &mut response).unwrap();
    assert!(response.ends_with(b"\r\n\r\n{}"));
    release.send(()).unwrap();
    peer.join().unwrap();
}

fn failure(root: &TestRoot, address: SocketAddr, args: &[&str]) -> Output {
    let mut process = Process::spawn(root, address, args);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if process.0.try_wait().unwrap().is_some() {
            let mut stderr = Vec::new();
            process
                .0
                .stderr
                .take()
                .unwrap()
                .read_to_end(&mut stderr)
                .unwrap();
            let status = process.0.wait().unwrap();
            assert!(
                !status.success(),
                "invalid configuration started successfully"
            );
            return Output {
                status,
                stdout: Vec::new(),
                stderr,
            };
        }
        assert!(
            Instant::now() < deadline,
            "invalid configuration kept running"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

struct Process(Child);

impl Process {
    fn spawn(root: &TestRoot, address: SocketAddr, args: &[&str]) -> Self {
        Self(
            Command::new(env!("CARGO_BIN_EXE_hirouted"))
                .args(["--listen", &address.to_string()])
                .args(args)
                .current_dir(root.path())
                .env_remove("HIROUTE_LAUNCHER_EXECUTABLE_SHA256")
                .env("HIROUTE_REPLAY_ROOT", root.path().join("replay"))
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        )
    }

    fn wait_response(&mut self, address: SocketAddr, path: &str, headers: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                let mut stderr = String::new();
                self.0
                    .stderr
                    .take()
                    .unwrap()
                    .read_to_string(&mut stderr)
                    .unwrap();
                panic!("gateway exited before listening ({status}): {stderr}");
            }
            if let Ok(mut stream) = TcpStream::connect_timeout(&address, Duration::from_millis(100))
            {
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                write!(
                    stream,
                    "GET {path} HTTP/1.1\r\nHost: localhost\r\n{headers}Connection: close\r\n\r\n"
                )
                .unwrap();
                let mut response = Vec::new();
                match read_startup_response(&mut stream, &mut response) {
                    Ok(()) => return String::from_utf8(response).unwrap(),
                    Err(error)
                        if error.kind() == std::io::ErrorKind::ConnectionReset
                            && response.is_empty()
                            && self.0.try_wait().unwrap().is_none()
                            && Instant::now() < deadline =>
                    {
                        // A bound startup socket is not yet an HTTP readiness receipt.
                        eprintln!("retrying empty startup reset from live Gateway at {address}");
                    }
                    Err(error) => {
                        panic!("Gateway startup response failed: {error}; partial={response:?}")
                    }
                }
            }
            assert!(Instant::now() < deadline, "gateway did not start listening");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct TestRoot(PathBuf);

impl TestRoot {
    fn new() -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "hiroute-source-test-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn entries(&self) -> usize {
        fs::read_dir(self.path()).unwrap().count()
    }
}

impl Drop for TestRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.path());
    }
}
