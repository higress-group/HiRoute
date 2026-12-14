//! Real management process lifetime with the production T09 transport and a
//! controlled HTTPS TokenReview peer. Business handlers remain explicit fixtures.
#![cfg(unix)]

#[path = "management_rpc/child.rs"]
mod child;
#[allow(dead_code)]
#[path = "../../management-rpc/tests/support/mod.rs"]
mod support;

use std::{path::Path, process::Stdio, time::Duration};

use hiroute_control_protocol::v1::gateway_control_client::GatewayControlClient;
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
    pool.bootstrap_control_repository("hiroute_runtime")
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
    let api = support::ApiFixture::start().await;
    let api_ca = root_path.join("api-ca.pem");
    std::fs::write(&api_ca, &api.ca_pem).unwrap();
    let config = child::Config {
        root: root_path.clone(),
        pg_config: manifest["configs"]["runtime"].as_str().unwrap().into(),
        api_origin: api.url.clone(),
        api_ca,
        api_token: api.token_file.clone(),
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
    let mut grpc = connect(address, &[&first]).await.unwrap();
    let initial_state = process.command("status").await;
    let initial = effect_counts(&initial_state);
    let mut cases = Vec::new();

    for report in [false, true] {
        for (token, expected) in [
            ("invalid-issuer", Code::Unauthenticated),
            ("expired", Code::Unauthenticated),
            ("invalid-audience", Code::Unauthenticated),
            ("wrong-returned-audience", Code::Unauthenticated),
            ("wrong-sa", Code::PermissionDenied),
            ("missing-uid", Code::Unauthenticated),
            ("wrong-uid", Code::PermissionDenied),
            ("wrong-pod", Code::PermissionDenied),
            ("api-error", Code::Unavailable),
        ] {
            let status = support::call(&mut grpc, report, token, Some(support::instance()), None)
                .await
                .unwrap_err();
            assert_eq!(status.code(), expected);
            let state = process.command("status").await;
            assert_eq!(effect_counts(&state), initial);
            assert_eq!(state["in_flight"], 0);
            cases.push(json!({"report":report,"case":token,"code":format!("{:?}",status.code()),"effects":effect_counts(&state),"in_flight":state["in_flight"]}));
        }
    }
    for report in [false, true] {
        support::call(&mut grpc, report, "valid", Some(support::instance()), None)
            .await
            .unwrap();
        let baseline = effect_counts(&process.command("status").await);
        let started = std::time::Instant::now();
        let status = support::call(
            &mut grpc,
            report,
            "slow-configured",
            Some(support::instance()),
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(status.code(), Code::DeadlineExceeded);
        assert!(started.elapsed() < support::SLOW_DELAY);
        let configured_wait_ms = started.elapsed().as_millis();
        support::wait_for(|| api.count("slow-configured").cancelled > usize::from(report)).await;
        assert_eq!(effect_counts(&process.command("status").await), baseline);
        let deadline_started = std::time::Instant::now();
        let status = support::call(
            &mut grpc,
            report,
            "slow-deadline",
            Some(support::instance()),
            Some(Duration::from_millis(50)),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            status.code(),
            Code::Cancelled | Code::DeadlineExceeded
        ));
        support::wait_for(|| api.count("slow-deadline").cancelled > usize::from(report)).await;
        let deadline_wait_ms = deadline_started.elapsed().as_millis();
        assert_eq!(effect_counts(&process.command("status").await), baseline);
        let previous = api.count("slow-cancel").entered;
        let mut pending_client = grpc.clone();
        let pending = tokio::spawn(async move {
            support::call(
                &mut pending_client,
                report,
                "slow-cancel",
                Some(support::instance()),
                None,
            )
            .await
        });
        support::wait_for(|| api.count("slow-cancel").entered > previous).await;
        let cancel_started = std::time::Instant::now();
        pending.abort();
        assert!(pending.await.unwrap_err().is_cancelled());
        support::wait_for(|| api.count("slow-cancel").cancelled > usize::from(report)).await;
        let cancel_wait_ms = cancel_started.elapsed().as_millis();
        assert!(cancel_started.elapsed() < support::SLOW_DELAY);
        tokio::time::sleep(support::SLOW_DELAY).await;
        let state = process.command("status").await;
        assert_eq!(effect_counts(&state), baseline);
        assert_eq!(state["in_flight"], 0);
        cases.push(json!({"report":report,"case":"timeout-deadline-cancel","configured_limit_ms":120,"inbound_limit_ms":50,"configured_wait_ms":configured_wait_ms,"deadline_wait_ms":deadline_wait_ms,"cancel_drain_ms":cancel_wait_ms,"effects":effect_counts(&state),"in_flight":state["in_flight"],"late_effects":0}));
        support::call(&mut grpc, report, "valid", Some(support::instance()), None)
            .await
            .unwrap();
    }
    let baseline = effect_counts(&process.command("status").await);
    let status = support::call(
        &mut grpc,
        false,
        "slow-late",
        Some(support::instance()),
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(status.code(), Code::DeadlineExceeded);
    support::wait_for(|| api.count("slow-late").finished == 1).await;
    assert_eq!(effect_counts(&process.command("status").await), baseline);
    cases.push(json!({"report":false,"case":"late-successful-review","code":"DeadlineExceeded","late_grants":api.count("slow-late").finished,"late_effects":0}));
    assert_eq!(
        process.command("duplicate").await["duplicate_rejected"],
        true
    );
    let second = publish(&tls_root, "second", 222, 3, false);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let state = process.command("status").await;
    assert_eq!(state["pid"], ready["pid"]);
    assert_ne!(state["serial"], initial_state["serial"]);
    let mut rotated = connect(address, &[&second]).await.unwrap();
    support::call(
        &mut rotated,
        false,
        "valid",
        Some(support::instance()),
        None,
    )
    .await
    .unwrap();
    publish(&tls_root, "bad", 333, 300, true);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(connect(address, &[&second]).await.is_ok());
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(connect(address, &[&first, &second]).await.is_err());
    let prior = api.count("slow-cancel").entered;
    let pending = tokio::spawn(async move {
        support::call(
            &mut grpc,
            false,
            "slow-cancel",
            Some(support::instance()),
            None,
        )
        .await
    });
    support::wait_for(|| api.count("slow-cancel").entered > prior).await;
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
    assert!(pending.await.unwrap().is_err());
    assert!(tokio::net::TcpStream::connect(address).await.is_err());
    let after: i64 = client.query_one(&query, &[]).await.unwrap().get(0);
    assert_eq!(before, after);
    let evidence = std::env::var_os("HIROUTE_T09_EVIDENCE")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| "artifacts/t09-management".into());
    std::fs::create_dir_all(&evidence).unwrap();
    std::fs::write(evidence.join("management-process.json"),serde_json::to_vec_pretty(&json!({
        "status":"passed","ready":ready,"cases":cases,"stopped":stopped,
        "tls":{"first_serial":initial_state["serial"],"rotated_serial":state["serial"],"same_pid":true,"wrong_key":"retained","expired_fresh_connection":"rejected"},
        "pg_business_rows":{"before":before,"after":after},
        "handlers":"controlled fixtures, not T07 configuration installation or T12 durable ACK",
        "tokenreview":"controlled HTTPS surrogate, not real Kubernetes token or RBAC evidence"
    })).unwrap()).unwrap();
    println!(
        "receipt real-management pid={} both_rpcs=reviewed denial_effects=0 slow_deadline_cancel=drained rotation=live expired=fresh-handshake-denied shutdown=joined pg_business_rows=unchanged handlers=controlled-fixtures",
        ready["pid"]
    );
}
