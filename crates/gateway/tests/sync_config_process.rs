//! Controlled two-process transport acceptance. The management peer uses the
//! shared generated protocol. Final acceptance runs against the integrated T07/T09 management process.
#![cfg(feature = "e2e-test-control")]

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hiroute_control_protocol::bundles::encode_sync_response;
use hiroute_control_protocol::v1::sync_config_response;
use hiroute_gateway::server::remote::bundle::fixture;
use rcgen::{BasicConstraints, Certificate, CertificateParams, IsCa, KeyPair};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

#[cfg(unix)]
#[path = "sync_config_process/drain.rs"]
mod drain;
#[path = "sync_config_process/metrics.rs"]
mod metrics;
#[path = "sync_config_process/peer.rs"]
mod peer;

#[test]
fn sync_config_real_gateway_tls_rotation() {
    let root = EvidenceRoot::new();
    let ca_a = Authority::new();
    let ca_b = Authority::new();
    let leaf_a = ca_a.leaf("localhost");
    let leaf_a2 = ca_a.leaf("localhost");
    let leaf_b = ca_b.leaf("localhost");
    let wrong_name = ca_b.leaf("another-service.invalid");
    rotate_ca(root.path(), ca_a.certificate.pem().as_bytes());
    fs::write(root.path().join("old-only.pem"), ca_a.certificate.pem()).unwrap();
    fs::write(root.path().join("new-only.pem"), ca_b.certificate.pem()).unwrap();
    fs::write(root.path().join("token"), "projected-token-one\n").unwrap();
    fs::write(
        root.path().join("accepted-token"),
        "Bearer projected-token-one",
    )
    .unwrap();
    response(root.path(), 1, false);
    let address = available_address();
    stage(root.path(), "initial");
    let mut peer = start_peer(root.path(), address, &leaf_a);
    let gateway_address = available_address();
    let mut gateway = start_gateway(
        root.path(),
        address,
        gateway_address,
        "main",
        "client-ca.pem",
    );
    wait_for(|| {
        records(root.path(), "initial", "main")
            .iter()
            .filter(|r| r["confirmed"] == 1 && r["accepted"] == true)
            .count()
            >= 2
    });
    let initial = records(root.path(), "initial", "main");
    assert!(initial[0]["confirmed"].is_null());
    assert_eq!(initial[0]["pod_name"], "gateway-main");
    assert!(!initial[0]["peer"].is_null());
    assert!(initial.windows(2).any(|r| r[0]["peer"] == r[1]["peer"]));
    assert_ready(gateway_address, true);
    assert_usage_report(root.path(), gateway_address, "initial", &initial[0]);

    for (label, watermark) in [("deletion", 1), ("cursor-reset", 10)] {
        stage(root.path(), label);
        wait_for(|| {
            records(root.path(), label, "main").iter().any(|r| {
                r["confirmed"] == 1 && r["received"] == watermark && r["cleared"] == watermark
            })
        });
    }
    stage(root.path(), "token-rotation");
    atomic_write(root.path(), "accepted-token", b"Bearer projected-token-two");
    atomic_write(root.path(), "token", b"projected-token-two\n");
    wait_for(|| {
        records(root.path(), "token-rotation", "main")
            .iter()
            .any(|r| {
                r["accepted"] == true
                    && r["token_sha256"] != initial[0]["token_sha256"]
                    && r["peer"] == initial.last().unwrap()["peer"]
            })
    });

    let rotated_sync = records(root.path(), "token-rotation", "main")
        .into_iter()
        .find(|record| {
            record["accepted"] == true && record["token_sha256"] != initial[0]["token_sha256"]
        })
        .unwrap();
    assert_usage_report(
        root.path(),
        gateway_address,
        "token-rotation",
        &rotated_sync,
    );

    stage(root.path(), "damaged-bundle");
    response(root.path(), 2, true);
    wait_for(|| {
        records(root.path(), "damaged-bundle", "main")
            .iter()
            .any(|r| r["confirmed"] == 1 && r["rejected"] == 2)
    });
    assert!(
        records(root.path(), "damaged-bundle", "main")
            .iter()
            .all(|r| r["confirmed"] != 2)
    );
    stage(root.path(), "applied-v2");
    response(root.path(), 2, false);
    wait_for(|| {
        records(root.path(), "applied-v2", "main")
            .iter()
            .any(|r| r["confirmed"] == 2)
    });

    stage(root.path(), "dual-trust");
    let previous_peer = latest_peer(root.path(), "main");
    rotate_ca(
        root.path(),
        format!("{}{}", ca_a.certificate.pem(), ca_b.certificate.pem()).as_bytes(),
    );
    wait_for(|| {
        records(root.path(), "dual-trust", "main")
            .iter()
            .any(|r| r["peer"] != previous_peer && r["accepted"] == true)
    });
    wait_for_certificate(root.path(), "dual-trust", &leaf_a.0);
    drop(peer);
    stage(root.path(), "renewed-leaf");
    peer = start_peer(root.path(), address, &leaf_a2);
    wait_for_certificate(root.path(), "renewed-leaf", &leaf_a2.0);
    drop(peer);
    stage(root.path(), "new-root-leaf");
    peer = start_peer(root.path(), address, &leaf_b);
    wait_for_certificate(root.path(), "new-root-leaf", &leaf_b.0);

    stage(root.path(), "stale-client-refused");
    let stale_peer_address = available_address();
    let stale_peer = start_peer(root.path(), stale_peer_address, &leaf_b);
    let stale_address = available_address();
    let mut stale = start_gateway(
        root.path(),
        stale_peer_address,
        stale_address,
        "stale",
        "old-only.pem",
    );
    wait_http(stale_address);
    wait_for_rejection(root.path(), "stale-client-refused", stale_peer_address);
    assert_ready(stale_address, false);
    assert!(
        all_records(root.path())
            .iter()
            .all(|r| r["pod_uid"] != "stale")
    );
    stale.ensure_running();
    drop(stale);
    drop(stale_peer);

    stage(root.path(), "removed-old-root");
    let previous_peer = latest_peer(root.path(), "main");
    rotate_ca(root.path(), ca_b.certificate.pem().as_bytes());
    wait_for(|| {
        records(root.path(), "removed-old-root", "main")
            .iter()
            .any(|r| r["peer"] != previous_peer && r["accepted"] == true)
    });
    wait_for_certificate(root.path(), "removed-old-root", &leaf_b.0);

    drop(peer);
    stage(root.path(), "wrong-service-name");
    peer = start_peer(root.path(), address, &wrong_name);
    let bad_name_peer_address = available_address();
    let bad_name_peer = start_peer(root.path(), bad_name_peer_address, &wrong_name);
    let bad_name_address = available_address();
    let mut bad_name = start_gateway(
        root.path(),
        bad_name_peer_address,
        bad_name_address,
        "bad-name",
        "new-only.pem",
    );
    wait_http(bad_name_address);
    wait_for_rejection(root.path(), "wrong-service-name", bad_name_peer_address);
    wait_for_rejection(root.path(), "wrong-service-name", address);
    assert_ready(bad_name_address, false);
    assert!(records(root.path(), "wrong-service-name", "main").is_empty());
    bad_name.ensure_running();
    drop(bad_name);
    drop(bad_name_peer);

    drop(peer);
    stage(root.path(), "removed-root-refused");
    peer = start_peer(root.path(), address, &leaf_a);
    let removed_peer_address = available_address();
    let removed_peer = start_peer(root.path(), removed_peer_address, &leaf_a);
    let removed_address = available_address();
    let mut removed = start_gateway(
        root.path(),
        removed_peer_address,
        removed_address,
        "removed-root",
        "new-only.pem",
    );
    wait_http(removed_address);
    wait_for_rejection(root.path(), "removed-root-refused", removed_peer_address);
    wait_for_rejection(root.path(), "removed-root-refused", address);
    assert_ready(removed_address, false);
    assert!(records(root.path(), "removed-root-refused", "main").is_empty());
    removed.ensure_running();
    drop(removed);
    drop(removed_peer);

    drop(peer);
    stage(root.path(), "recovered-new-root");
    let _peer = start_peer(root.path(), address, &leaf_b);
    wait_for_certificate(root.path(), "recovered-new-root", &leaf_b.0);
    gateway.ensure_running();
    assert_ready(gateway_address, true);
    fs::write(root.path().join("summary.json"), serde_json::to_vec_pretty(&json!({
        "status": "passed", "management": "controlled shared-wire peer",
        "gateway": gateway_executable(),
        "scenarios": ["production-wal-report", "report-sync-shared-connection", "report-token-rotation", "report-ack-reclamation", "connection-reuse", "deletion-ack", "cursor-reset-ack", "per-call-token-rotation", "applied-version-report", "damaged-manifest-rejection", "dual-trust-new-handshake", "renewed-leaf-new-handshake", "new-root-new-handshake", "old-root-only-client-refused", "removed-old-root-new-handshake", "service-name-mismatch-refused", "removed-root-certificate-refused", "recovery"],
        "pending": "T09 management/PG cross-branch acceptance"
    })).unwrap()).unwrap();
    println!("SyncConfig process evidence {}", root.evidence.display());
}

struct Authority {
    certificate: Certificate,
    key: KeyPair,
}
impl Authority {
    fn new() -> Self {
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let key = KeyPair::generate().unwrap();
        Self {
            certificate: params.self_signed(&key).unwrap(),
            key,
        }
    }
    fn leaf(&self, name: &str) -> (String, String) {
        let key = KeyPair::generate().unwrap();
        let params = CertificateParams::new(vec![name.into()]).unwrap();
        (
            params
                .signed_by(&key, &self.certificate, &self.key)
                .unwrap()
                .pem(),
            key.serialize_pem(),
        )
    }
}

fn start_peer(root: &Path, address: SocketAddr, leaf: &(String, String)) -> Process {
    let _ = fs::remove_file(root.join("peer.ready"));
    fs::write(root.join("server.crt"), &leaf.0).unwrap();
    fs::write(root.join("server.key"), &leaf.1).unwrap();
    let mut process = Process(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "peer::sync_config_peer_process",
                "--nocapture",
            ])
            .env("HIROUTE_SYNC_PEER_ROOT", root)
            .env("HIROUTE_SYNC_PEER_ADDRESS", address.to_string())
            .stdout(Stdio::from(
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(root.join("peer.log"))
                    .unwrap(),
            ))
            .stderr(Stdio::from(
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(root.join("peer.log"))
                    .unwrap(),
            ))
            .spawn()
            .unwrap(),
    );
    wait_for(|| {
        process.ensure_running();
        root.join("peer.ready").exists()
    });
    process
}

fn gateway_executable() -> PathBuf {
    std::env::var_os("HIROUTE_SYNC_GATEWAY_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_hirouted")))
}

fn start_gateway(
    root: &Path,
    peer: SocketAddr,
    listen: SocketAddr,
    uid: &str,
    ca: &str,
) -> Process {
    start_gateway_with_metrics(root, peer, listen, uid, ca, None)
}

fn start_gateway_with_metrics(
    root: &Path,
    peer: SocketAddr,
    listen: SocketAddr,
    uid: &str,
    ca: &str,
    metrics: Option<SocketAddr>,
) -> Process {
    let state = root.join(format!("gateway-{uid}"));
    fs::create_dir_all(&state).unwrap();
    let state = state.canonicalize().unwrap();
    let wal = state.join("wal");
    Process(
        Command::new(gateway_executable())
            .args([
                "--listen",
                &listen.to_string(),
                "--control-plane",
                &format!("https://localhost:{}", peer.port()),
                "--control-plane-ca-file",
                root.join(ca).to_str().unwrap(),
                "--control-plane-token-file",
                root.join("token").to_str().unwrap(),
                "--pod-name",
                &format!("gateway-{uid}"),
                "--pod-uid",
                uid,
                "--pod-namespace",
                "acceptance",
                "--service-account",
                "gateway",
                "--sync-interval-ms",
                "100",
                "--wal-directory",
                wal.to_str().unwrap(),
            ])
            .args(metrics.map(|addr| format!("--wal-metrics-listen={addr}")))
            .env("HIROUTE_REPLAY_ROOT", state.join("replay"))
            .current_dir(state)
            .env_remove("HIROUTE_LAUNCHER_EXECUTABLE_SHA256")
            .stdout(Stdio::from(
                File::create(root.join(format!("gateway-{uid}.stdout"))).unwrap(),
            ))
            .stderr(Stdio::from(
                File::create(root.join(format!("gateway-{uid}.stderr"))).unwrap(),
            ))
            .spawn()
            .unwrap(),
    )
}

fn response(root: &Path, revision: u64, damaged: bool) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    // A refused local proxy yields production failed-attempt accounting without
    // depending on an external DNS resolver or supplier service.
    let proxy = format!("http://{}", available_address());
    let mut response = fixture::full_response(revision, now, 120_000, Some(&proxy));
    if damaged {
        let Some(sync_config_response::Configuration::FullBundle(bundle)) =
            response.configuration.as_mut()
        else {
            unreachable!()
        };
        bundle.publication.as_mut().unwrap().payload.push(b' ');
    }
    atomic_write(root, "response.pb", &encode_sync_response(&response));
}
fn stage(root: &Path, value: &str) {
    atomic_write(root, "stage", value.as_bytes());
}
fn atomic_write(root: &Path, name: &str, bytes: &[u8]) {
    let temporary = root.join(format!("{name}.next"));
    fs::write(&temporary, bytes).unwrap();
    fs::rename(temporary, root.join(name)).unwrap();
}
#[cfg(unix)]
fn rotate_ca(root: &Path, bytes: &[u8]) {
    // Match a projected Kubernetes directory, including atomic ..data swaps.
    let volume = root.join("ca-volume");
    fs::create_dir_all(&volume).unwrap();
    let generation = format!(
        "generation-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    fs::create_dir(volume.join(&generation)).unwrap();
    fs::write(volume.join(&generation).join("ca.pem"), bytes).unwrap();
    std::os::unix::fs::symlink(&generation, volume.join("..data.next")).unwrap();
    fs::rename(volume.join("..data.next"), volume.join("..data")).unwrap();
    if !root.join("client-ca.pem").exists() {
        std::os::unix::fs::symlink("ca-volume/..data/ca.pem", root.join("client-ca.pem")).unwrap();
    }
}
#[cfg(not(unix))]
fn rotate_ca(root: &Path, bytes: &[u8]) {
    atomic_write(root, "client-ca.pem", bytes);
}
fn all_records(root: &Path) -> Vec<Value> {
    fs::read_to_string(root.join("requests.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}
fn records(root: &Path, stage: &str, uid: &str) -> Vec<Value> {
    all_records(root)
        .into_iter()
        .filter(|record| record["stage"] == stage && record["pod_uid"] == uid)
        .collect()
}
fn all_usage_records(root: &Path) -> Vec<Value> {
    fs::read_to_string(root.join("usage.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|record| record["pod_uid"] == "main")
        .collect()
}

fn usage_records(root: &Path, stage: &str) -> Vec<Value> {
    all_usage_records(root)
        .into_iter()
        .filter(|record| record["stage"] == stage)
        .collect()
}

fn assert_usage_report(root: &Path, address: SocketAddr, stage: &str, sync: &Value) {
    let previous_requests = all_usage_records(root)
        .into_iter()
        .flat_map(|report| report["records"].as_array().unwrap().clone())
        .map(|row| row["request_id"].as_str().unwrap().to_owned())
        .collect::<std::collections::BTreeSet<_>>();
    let body = r#"{"model":"enterprise-smoke","input":[{"role":"user","content":"transport accounting acceptance"}]}"#;
    let request = format!(
        "POST /v1/responses HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer enterprise-client-v1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len(),
    );
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(1)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let response = read_model_response(&mut stream);
    assert!(
        ["HTTP/1.1 502", "HTTP/1.1 503", "HTTP/1.1 504"]
            .iter()
            .any(|status| response.starts_with(status)),
        "expected a local upstream transport failure, got {response}",
    );
    wait_for(|| {
        usage_records(root, stage).iter().any(|report| {
            report["accepted"] == true
                && report["records"].as_array().unwrap().iter().any(|row| {
                    row["fact_kind"] == "request_finished"
                        && !previous_requests.contains(row["request_id"].as_str().unwrap())
                })
        })
    });
    for report in usage_records(root, stage) {
        assert_eq!(report["accepted"], true);
        assert_eq!(report["peer"], sync["peer"]);
        assert_eq!(report["process_epoch"], sync["process_epoch"]);
        assert_eq!(report["namespace"], sync["namespace"]);
        assert_eq!(report["service_account"], sync["service_account"]);
        assert_eq!(report["pod_uid"], sync["pod_uid"]);
        assert_eq!(report["pod_name"], sync["pod_name"]);
        assert_eq!(report["token_sha256"], sync["token_sha256"]);
        assert_eq!(report["control_epoch"], "enterprise-control-a");
        assert!(!report["batch_id"].as_str().unwrap().is_empty());
        for row in report["records"].as_array().unwrap() {
            assert_eq!(row["bundle_revision"], 1);
            assert_eq!(row["envelope_digest_valid"], true);
            assert!(!row["event_id"].as_str().unwrap().is_empty());
        }
    }
    // Only the reporter's validated receipt path removes immutable WAL segments.
    wait_for(|| {
        fs::read_dir(root.join("gateway-main/wal"))
            .unwrap()
            .all(|entry| {
                entry
                    .unwrap()
                    .path()
                    .extension()
                    .is_none_or(|extension| extension != "wal")
            })
    });
}

fn read_model_response(stream: &mut TcpStream) -> String {
    let mut response = Vec::new();
    while !response.ends_with(b"\r\n\r\n") {
        assert!(
            response.len() < 16 * 1024,
            "oversized HTTP response headers"
        );
        let mut byte = [0];
        stream.read_exact(&mut byte).unwrap();
        response.push(byte[0]);
    }
    let header = std::str::from_utf8(&response).unwrap();
    let length = header
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .expect("buffered local error has a content length");
    assert!(length <= 64 * 1024, "oversized local error response");
    let expected = response.len() + length;
    stream
        .take(length as u64)
        .read_to_end(&mut response)
        .unwrap();
    assert_eq!(response.len(), expected, "truncated local error response");
    String::from_utf8(response).unwrap()
}

fn latest_peer(root: &Path, uid: &str) -> Value {
    all_records(root)
        .iter()
        .rev()
        .find(|r| r["pod_uid"] == uid)
        .unwrap()["peer"]
        .clone()
}
fn wait_for_certificate(root: &Path, stage: &str, pem: &str) {
    let digest = format!("{:x}", Sha256::digest(pem.as_bytes()));
    wait_for(|| {
        records(root, stage, "main").iter().any(|r| {
            r["certificate_sha256"] == digest
                && r["accepted"] == true
                && r["confirmed"] == 2
                && handshake_records(root).iter().any(|h| {
                    h["peer"] == r["peer"]
                        && h["server"] == r["server"]
                        && h["certificate_sha256"] == digest
                        && h["outcome"] == "accepted"
                })
        })
    });
}
fn handshake_records(root: &Path) -> Vec<Value> {
    fs::read_to_string(root.join("handshakes.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}
fn wait_for_rejection(root: &Path, stage: &str, server: SocketAddr) {
    wait_for(|| {
        handshake_records(root).iter().any(|h| {
            h["stage"] == stage && h["outcome"] == "rejected" && h["server"] == server.to_string()
        })
    });
}
fn wait_for(mut predicate: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !predicate() {
        assert!(Instant::now() < deadline, "SyncConfig scenario timed out");
        std::thread::sleep(Duration::from_millis(30));
    }
}
fn available_address() -> SocketAddr {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}
fn wait_http(address: SocketAddr) {
    wait_for(|| http(address).is_some());
}
fn assert_ready(address: SocketAddr, ready: bool) {
    let response = http(address).unwrap();
    let expected = if ready {
        "HTTP/1.1 200"
    } else {
        "HTTP/1.1 503"
    };
    assert!(response.starts_with(expected), "{response}");
}
fn http(address: SocketAddr) -> Option<String> {
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_millis(100)).ok()?;
    stream
        .set_read_timeout(Some(Duration::from_millis(500)))
        .ok()?;
    stream
        .write_all(b"GET /_hiroute/ready HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .ok()?;
    let mut response = String::new();
    stream.read_to_string(&mut response).ok()?;
    (!response.is_empty()).then_some(response)
}
struct Process(Child);
impl Process {
    fn ensure_running(&mut self) {
        assert!(
            self.0.try_wait().unwrap().is_none(),
            "child exited, inspect preserved process logs"
        );
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
struct EvidenceRoot {
    private: PathBuf,
    evidence: PathBuf,
}
impl EvidenceRoot {
    fn new() -> Self {
        let base = std::env::var_os("HIROUTE_SYNC_EVIDENCE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        // Parallel tests in one process can observe the same wall clock tick.
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT_ROOT: AtomicUsize = AtomicUsize::new(0);
        let name = format!(
            "sync-config-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
        );
        let private = std::env::temp_dir().join(format!("{name}-private"));
        fs::create_dir(&private).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&private, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let evidence = base.join(name);
        fs::create_dir_all(&evidence).unwrap();
        eprintln!("SyncConfig process evidence {}", evidence.display());
        Self { private, evidence }
    }
    fn path(&self) -> &Path {
        &self.private
    }
}
impl Drop for EvidenceRoot {
    fn drop(&mut self) {
        // Export only sanitized receipts. Tokens, signing keys and manifests live
        // in the private disposable directory throughout the controlled test.
        for entry in fs::read_dir(&self.private).unwrap().filter_map(Result::ok) {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.ends_with(".jsonl")
                || name.ends_with(".log")
                || name.ends_with(".stderr")
                || name.ends_with(".stdout")
                || name == "summary.json"
            {
                let _ = fs::copy(entry.path(), self.evidence.join(name.as_ref()));
            }
        }
        let _ = fs::remove_dir_all(&self.private);
    }
}
