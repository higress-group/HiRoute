//! The Gateway keeps accepting requests while the controlled peer refuses only usage RPCs.
use super::*;

fn scrape(address: SocketAddr) -> String {
    let mut socket = TcpStream::connect_timeout(&address, Duration::from_secs(1)).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    socket
        .write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    let response = read_model_response(&mut socket);
    assert!(response.starts_with("HTTP/1.1 200"));
    response.split_once("\r\n\r\n").unwrap().1.to_owned()
}

fn sample(text: &str, metric: &str) -> Option<f64> {
    text.lines().find_map(|line| {
        let (key, value) = line.split_once(' ')?;
        (key == metric).then(|| value.parse().unwrap())
    })
}

fn request(address: SocketAddr) {
    let body = r#"{"model":"enterprise-smoke","input":[{"role":"user","content":"private-metrics-prompt"}]}"#;
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(2)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(stream, "POST /v1/responses HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer enterprise-client-v1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).unwrap();
    assert!(
        reply.starts_with("HTTP/1.1 200") && reply.contains("controlled-answer"),
        "{reply}"
    );
}

fn upstream(listener: TcpListener) {
    for _ in 0..2 {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let req = read_model_response(&mut stream);
        assert!(req.starts_with("POST /v1/responses ") && req.contains("private-metrics-prompt"));
        let body = r#"{"id":"resp_controlled","object":"response","status":"completed","model":"primary-v1","output":[{"type":"message","id":"msg_controlled","role":"assistant","status":"completed","content":[{"type":"output_text","text":"controlled-answer","annotations":[]}]}],"usage":{"input_tokens":7,"output_tokens":3,"total_tokens":10}}"#;
        write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn direct_usage_retries_over_tls_and_flushes_on_sigterm() {
    let _port = metrics_port::reserve();
    let root = EvidenceRoot::new();
    let dir = root.path();
    let authority = Authority::new();
    rotate_ca(dir, authority.certificate.pem().as_bytes());
    fs::write(dir.join("token"), "metrics-token\n").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let config = fixture::loopback_response(now, listener.local_addr().unwrap());
    atomic_write(dir, "response.pb", &encode_sync_response(&config));
    let provider = std::thread::spawn(move || upstream(listener));
    let peer = available_address();
    stage(dir, "reject");
    let _peer = start_peer(dir, peer, &authority.leaf("localhost"));
    let address = available_address();
    let metrics = SocketAddr::new(address.ip(), 9317);
    let mut gateway = start_gateway(dir, peer, address, "main", "client-ca.pem");
    wait_for(|| {
        gateway.ensure_running();
        records(dir, "reject", "main")
            .iter()
            .any(|r| r["confirmed"] == 1)
    });
    assert_ready(address, true);
    fs::write(dir.join("reject-next-usage"), b"").unwrap();
    request(address);
    wait_for(|| sample(&scrape(metrics), "hiroute_usage_rejected_total") == Some(1.0));

    fs::write(dir.join("refuse-usage"), b"").unwrap();
    stage(dir, "outage");
    request(address);
    provider.join().unwrap();
    wait_for(|| {
        let reports = usage_records(dir, "outage");
        reports.len() >= 2 && sample(&scrape(metrics), "hiroute_usage_retries_total") > Some(0.0)
    });
    let reports = usage_records(dir, "outage");
    assert_eq!(reports[0]["batch_id"], reports[1]["batch_id"]);
    assert_eq!(reports[0]["records"], reports[1]["records"]);
    assert_eq!(reports[0]["accepted"], true);
    assert!(sample(&scrape(metrics), "hiroute_usage_queue_bytes") > Some(0.0));
    assert_ready(address, true);

    stage(dir, "drain");
    fs::remove_file(dir.join("refuse-usage")).unwrap();
    let pid = rustix::process::Pid::from_raw(gateway.0.id().try_into().unwrap()).unwrap();
    rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();
    wait_for(|| gateway.0.try_wait().unwrap().is_some());
    assert!(gateway.0.wait().unwrap().success());
    let stderr = fs::read_to_string(dir.join("gateway-main.stderr")).unwrap();
    assert!(stderr.contains("direct_usage=flushed"), "{stderr}");
    assert!(usage_records(dir, "drain").iter().any(|report| {
        report["batch_id"] == reports[0]["batch_id"] && report["records"] == reports[0]["records"]
    }));
    assert!(!dir.join("gateway-main/registration.json").exists());
}
