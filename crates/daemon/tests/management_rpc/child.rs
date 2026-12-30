use std::{io::BufRead, path::PathBuf, sync::Arc, time::Duration};

use hiroute_diagnostics::{
    event::ProcessRole,
    record::Component,
    runtime::{DiagnosticRuntime, RuntimeConfig},
};
use hiroute_domain::WorkspaceId;
use hiroute_management_rpc::{
    AllowedServiceAccount, AuthBoundary, KubeReviewConfig, KubeTokenReviewer, ProjectedTls,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

#[derive(Serialize, Deserialize)]
pub(super) struct Config {
    pub root: PathBuf,
    pub pg_config: PathBuf,
    pub api_origin: String,
    pub api_ca: PathBuf,
    pub api_token: PathBuf,
    pub tls_directory: PathBuf,
}

pub(super) fn run() {
    let config: Config = serde_json::from_slice(
        &std::fs::read(std::env::var_os("HIROUTE_T09_CHILD_CONFIG").expect("owned child config"))
            .unwrap(),
    )
    .unwrap();
    let diagnostics = Arc::new(DiagnosticRuntime::start(RuntimeConfig {
        root: config.root.join("diagnostics"),
        role: ProcessRole::Daemon,
        component: Component::Daemon,
        parent_session_id: None,
        level_override: None,
    }));
    let pg = serde_json::from_slice(&std::fs::read(config.pg_config).unwrap()).unwrap();
    let assets = config.root.join("assets");
    std::fs::create_dir_all(&assets).unwrap();
    std::fs::write(assets.join("index.html"), "T09 lifecycle fixture").unwrap();
    let mut management = hiroute_daemon::management::start_management(
        pg,
        WorkspaceId::parse("t09-process").unwrap(),
        &config.root.join("storage"),
        &config.root.join("run"),
        assets,
        diagnostics.clone(),
        Default::default(),
    )
    .unwrap();
    let tls = ProjectedTls::load(&config.tls_directory, Arc::new(|_| {})).unwrap();
    let auth = AuthBoundary::new(
        KubeTokenReviewer::new(KubeReviewConfig {
            api_server: config.api_origin,
            ca_pem: std::fs::read(config.api_ca).unwrap(),
            bearer_token_file: config.api_token,
        })
        .unwrap(),
        AllowedServiceAccount {
            namespace: "gateway-system".into(),
            service_account: "gateway".into(),
        },
        Duration::from_millis(120),
        1,
    )
    .unwrap();
    // Test-only observable handlers. This does not implement T07 configuration
    // installation or T12 durable usage acknowledgements.
    let effects = super::support::Effects::default();
    let attach = |management: &mut hiroute_daemon::management::ManagementHandle| {
        management.start_rpc_with_internal(
            std::net::TcpListener::bind("127.0.0.1:0").unwrap(),
            tls.clone(),
            Duration::from_millis(10),
            auth.clone(),
            effects.clone(),
            hiroute_management_rpc::InternalServices::default(),
        )
    };
    let address = attach(&mut management).unwrap();
    println!(
        "T09_RPC {}",
        json!({
            "stage":"ready","pid":std::process::id(),"address":address,
            "control_endpoint":format!("{:?}",management.control_endpoint()),
            "source":option_env!("HIROUTE_BUILD_SOURCE_SHA"),
            "process_binary_sha256":format!("{:x}",Sha256::digest(std::fs::read(std::env::current_exe().unwrap()).unwrap()))
        })
    );
    for line in std::io::stdin().lock().lines() {
        let command = line.unwrap();
        let duplicate_rejected = if command == "duplicate" {
            attach(&mut management).is_err()
        } else {
            false
        };
        if command == "stop" {
            management.shutdown();
            management.join(Duration::from_secs(3)).unwrap();
        }
        let counts = effects.snapshot();
        println!(
            "T09_RPC {}",
            json!({
                "stage":command,"pid":std::process::id(),"in_flight":auth.in_flight(),
                "configuration_reads":counts.configuration_reads,
                "instance_updates":counts.instance_updates,"accounting_writes":counts.accounting_writes,
                "serial":tls.current_serial(),"duplicate_rejected":duplicate_rejected,
                "stopped_attach_rejected":command=="stop" && attach(&mut management).is_err()
            })
        );
        if command == "stop" {
            diagnostics.shutdown();
            return;
        }
    }
    panic!("parent must explicitly stop the owned management process");
}
