//! Cross-instance source attribution through production HTTP listeners and real Redis.
use super::*;
use crate::server::core_runtime::profiles::{
    CandidateProtocolProfile, Fidelity, NativeProviderStateEmission,
};
use crate::server::publication::GatewayPublicationSnapshotV3;
use crate::server::remote::bundle::{BundleClock, BundleInstaller, SystemBundleClock};
use crate::server::test_control::{E2E_DIAL_CONFIG_ENV, TestTlsListener, write_dial_config};
use hiroute_control_protocol::v1::sync_config_response::Configuration;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires an exclusive TLS Redis fixture, E2E dial-map and observation marker paths"]
async fn two_gateway_http_instances_share_reasoning_sources() {
    let _exclusive = EXCLUSIVE.lock().await;
    let fixture = Fixture::load();
    fixture.control("start").await;
    let primary = Provider::start("t08-primary.invalid", true);
    let fallback = Provider::start("t08-fallback.invalid", false);
    let dial_path = std::path::PathBuf::from(
        std::env::var_os(E2E_DIAL_CONFIG_ENV).expect("explicit isolated E2E dial-map path"),
    );
    let dial_root = dial_path.parent().unwrap();
    std::fs::create_dir_all(dial_root).unwrap();
    assert_eq!(
        write_dial_config(dial_root, &[&primary.listener, &fallback.listener]).unwrap(),
        dial_path
    );
    let mut response = crate::server::remote::bundle::fixture::full_response(
        1,
        SystemBundleClock.sample().unix_ms,
        120_000,
        None,
    );
    let Some(Configuration::FullBundle(manifest)) = response.configuration.as_mut() else {
        unreachable!()
    };
    let component = manifest.publication.as_mut().unwrap();
    let mut publication: GatewayPublicationSnapshotV3 =
        serde_json::from_slice(&component.payload).unwrap();
    for candidate in &mut publication.aliases[0].candidates {
        for profile in &mut candidate.protocol_profiles {
            let mut native: CandidateProtocolProfile =
                serde_json::from_value(serde_json::to_value(&*profile).unwrap()).unwrap();
            native.capability.native_provider_state = NativeProviderStateEmission::Native;
            native.capability.request.provider_state = Fidelity::Exact;
            native.capability.response.provider_state = Fidelity::Exact;
            *profile = serde_json::from_value(serde_json::to_value(native).unwrap()).unwrap();
        }
        candidate.protocol_profile_digest =
            hiroute_domain::CanonicalDigest::of(&candidate.protocol_profiles).unwrap();
    }
    publication.payload_digest = publication.canonical_digest().unwrap();
    publication.validate().unwrap();
    component.payload = serde_json::to_vec(&publication).unwrap();
    component.sha256 = Sha256::digest(&component.payload).to_vec();
    crate::server::remote::bundle::fixture::seal(manifest);
    response.target_version = manifest.version.clone();
    let mut first = launch(&fixture, &response).await;
    let mut second = launch(&fixture, &response).await;
    assert_ne!(first.listen_address(), second.listen_address());
    let session = format!(
        "t27-http-{}-{}",
        std::process::id(),
        SystemBundleClock.sample().unix_ms
    );
    let pause = crate::server::test_control::observation_marker("reasoning-delivery.pause")
        .expect("explicit isolated observation marker directory");
    let waiting =
        crate::server::test_control::observation_marker("reasoning-delivery.waiting").unwrap();
    let paused =
        crate::server::test_control::observation_marker("reasoning-delivery.paused").unwrap();
    std::fs::create_dir_all(pause.parent().unwrap()).unwrap();
    let _ = std::fs::remove_file(&paused);
    let _ = std::fs::remove_file(&waiting);
    std::fs::write(&pause, b"").unwrap();
    let mut input = vec![json!({"role":"user","content":"seed"})];
    let (output, first_connection) = post_entity(&first, &session, "a", &input).await;
    let encrypted = output[0].clone();
    assert_eq!(encrypted["id"], "rs_primary");
    let deadline = Instant::now() + Duration::from_secs(1);
    while !paused.exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    if !paused.exists() {
        std::fs::remove_file(&pause).unwrap();
        panic!("first instance reached terminal write and awaits promotion");
    }
    input.extend(output);
    input.push(json!({"role":"user","content":"switch"}));
    let (output, ()) = tokio::join!(post(&second, &session, "b", &input), async {
        let deadline = Instant::now() + Duration::from_secs(1);
        while !waiting.exists() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let did_wait = waiting.exists();
        let did_route_early = !fallback.requests.lock().unwrap().is_empty()
            || primary.requests.lock().unwrap().len() != 1;
        std::fs::remove_file(&pause).unwrap();
        assert!(
            did_wait,
            "cold second instance waits for the exact prepared fingerprint"
        );
        assert!(
            !did_route_early,
            "source projection waits before either upstream receives the successor"
        );
    });
    drop(first_connection);
    assert_eq!(output[0]["id"], "rs_fallback");
    let foreign = fallback.requests.lock().unwrap()[0]["input"].clone();
    assert!(
        foreign
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["id"] != "rs_primary")
    );
    assert_eq!(foreign[0], input[0]);
    assert_eq!(
        foreign.as_array().unwrap().last().unwrap(),
        input.last().unwrap()
    );
    input.extend(output);
    input.push(json!({"role":"user","content":"return"}));
    post(&first, &session, "c", &input).await;
    let requests = primary.requests.lock().unwrap().clone();
    let returned = &requests.last().unwrap()["input"];
    assert_eq!(
        returned
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["id"] == "rs_primary"),
        Some(&encrypted),
        "same-source encrypted state survives the two-instance round trip"
    );
    let summary = returned
        .as_array()
        .unwrap()
        .iter()
        .find(|item| {
            item["type"] == "reasoning" && item["summary"][0]["text"] == "fallback summary"
        })
        .expect("portable fallback summary survives");
    assert!(
        summary.get("id").is_none(),
        "foreign reference identity is removed"
    );
    let primary_trace = request_trace(&requests, "primary");
    let fallback_trace = request_trace(&fallback.requests.lock().unwrap(), "fallback");
    let receipt = json!({
        "scenario":"two_gateway_http_instances_share_reasoning_sources",
        "instance_model":"two independent managed Gateway runtimes in one test process",
        "gateways":[first.listen_address().to_string(), second.listen_address().to_string()],
        "response_identity_sha256":[digest(b"rs_primary"), digest(b"rs_fallback")],
        "primary_requests":primary_trace,
        "fallback_requests":fallback_trace,
        "assertions":["cold second instance waited for EOS-before-confirm promotion", "no successor upstream attempt before promotion", "foreign ciphertext omitted on second instance", "same-source ciphertext preserved", "foreign reference removed with summary preserved"],
        "business_result":"passed"
    });
    std::fs::write(
        dial_root.join("reasoning-http-receipt.json"),
        serde_json::to_vec_pretty(&receipt).unwrap(),
    )
    .unwrap();
    first.shutdown();
    second.shutdown();
    first.join(Duration::from_secs(10)).unwrap();
    second.join(Duration::from_secs(10)).unwrap();
}

fn request_trace(requests: &[Value], route: &str) -> Vec<Value> {
    requests
        .iter()
        .enumerate()
        .map(|(ordinal, request)| {
            json!({
                "ordinal": ordinal,
                "route": route,
                "payload_sha256": digest(&serde_json::to_vec(request).unwrap()),
            })
        })
        .collect()
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

async fn launch(
    fixture: &Fixture,
    response: &hiroute_control_protocol::v1::SyncConfigResponse,
) -> crate::server::ManagedGatewayHandle {
    let installer = Arc::new(
        BundleInstaller::new(
            hiroute_domain::WorkspaceId::default(),
            Arc::new(SystemBundleClock),
            hiroute_domain::NativeProxyEnvironmentV1::from_variables("t27-http".into(), []),
        )
        .unwrap(),
    );
    installer.apply_verified_response(response).unwrap();
    let mut ports = installer.production_ports();
    ports.shared_redis = Some(SharedRedis::new(fixture.config("gateway")).unwrap());
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = probe.local_addr().unwrap();
    drop(probe);
    crate::server::GatewayLauncher::from_control_plane_and_observation(
        address,
        "https://controlled-management.invalid".parse().unwrap(),
        crate::server::GatewayLaunchIdentity::default(),
        |_| Ok(ports),
        Some(Arc::new(
            crate::server::core_runtime::observation::GatewayObservation::disabled(),
        )),
    )
    .unwrap()
    .start_managed()
    .unwrap()
}

async fn post(
    gateway: &crate::server::ManagedGatewayHandle,
    session: &str,
    turn: &str,
    input: &[Value],
) -> Vec<Value> {
    post_entity(gateway, session, turn, input).await.0
}

async fn post_entity(
    gateway: &crate::server::ManagedGatewayHandle,
    session: &str,
    turn: &str,
    input: &[Value],
) -> (Vec<Value>, tokio::net::TcpStream) {
    use tokio::io::AsyncWriteExt;
    let payload = serde_json::to_vec(
        &json!({"model":"enterprise-smoke", "stream":false, "store":false, "input":input}),
    )
    .unwrap();
    let metadata = json!({"session_id":session,"thread_id":session,"turn_id":turn,"window_id":"main","request_kind":"turn"});
    let header = format!(
        "POST /v1/responses HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer enterprise-client-v1\r\nContent-Type: application/json\r\nUser-Agent: codex_exec/0.147.0 (test-os; test-arch)\r\nthread-id: {session}\r\nsession-id: {session}\r\nx-codex-turn-metadata: {metadata}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    let mut stream = tokio::net::TcpStream::connect(gateway.listen_address())
        .await
        .unwrap();
    stream.write_all(header.as_bytes()).await.unwrap();
    stream.write_all(&payload).await.unwrap();
    let body = tokio::time::timeout(Duration::from_secs(20), read_entity(&mut stream))
        .await
        .unwrap();
    let output = serde_json::from_slice::<Value>(&body).unwrap()["output"]
        .as_array()
        .unwrap()
        .clone();
    (output, stream)
}

async fn read_entity(stream: &mut tokio::net::TcpStream) -> Vec<u8> {
    use tokio::io::AsyncReadExt;
    let mut bytes = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        let count = stream.read(&mut buffer).await.unwrap();
        assert!(count > 0, "complete HTTP entity before transport close");
        bytes.extend_from_slice(&buffer[..count]);
        let Some(split) = bytes.windows(4).position(|part| part == b"\r\n\r\n") else {
            continue;
        };
        let headers = std::str::from_utf8(&bytes[..split]).unwrap();
        assert!(headers.starts_with("HTTP/1.1 200"), "{headers}");
        let body = &bytes[split + 4..];
        if headers
            .to_ascii_lowercase()
            .contains("transfer-encoding: chunked")
        {
            if let Some(body) = unchunk(body) {
                return body;
            }
        } else {
            let length: usize = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().unwrap())
                })
                .expect("explicit terminal framing");
            if body.len() >= length {
                return body[..length].to_vec();
            }
        }
    }
}

fn unchunk(mut bytes: &[u8]) -> Option<Vec<u8>> {
    let mut output = Vec::new();
    loop {
        let end = bytes.windows(2).position(|part| part == b"\r\n")?;
        let length = usize::from_str_radix(
            std::str::from_utf8(&bytes[..end])
                .unwrap()
                .split(';')
                .next()
                .unwrap(),
            16,
        )
        .unwrap();
        bytes = &bytes[end + 2..];
        if length == 0 {
            return bytes.starts_with(b"\r\n").then_some(output);
        }
        if bytes.len() < length + 2 {
            return None;
        }
        output.extend_from_slice(&bytes[..length]);
        assert_eq!(&bytes[length..length + 2], b"\r\n");
        bytes = &bytes[length + 2..];
    }
}

struct Provider {
    listener: TestTlsListener,
    requests: Arc<std::sync::Mutex<Vec<Value>>>,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Provider {
    fn start(authority: &str, primary: bool) -> Self {
        let listener = TestTlsListener::bind(authority).unwrap();
        listener.set_nonblocking(true).unwrap();
        let acceptor = listener.try_clone().unwrap();
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = Arc::clone(&requests);
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let worker = std::thread::spawn(move || {
            while !stopping.load(Ordering::Acquire) {
                let (mut connection, _) = match acceptor.accept() {
                    Ok(connection) => connection,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(error) => panic!("provider accept: {error}"),
                };
                connection.set_nonblocking(false).unwrap();
                connection
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let request = read_request(&mut connection);
                let action = request["input"].as_array().unwrap().last().unwrap()["content"]
                    .as_str()
                    .unwrap_or("");
                let (status, body) = if primary && action == "switch" {
                    (
                        503,
                        json!({"error":{"type":"overloaded_error","message":"synthetic source switch"}}),
                    )
                } else {
                    let output = if primary && action == "seed" {
                        json!([{"type":"reasoning","id":"rs_primary","status":"completed","summary":[],"encrypted_content":"synthetic-primary-ciphertext"}])
                    } else if primary {
                        json!([{"type":"message","id":"msg_final","role":"assistant","status":"completed","content":[{"type":"output_text","text":"done","annotations":[]}]}])
                    } else {
                        json!([{"type":"reasoning","id":"rs_fallback","status":"completed","summary":[{"type":"summary_text","text":"fallback summary"}],"encrypted_content":null}])
                    };
                    (
                        200,
                        json!({"id":"synthetic-response","model":"native","status":"completed","output":output,"usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}}),
                    )
                };
                captured.lock().unwrap().push(request);
                let body = serde_json::to_vec(&body).unwrap();
                write!(connection, "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
                connection.write_all(&body).unwrap();
                connection.finish().unwrap();
            }
        });
        Self {
            listener,
            requests,
            stop,
            worker: Some(worker),
        }
    }
}

impl Drop for Provider {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker.join().unwrap();
        }
    }
}

fn read_request(stream: &mut impl Read) -> Value {
    let mut bytes = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        let count = stream.read(&mut buffer).unwrap();
        assert!(count > 0, "complete provider request");
        bytes.extend_from_slice(&buffer[..count]);
        if let Some(split) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
            let headers = std::str::from_utf8(&bytes[..split]).unwrap();
            let length: usize = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().unwrap())
                })
                .unwrap();
            if bytes.len() >= split + 4 + length {
                return serde_json::from_slice(&bytes[split + 4..split + 4 + length]).unwrap();
            }
        }
    }
}
