//! Management process lifetime with the production node enrollment client and
//! real PostgreSQL/mTLS. Business handlers count authenticated dispatches.
#![cfg(unix)]

#[path = "management_rpc/child.rs"]
mod child;
#[allow(dead_code)]
#[path = "../../management-rpc/tests/support/mod.rs"]
mod support;

use std::{path::Path, process::Stdio, time::Duration};

use hiroute_control_protocol::v1::gateway_control_client::GatewayControlClient;
use hiroute_domain::WorkspaceId;
use hiroute_gateway::server::remote::channel::ManagementChannel;
use hiroute_management_storage::{PgConfig, PgPool};
use rcgen::{Certificate, CertificateParams, KeyPair};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tonic::Code;
use tonic::transport::{Certificate as TrustCertificate, Channel, ClientTlsConfig, Endpoint};

#[test]
#[ignore = "subprocess helper; only the owned management process test supplies its isolated inputs"]
fn management_rpc_process_child() {
    child::run();
}

struct Process {
    child: tokio::process::Child,
    input: tokio::process::ChildStdin,
    output: tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
}

impl Process {
    async fn receipt(&mut self) -> Value {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let line = self
                    .output
                    .next_line()
                    .await
                    .unwrap()
                    .expect("child output");
                if let Some((_, value)) = line.split_once("T09_RPC ") {
                    return serde_json::from_str(value).unwrap();
                }
            }
        })
        .await
        .expect("bounded management child response")
    }

    async fn command(&mut self, command: &str) -> Value {
        self.input
            .write_all(format!("{command}\n").as_bytes())
            .await
            .unwrap();
        self.input.flush().await.unwrap();
        let result = self.receipt().await;
        assert_eq!(result["stage"], command);
        result
    }
}

fn publish(
    root: &Path,
    generation: &str,
    serial: u64,
    lifetime: i64,
    wrong_key: bool,
) -> Certificate {
    let mut params = CertificateParams::new(vec!["localhost".into()]).unwrap();
    let now = time::OffsetDateTime::now_utc();
    params.not_before = now - time::Duration::seconds(60);
    params.not_after = now + time::Duration::seconds(lifetime);
    params.serial_number = Some(serial.into());
    let key = KeyPair::generate().unwrap();
    let certificate = params.self_signed(&key).unwrap();
    let generation_root = root.join(generation);
    std::fs::create_dir_all(&generation_root).unwrap();
    std::fs::write(generation_root.join("tls.crt"), certificate.pem()).unwrap();
    let key = if wrong_key {
        KeyPair::generate().unwrap()
    } else {
        key
    };
    std::fs::write(generation_root.join("tls.key"), key.serialize_pem()).unwrap();
    std::os::unix::fs::symlink(generation, root.join("..next")).unwrap();
    std::fs::rename(root.join("..next"), root.join("..data")).unwrap();
    certificate
}

async fn connect(
    address: &str,
    certificates: &[&Certificate],
) -> Result<GatewayControlClient<Channel>, tonic::transport::Error> {
    let trust = certificates
        .iter()
        .map(|certificate| certificate.pem())
        .collect::<String>();
    Endpoint::from_shared(format!(
        "https://localhost:{}",
        address.rsplit(':').next().unwrap()
    ))
    .unwrap()
    .tls_config(
        ClientTlsConfig::new()
            .ca_certificate(TrustCertificate::from_pem(trust))
            .domain_name("localhost"),
    )
    .unwrap()
    .connect_timeout(Duration::from_secs(2))
    .connect()
    .await
    .map(GatewayControlClient::new)
}

fn effect_counts(value: &Value) -> Value {
    json!([
        value["configuration_reads"],
        value["instance_updates"],
        value["accounting_writes"]
    ])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires an exclusive PostgreSQL fixture and actual management loopback listeners"]
async fn real_management_process_auth_rotation_and_shutdown() {
    let manifest: Value = serde_json::from_slice(
        &std::fs::read(
            std::env::var_os("HIROUTE_PG_FIXTURE_MANIFEST").expect("explicit owned fixture"),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(
        Path::new(manifest["root"].as_str().unwrap())
            .join(".hiroute-management-pg-fixture")
            .is_file()
    );
    let migration_config: PgConfig = serde_json::from_slice(
        &std::fs::read(manifest["configs"]["migrate"].as_str().unwrap()).unwrap(),
    )
    .unwrap();
    let pool = PgPool::open(migration_config).await.unwrap();
    pool.bootstrap("hiroute_runtime").await.unwrap();
    pool.bootstrap_gateway_sync("hiroute_runtime")
        .await
        .unwrap();
    let client = pool.get().await.unwrap();
    let schema = manifest["schema"].as_str().unwrap_or("hiroute");
    let query = format!(
        "SELECT (SELECT count(*) FROM \"{schema}\".operations) + (SELECT count(*) FROM \"{schema}\".plan_heads)"
    );
    let before: i64 = client.query_one(&query, &[]).await.unwrap().get(0);

    let root = tempfile::Builder::new()
        .prefix("hr-t09-")
        .tempdir_in("/tmp")
        .unwrap();
    let root_path = std::fs::canonicalize(root.path()).unwrap();
    let tls_root = root_path.join("tls");
    std::fs::create_dir(&tls_root).unwrap();
    let first = publish(&tls_root, "first", 111, 300, false);
    let (ca, signer) = support::authority();
    let node_ca = root_path.join("node-ca.pem");
    let node_key = root_path.join("node-ca.key");
    std::fs::write(&node_ca, ca.pem()).unwrap();
    std::fs::write(&node_key, signer.serialize_pem()).unwrap();
    let config = child::Config {
        root: root_path.clone(),
        pg_config: manifest["configs"]["runtime"].as_str().unwrap().into(),
        node_ca,
        node_key,
        tls_directory: tls_root.clone(),
    };
    let config_path = root_path.join("child.json");
    std::fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
    let home = root_path.join("home");
    std::fs::create_dir(&home).unwrap();
    let mut spawned = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "management_rpc_process_child",
            "--ignored",
            "--nocapture",
        ])
        .env_clear()
        .env("HOME", &home)
        .env("XDG_STATE_HOME", root_path.join("state"))
        .env("XDG_DATA_HOME", root_path.join("data"))
        .env("XDG_RUNTIME_DIR", root_path.join("run"))
        .env("PATH", "/usr/bin:/bin")
        .env("OS_ACTIVITY_MODE", "disable")
        .env("HIROUTE_T09_CHILD_CONFIG", &config_path)
        .current_dir(&root_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let input = spawned.stdin.take().unwrap();
    let output = BufReader::new(spawned.stdout.take().unwrap()).lines();
    let mut process = Process {
        child: spawned,
        input,
        output,
    };
    let ready = process.receipt().await;
    assert_eq!(ready["stage"], "ready");
    assert_ne!(
        ready["pid"].as_u64().unwrap(),
        u64::from(std::process::id())
    );
    let address = ready["address"].as_str().unwrap();
    let mut anonymous = connect(address, &[&first]).await.unwrap();
    let initial_state = process.command("status").await;
    let initial = effect_counts(&initial_state);
    let ws = WorkspaceId::parse("t09-process").unwrap();
    let directory = support::directory(ws.as_str());
    directory
        .ensure_default_workspace(&ws, "process", 1)
        .unwrap();
    let (grant, token) = directory.create_join_token(&ws, 600, 1).unwrap();
    let roots = root_path.join("server.pem");
    let credential = root_path.join("join.token");
    std::fs::write(&roots, first.pem()).unwrap();
    std::fs::write(&credential, token).unwrap();
    let new_channel = || {
        ManagementChannel::new(
            format!("https://localhost:{}", address.rsplit(':').next().unwrap())
                .parse()
                .unwrap(),
            roots.clone(),
            credential.clone(),
            Duration::from_secs(5),
        )
        .unwrap()
        .with_identity_directory(root_path.join("node"))
        .unwrap()
    };
    let node = new_channel();
    let (id, assigned) = node.initialize(None).await.unwrap();
    assert_eq!(assigned, ws);
    let mut instance = support::instance();
    instance.node_id = id.clone();
    for report in [false, true] {
        let denied = support::call(&mut anonymous, report, Some(instance.clone()), ws.as_str())
            .await
            .unwrap_err();
        assert_eq!(denied.code(), Code::Unauthenticated);
    }
    assert_eq!(effect_counts(&process.command("status").await), initial);
    let (mut grpc, _) = node.prepare(()).await.unwrap();
    for report in [false, true] {
        let mut forged = instance.clone();
        forged.node_id = "a".repeat(64);
        assert_eq!(
            support::call(&mut grpc, report, Some(forged), ws.as_str())
                .await
                .unwrap_err()
                .code(),
            Code::PermissionDenied
        );
        support::call(&mut grpc, report, Some(instance.clone()), ws.as_str())
            .await
            .unwrap();
    }
    assert_eq!(
        effect_counts(&process.command("status").await),
        json!([1, 2, 1])
    );
    assert_eq!(
        process.command("duplicate").await["duplicate_rejected"],
        true
    );
    directory.revoke_join_token(&ws, &grant.grant_id).unwrap();
    std::fs::remove_file(&credential).unwrap();
    drop(grpc);
    drop(node);
    let second = publish(&tls_root, "second", 222, 8, false);
    tokio::time::sleep(Duration::from_millis(150)).await;
    let state = process.command("status").await;
    assert_eq!(state["pid"], ready["pid"]);
    assert_ne!(state["serial"], initial_state["serial"]);
    std::fs::write(&roots, second.pem()).unwrap();
    let restarted = new_channel();
    let (same_id, same_ws) = restarted.initialize(Some(ws.as_str())).await.unwrap();
    assert_eq!((same_id, same_ws), (id.clone(), ws.clone()));
    instance.process_epoch = "restarted".into();
    let (mut rotated, _) = restarted.prepare(()).await.unwrap();
    support::call(&mut rotated, false, Some(instance.clone()), ws.as_str())
        .await
        .unwrap();
    publish(&tls_root, "bad", 333, 300, true);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(connect(address, &[&second]).await.is_ok());
    directory.revoke_node(&ws, &id).unwrap();
    let baseline = effect_counts(&process.command("status").await);
    for report in [false, true] {
        assert_eq!(
            support::call(&mut rotated, report, Some(instance.clone()), ws.as_str())
                .await
                .unwrap_err()
                .code(),
            Code::PermissionDenied
        );
    }
    assert_eq!(effect_counts(&process.command("status").await), baseline);
    tokio::time::sleep(Duration::from_secs(9)).await;
    assert!(connect(address, &[&first, &second]).await.is_err());
    let stopped = process.command("stop").await;
    assert_eq!(stopped["in_flight"], 0);
    assert_eq!(stopped["stopped_attach_rejected"], true);
    assert!(
        tokio::time::timeout(Duration::from_secs(3), process.child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    assert!(tokio::net::TcpStream::connect(address).await.is_err());
    let after: i64 = client.query_one(&query, &[]).await.unwrap().get(0);
    assert_eq!(before, after);
    let evidence = std::env::var_os("HIROUTE_T09_EVIDENCE")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| "artifacts/t09-management".into());
    std::fs::create_dir_all(&evidence).unwrap();
    std::fs::write(evidence.join("management-process.json"),serde_json::to_vec_pretty(&json!({
        "status":"passed","ready":ready,"cases":["enrollment","missing-cert","forged-id","stable-identity-restart","revocation-on-open-channel"],"stopped":stopped,
        "tls":{"first_serial":initial_state["serial"],"rotated_serial":state["serial"],"same_pid":true,"wrong_key":"retained","expired_fresh_connection":"rejected"},
        "pg_business_rows":{"before":before,"after":after},
        "handlers":"controlled fixtures, not T07 configuration installation or T12 durable ACK",
        "authentication":"node enrollment and mutual TLS"
    })).unwrap()).unwrap();
    println!(
        "receipt real-management pid={} both_rpcs=mutual_tls denial_effects=0 revoked=denied rotation=live expired=fresh-handshake-denied shutdown=joined pg_business_rows=unchanged handlers=controlled-fixtures",
        ready["pid"]
    );
}
