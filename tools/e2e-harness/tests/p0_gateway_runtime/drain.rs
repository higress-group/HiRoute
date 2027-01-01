//! Native signal acceptance. Execute only in the integrated validation lane.
use super::*;
use serde_json::json;
use std::io::Read;

#[test]
fn sigterm_finishes_an_accepted_sse_before_gateway_exit() {
    let terminal_marker = b"event: response.completed";
    let split = RESPONSES_STREAM_OK
        .windows(terminal_marker.len())
        .position(|part| part == terminal_marker)
        .unwrap();
    let gate = ProviderBodyBarrier::default();
    let provider = NativeProvider::start(vec![
        ProviderReply::StreamComplete {
            status: 200,
            body: RESPONSES_STREAM_OK,
        },
        ProviderReply::StreamBarrier {
            initial: RESPONSES_STREAM_OK[..split].to_vec(),
            terminal: RESPONSES_STREAM_OK[split..].to_vec(),
            barrier: gate.clone(),
        },
    ]);
    let _release_on_panic = ReleaseOnDrop(gate.clone());
    let mut fixture =
        RuntimeFixture::launch_with_observation(&[&provider], 1, ObservationFaults::healthy());
    let request_body =
        br#"{"model":"runtime-model","input":"drain accepted stream","stream":true}"#;
    let baseline = fixture.request_body(request_body);
    assert_eq!(baseline.status, 200);
    assert!(baseline.http_entity_complete);
    let started = Instant::now();
    let mut timeline = Vec::new();
    let mut stream = open_request(
        fixture.address,
        "POST",
        "/v1/responses",
        &[("X-HiRoute-Token", TOKEN)],
        request_body,
    );
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut received = Vec::new();
    let mut buffer = [0_u8; 4096];
    while !String::from_utf8_lossy(&received).contains("\"delta\":\"ok\"") {
        let count = stream.read(&mut buffer).unwrap();
        assert!(count > 0, "stream closed before its first event");
        received.extend_from_slice(&buffer[..count]);
    }
    timeline.push(json!({"event": "first_sse", "elapsed_ms": started.elapsed().as_millis()}));
    gate.wait_for_arrivals(1, Duration::from_secs(2));
    assert!(!String::from_utf8_lossy(&received).contains("event: response.completed"));
    fixture.process.terminate();
    timeline.push(json!({"event": "sigterm", "elapsed_ms": started.elapsed().as_millis()}));

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match try_request_with_timeout(
            fixture.address,
            "GET",
            "/_hiroute/ready",
            &[],
            b"",
            Duration::from_millis(250),
        ) {
            Ok(response) if response.status == 503 => break,
            Err(error) => panic!("drain closed readiness before the accepted SSE: {error}"),
            Ok(response) => assert_eq!(response.status, 200),
        }
        assert!(Instant::now() < deadline, "drain admission stayed ready");
        std::thread::sleep(Duration::from_millis(10));
    }
    let refused = try_request_with_timeout(
        fixture.address,
        "POST",
        "/v1/responses",
        &[("X-HiRoute-Token", TOKEN)],
        br#"{"model":"runtime-model","input":"new drain request","stream":true}"#,
        Duration::from_millis(500),
    )
    .unwrap();
    assert_eq!(refused.status, 503, "new request escaped drain admission");
    timeline
        .push(json!({"event": "new_request_refused", "elapsed_ms": started.elapsed().as_millis()}));
    assert!(fixture.process.drain_exit_status().is_none());
    gate.release();

    stream.read_to_end(&mut received).unwrap();
    let head = received
        .windows(4)
        .position(|part| part == b"\r\n\r\n")
        .unwrap();
    assert!(received.starts_with(b"HTTP/1.1 200"));
    let (body, complete) = if wire_header(&received, "transfer-encoding")
        .is_some_and(|value| value.eq_ignore_ascii_case("chunked"))
    {
        hiroute_e2e::gateway_fixture::decode_chunked_response_body(&received[head + 4..]).unwrap()
    } else {
        let declared: usize = wire_header(&received, "content-length")
            .expect("stream has explicit entity framing")
            .parse()
            .unwrap();
        (
            received[head + 4..].to_vec(),
            received.len() - head - 4 == declared,
        )
    };
    assert!(complete, "accepted SSE lost its HTTP entity terminal");
    assert!(String::from_utf8_lossy(&body).contains("event: response.completed"));
    assert_eq!(body, baseline.body, "drain changed delivered SSE bytes");
    timeline.push(json!({"event": "sse_terminal", "elapsed_ms": started.elapsed().as_millis()}));
    assert_eq!(
        provider.calls(),
        2,
        "drain admitted an extra upstream request"
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        if let Some(status) = fixture.process.drain_exit_status() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "Gateway did not exit after its stream"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(status.success(), "Gateway drain exited {status}");
    timeline.push(json!({"event": "process_exit", "elapsed_ms": started.elapsed().as_millis(), "code": status.code()}));
    let facts = crate::wait_execution_facts(&fixture, 2);
    let terminals = facts
        .iter()
        .filter(|row| row["fact"]["kind"] == "request_finished")
        .collect::<Vec<_>>();
    assert_eq!(terminals.len(), 2);
    assert!(
        terminals
            .iter()
            .all(|row| row["fact"]["outcome"] == "accepted")
    );
    let stderr = std::fs::read_to_string(fixture.process.drain_stderr()).unwrap();
    assert!(
        stderr.contains("gateway drain: admission closed"),
        "{stderr}"
    );
    assert!(
        stderr.contains("gateway drain: drain_execution_facts=flushed"),
        "{stderr}"
    );
    let ownership = |path: &std::path::Path| {
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::metadata(path).unwrap();
        json!({"path": path, "uid": metadata.uid(), "gid": metadata.gid(),
            "device": metadata.dev(), "inode": metadata.ino()})
    };
    let evidence = fixture.export_drain_evidence(json!({
        "events": timeline,
        "directories": {"replay": ownership(&fixture.replay_root),
            "local_observation": ownership(fixture.observation_root.as_deref().unwrap()),
            "direct_usage": "disabled", "tier2_content": "disabled"},
        "exit_code": status.code(),
    }));
    eprintln!("Gateway drain process evidence {}", evidence.display());
}

struct ReleaseOnDrop(ProviderBodyBarrier);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.release();
    }
}
