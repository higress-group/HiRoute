//! Role selection must reject Gateway and enterprise inputs before initializing state.

use std::process::Command;

#[test]
fn enterprise_configuration_requires_the_management_role() {
    for (role, flag) in [
        ("all", "--management-config"),
        ("control", "--management-config"),
        ("all", "--management-sync-config"),
        ("control", "--management-sync-config"),
        ("all", "--management-observation-key-file"),
        ("control", "--management-observation-key-file"),
    ] {
        let root = tempfile::tempdir().unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_hirouted"))
            .args(["--role", role, flag, "/absent/pg.json"])
            .current_dir(root.path())
            .env("HOME", root.path().join("missing-home"))
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }
}

#[test]
fn management_rejects_gateway_and_malformed_shutdown_arguments_before_startup() {
    for arguments in [
        vec!["--standalone"],
        vec!["--listen", "127.0.0.1:9999"],
        vec!["--listen", "invalid"],
        vec!["--shutdown-fd", "invalid"],
        vec!["--capability-fd", "invalid"],
        vec!["--capability-ack-fd", "invalid"],
        vec!["--lkg", "/absent/gateway.lkg"],
        vec!["--cpa-binary", "/absent/cpa"],
        vec!["--cpa-binary"],
    ] {
        let root = tempfile::tempdir().unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_hirouted"))
            .args(["--role", "management"])
            .args(arguments)
            .current_dir(root.path())
            .env("HOME", root.path().join("missing-home"))
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }
}

#[cfg(unix)]
#[test]
fn missing_pg_credentials_stop_management_before_local_state_or_listeners() {
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("database.json");
    let storage = root.path().join("storage");
    let runtime = root.path().join("runtime");
    std::fs::write(
        &config,
        serde_json::to_vec(&serde_json::json!({
            "host":"localhost", "port":5432, "database":"enterprise",
            "username":"runtime", "schema":"hiroute",
            "password_file":root.path().join("absent-password"),
            "ca_file":root.path().join("absent-ca")
        }))
        .unwrap(),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_hirouted"))
        .args([
            "--role",
            "management",
            "--workspace",
            "enterprise/test",
            "--management-config",
        ])
        .arg(config)
        .arg("--storage-root")
        .arg(&storage)
        .arg("--runtime-root")
        .arg(&runtime)
        .arg("--management-console-assets")
        .arg(root.path().join("console"))
        .arg("--diagnostics-root")
        .arg(root.path().join("diagnostics"))
        .current_dir(root.path())
        .env("HOME", root.path())
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("control.pg.connect"));
    assert!(!storage.exists());
    assert!(!runtime.exists());
}
