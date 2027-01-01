//! Ordinary and Tier 2 status through the installed CLI, with strict JSON input.
use serde_json::{Value, json};
use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

fn invoke(root: &Path, options: &[&str], input: &[u8]) -> (i32, Value) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_hiroute"))
        .args(["sessions", "status"])
        .args(options)
        .args(["--output", "json"])
        .env("HIROUTE_RUNTIME_DIR", root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _ = child.stdin.take().unwrap().write_all(input);
    let output = child.wait_with_output().unwrap();
    (
        output.status.code().unwrap(),
        serde_json::from_slice(&output.stdout).unwrap(),
    )
}

#[test]
fn ordinary_status_retains_empty_request_and_strict_file_input() {
    let root = tempfile::tempdir().unwrap();
    let request = b"{}";
    let path = root.path().join("status.json");
    std::fs::write(&path, request).unwrap();
    for options in [
        vec![],
        vec!["--request-stdin"],
        vec!["--request-file", path.to_str().unwrap()],
    ] {
        let (exit, result) = invoke(root.path(), &options, request);
        assert_eq!(exit, 6, "{options:?} {result}");
        assert_eq!(result["error"]["code"], "DAEMON_UNAVAILABLE");
    }
}

#[test]
fn tier2_coverage_reaches_transport_only_with_a_strict_current_status_query() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("tier2-coverage.json");
    let request = br#"{"view":"tier2_coverage","limit":200}"#;
    std::fs::write(&path, request).unwrap();
    for options in [
        vec!["--tier2-coverage"],
        vec!["--request-stdin"],
        vec!["--request-file", path.to_str().unwrap()],
    ] {
        let (exit, result) = invoke(root.path(), &options, request);
        assert_eq!(exit, 6, "{options:?} {result}");
        assert_eq!(result["error"]["code"], "DAEMON_UNAVAILABLE");
    }
    for invalid in [
        br#"{"view":"tier2_coverage","limit":0}"#.as_slice(),
        br#"{"view":"tier2_coverage","limit":201}"#,
        br#"{"view":"tier2_coverage","cursor":"invented"}"#,
        br#"{"view":"tier2_coverage","control_epoch":"other"}"#,
        br#"{"view":"tier2_coverage","view":"unknown_status"}"#,
        br#"{"view":"tier2_coverage","limit":1,"limit":2}"#,
    ] {
        let (exit, result) = invoke(root.path(), &["--request-stdin"], invalid);
        assert_eq!(exit, 2, "{result}");
        assert_eq!(result["error"]["code"], "INVALID_ARGUMENTS");
    }
    let (exit, result) = invoke(
        root.path(),
        &["--tier2-coverage", "--request-stdin"],
        request,
    );
    assert_eq!(exit, 2, "{result}");
    assert_eq!(result["error"]["code"], "INVALID_ARGUMENTS");
}

#[test]
fn installed_status_schema_keeps_completeness_and_tier2_coverage() {
    let output = Command::new(env!("CARGO_BIN_EXE_hiroute"))
        .args([
            "schema",
            "show",
            "--command-id",
            "sessions.status",
            "--include-schema",
            "--output",
            "json",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let envelope: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        envelope["data"]["descriptor"]["stdin_channels"],
        json!(["request_stdin", "request_file", "capability_fd"])
    );
    let purpose = envelope["data"]["descriptor"]["help"]["purpose"]
        .as_str()
        .unwrap();
    assert!(purpose.contains("fact and content completeness"));
    assert!(purpose.contains("Tier 2 coverage"));
    assert!(!purpose.contains("Tier 1"));
    let help = Command::new(env!("CARGO_BIN_EXE_hiroute"))
        .args(["sessions", "--help"])
        .output()
        .unwrap();
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains(purpose));
    let request = envelope["data"]["schemas"]["request"].to_string();
    let response = envelope["data"]["schemas"]["response"].to_string();
    assert!(request.contains("tier2_coverage") && request.contains("limit"));
    assert!(response.contains("ObservationStatusV1"));
    assert!(response.contains("Tier2CoverageReportV1") && response.contains("coverage_ratio"));
    assert!(response.contains("highest_accounted_sequence") && response.contains("uncertain_tail"));
}
