//! Native offline drain and recovery. Kept unexecuted for main integration.
use super::*;
use hiroute_gateway::server::core_runtime::observation::wal::Tier1Wal;

#[test]
fn sigterm_preserves_unacknowledged_facts_for_the_production_wal_reader() {
    let root = EvidenceRoot::new();
    let authority = Authority::new();
    let leaf = authority.leaf("localhost");
    rotate_ca(root.path(), authority.certificate.pem().as_bytes());
    fs::write(root.path().join("token"), "drain-token\n").unwrap();
    fs::write(root.path().join("accepted-token"), "Bearer drain-token").unwrap();
    response(root.path(), 1, false);
    stage(root.path(), "drain-online");
    let peer_address = available_address();
    let peer = start_peer(root.path(), peer_address, &leaf);
    let address = available_address();
    let mut gateway = start_gateway(root.path(), peer_address, address, "drain", "client-ca.pem");
    wait_for(|| {
        gateway.ensure_running();
        records(root.path(), "drain-online", "drain")
            .iter()
            .any(|record| record["confirmed"] == 1)
    });
    assert_ready(address, true);
    drop(peer);
    stage(root.path(), "drain-offline");

    let started = Instant::now();
    let body = r#"{"model":"enterprise-smoke","input":[{"role":"user","content":"offline drain retained accounting"}]}"#;
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(1)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    write!(stream,
        "POST /v1/responses HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer enterprise-client-v1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len(),
    ).unwrap();
    let response = read_model_response(&mut stream);
    assert!(
        ["HTTP/1.1 502", "HTTP/1.1 503", "HTTP/1.1 504"]
            .iter()
            .any(|status| response.starts_with(status)),
        "{response}"
    );
    let request_finished_ms = started.elapsed().as_millis();
    let pid = rustix::process::Pid::from_raw(gateway.0.id().try_into().unwrap()).unwrap();
    rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();
    let signalled_ms = started.elapsed().as_millis();
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = gateway.0.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "offline Gateway drain exceeded its window"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(status.success(), "offline drain exited {status}");
    let stderr = fs::read_to_string(root.path().join("gateway-drain.stderr")).unwrap();
    assert!(
        stderr.contains("gateway drain: drain_execution_facts=flushed"),
        "{stderr}"
    );
    assert!(stderr.contains("wal=retained"), "{stderr}");
    let exit_ms = started.elapsed().as_millis();
    let wal_root = root
        .path()
        .canonicalize()
        .unwrap()
        .join("gateway-drain/wal");
    let replay_root = wal_root.parent().unwrap().join("replay");
    assert!(
        replay_root.is_dir(),
        "request did not create its isolated Replay root"
    );
    assert!(!wal_root.starts_with(&replay_root) && !replay_root.starts_with(&wal_root));
    let ownership = |path: &Path| {
        use std::os::unix::fs::MetadataExt;
        let metadata = fs::metadata(path).unwrap();
        json!({"path": path, "uid": metadata.uid(), "gid": metadata.gid(),
            "device": metadata.dev(), "inode": metadata.ino()})
    };
    let pending = {
        let wal = Tier1Wal::open(&wal_root).unwrap();
        assert_eq!(wal.producer_registrations().unwrap().len(), 1);
        let mut pending = Vec::new();
        wal.visit_pending(|records| {
            pending.extend_from_slice(records);
            Ok(())
        })
        .unwrap();
        pending
    };
    assert!(
        pending.iter().any(|record| {
            let envelope: Value = serde_json::from_slice(&record.envelope().unwrap()).unwrap();
            envelope["fact"]["kind"] == "request_finished"
        }),
        "drain lost the offline terminal accounting record: {pending:?}"
    );
    let pending_again = {
        let wal = Tier1Wal::open(&wal_root).unwrap();
        let mut records_again = Vec::new();
        wal.visit_pending(|records| {
            records_again.extend_from_slice(records);
            Ok(())
        })
        .unwrap();
        records_again
    };
    assert_eq!(
        pending_again, pending,
        "reopen changed unacknowledged facts"
    );
    fs::write(
        root.path().join("summary.json"),
        serde_json::to_vec_pretty(&json!({
            "scenario": "offline-gateway-drain", "exit_code": status.code(),
            "request_finished_ms": request_finished_ms, "sigterm_ms": signalled_ms,
            "process_exit_ms": exit_ms, "wal_root": wal_root,
            "directories": {"wal": ownership(&wal_root), "replay": ownership(&replay_root),
                "content": "disabled"},
            "pending_record_count": pending.len(), "reopened_identical": true,
            "event_ids": pending.iter().map(|record| &record.event_id).collect::<Vec<_>>(),
            "gateway_executable": gateway_executable(),
            "gateway_sha256": format!("{:x}", Sha256::digest(fs::read(gateway_executable()).unwrap())),
            "source_revision": std::env::var("HIROUTE_E2E_SUT_REVISION").ok(),
            "management": "controlled authenticated peer stopped before request",
            "pending": "main integrated management/PG and Helm volume acceptance"
        }))
        .unwrap(),
    )
    .unwrap();
    eprintln!("Offline Gateway drain evidence {}", root.evidence.display());
}
