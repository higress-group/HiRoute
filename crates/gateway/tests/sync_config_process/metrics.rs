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

#[test]
fn reports_backlog_and_recovery_on_a_separate_listener() {
    let root = EvidenceRoot::new();
    let dir = root.path();
    let authority = Authority::new();
    rotate_ca(dir, authority.certificate.pem().as_bytes());
    fs::write(dir.join("token"), "metrics-token\n").unwrap();
    fs::write(dir.join("accepted-token"), "Bearer metrics-token").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let config = fixture::loopback_response(now, listener.local_addr().unwrap());
    atomic_write(dir, "response.pb", &encode_sync_response(&config));
    let provider = std::thread::spawn(move || upstream(listener));
    stage(dir, "online");
    let peer = available_address();
    let _peer = start_peer(dir, peer, &authority.leaf("localhost"));
    let address = available_address();
    let metrics = available_address();
    let mut gateway =
        start_gateway_with_metrics(dir, peer, address, "main", "client-ca.pem", Some(metrics));
    wait_for(|| {
        gateway.ensure_running();
        records(dir, "online", "main")
            .iter()
            .any(|r| r["confirmed"] == 1)
    });
    assert_ready(address, true);
    request(address);
    let empty = |text: &str| {
        sample(text, "hiroute_wal_pending_records") == Some(0.0)
            && sample(text, "hiroute_wal_pending_bytes") == Some(0.0)
            && sample(text, "hiroute_wal_pending_segments") == Some(0.0)
            && sample(text, "hiroute_wal_oldest_pending_seconds") == Some(0.0)
    };
    let finished = |label| {
        usage_records(dir, label).iter().any(|batch| {
            batch["records"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["fact_kind"] == "request_finished")
        })
    };
    wait_for(|| finished("online") && empty(&scrape(metrics)));
    let initial = scrape(metrics);
    assert!(sample(&initial, "hiroute_wal_last_ack_timestamp_seconds") > Some(0.0));
    let failures = r#"hiroute_wal_report_failures_total{reason="unavailable"}"#;
    assert_eq!(sample(&initial, failures), Some(0.0));
    eprintln!("online\n{initial}");
    fs::write(dir.join("refuse-usage"), b"").unwrap();
    stage(dir, "blocked");
    request(address);
    provider.join().unwrap();
    wait_for(|| {
        let text = scrape(metrics);
        sample(&text, failures) > Some(0.0)
            && sample(&text, "hiroute_wal_oldest_pending_seconds") > Some(0.25)
    });
    let backlog = scrape(metrics);
    assert_ready(address, true);
    for key in [
        "hiroute_wal_pending_records",
        "hiroute_wal_pending_segments",
        "hiroute_wal_pending_bytes",
    ] {
        assert!(sample(&backlog, key) > Some(0.0), "{backlog}");
    }
    assert_eq!(
        sample(&initial, "hiroute_wal_last_ack_timestamp_seconds"),
        sample(&backlog, "hiroute_wal_last_ack_timestamp_seconds")
    );
    assert!(!backlog.contains("private-metrics-prompt") && !backlog.contains("metrics-token"));
    eprintln!("blocked\n{backlog}");
    stage(dir, "restored");
    fs::remove_file(dir.join("refuse-usage")).unwrap();
    wait_for(|| finished("restored") && empty(&scrape(metrics)));
    let final_state = scrape(metrics);
    assert!(sample(&final_state, failures) >= sample(&backlog, failures));
    eprintln!("restored\n{final_state}");
}
