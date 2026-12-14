//! Status opt-in through the installed CLI, including strict continuation input.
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
fn legacy_and_loss_queries_reach_transport_with_strict_continuation_sources() {
    let root = tempfile::tempdir().unwrap();
    let request = br#"{"view":"tier1_loss_alerts","after":{"control_epoch":"control-a","registration_id":17}}"#;
    let path = root.path().join("continuation.json");
    std::fs::write(&path, request).unwrap();
    for options in [
        vec![],
        vec!["--tier1-loss"],
        vec!["--request-stdin"],
        vec!["--request-file", path.to_str().unwrap()],
    ] {
        let (exit, result) = invoke(root.path(), &options, request);
        assert_eq!(exit, 6, "{options:?} {result}");
        assert_eq!(result["error"]["code"], "DAEMON_UNAVAILABLE");
    }
    for invalid in [
        br#"{"view":"tier1_loss_alerts","unknown":true}"#.as_slice(),
        br#"{"view":"tier1_loss_alerts","view":"tier1_loss_alerts"}"#,
        br#"{"after":{"control_epoch":"control-a","registration_id":17}}"#,
    ] {
        let (exit, result) = invoke(root.path(), &["--request-stdin"], invalid);
        assert_eq!(exit, 2, "{result}");
        assert_eq!(result["error"]["code"], "INVALID_ARGUMENTS");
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
        br#"{"view":"tier2_coverage","view":"tier1_loss_alerts"}"#,
        br#"{"view":"tier2_coverage","limit":1,"limit":2}"#,
    ] {
        let (exit, result) = invoke(root.path(), &["--request-stdin"], invalid);
        assert_eq!(exit, 2, "{result}");
        assert_eq!(result["error"]["code"], "INVALID_ARGUMENTS");
    }
    let (exit, result) = invoke(root.path(), &["--tier1-loss", "--tier2-coverage"], request);
    assert_eq!(exit, 2, "{result}");
    assert_eq!(result["error"]["code"], "INVALID_ARGUMENTS");
}

#[test]
fn installed_status_schema_exposes_both_views_and_exact_loss_semantics() {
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
    let request = envelope["data"]["schemas"]["request"].to_string();
    let response = envelope["data"]["schemas"]["response"].to_string();
    assert!(request.contains("tier1_loss_alerts") && request.contains("registration_id"));
    assert!(request.contains("tier2_coverage") && request.contains("limit"));
    assert!(response.contains("ObservationStatusV1") && response.contains("Tier1LossPageV1"));
    assert!(response.contains("possible_tail") && response.contains("through_sequence"));
    assert!(response.contains("Tier2CoverageReportV1") && response.contains("coverage_ratio"));
    assert!(response.contains("highest_accounted_sequence") && response.contains("uncertain_tail"));
}
