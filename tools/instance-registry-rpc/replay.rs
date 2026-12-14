//! Drive an existing authenticated TLS service with captured protobuf requests.
use std::{collections::BTreeMap, error::Error, path::PathBuf, time::Duration};

use hiroute_control_protocol::v1::{
    SyncConfigRequest, gateway_control_client::GatewayControlClient,
};
use hiroute_domain::WorkspaceId;
use hiroute_management_storage::{PgConfig, repository::PgControlRepository};
use prost::Message;
use serde::Deserialize;
use serde_json::{Value, json};
use tonic::{
    Request,
    transport::{Certificate, Channel, ClientTlsConfig},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scenario {
    endpoint: String,
    ca_file: PathBuf,
    pg_config: PathBuf,
    workspace: String,
    contact_window_ms: u64,
    steps: Vec<Step>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Step {
    name: String,
    #[serde(default)]
    wait_ms: u64,
    request_file: Option<PathBuf>,
    bearer_token_file: Option<PathBuf>,
    expected_code: Option<String>,
    expected_rows: Value,
    same_rows_as: Option<String>,
    preserve_progress_from: Option<String>,
    wait_for_target_revision: Option<u64>,
    #[serde(default = "publication_wait_ms")]
    publication_timeout_ms: u64,
}

fn publication_wait_ms() -> u64 {
    60_000
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        rustls::crypto::ring::default_provider()
            .install_default()
            .map_err(|_| "TLS provider initialization failed")?;
    }
    let scenario_file = std::env::args().nth(1).ok_or("scenario JSON is required")?;
    let scenario: Scenario = serde_json::from_slice(&std::fs::read(scenario_file)?)?;
    if !scenario.endpoint.starts_with("https://") {
        return Err("replay requires an HTTPS management endpoint".into());
    }
    if scenario.steps.is_empty() || scenario.contact_window_ms == 0 {
        return Err("scenario needs steps and a positive contact window".into());
    }
    let pg: PgConfig = serde_json::from_slice(&std::fs::read(&scenario.pg_config)?)?;
    let workspace = WorkspaceId::parse(scenario.workspace.clone())?;
    let repository = PgControlRepository::open(pg, workspace)?;
    let endpoint = Channel::from_shared(scenario.endpoint)?
        .tls_config(
            ClientTlsConfig::new()
                .ca_certificate(Certificate::from_pem(std::fs::read(scenario.ca_file)?)),
        )?
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10));
    let mut client = GatewayControlClient::new(endpoint.connect().await?);
    let mut snapshots = BTreeMap::<String, Value>::new();
    for step in scenario.steps {
        tokio::time::sleep(Duration::from_millis(step.wait_ms)).await;
        if let Some(revision) = step.wait_for_target_revision {
            let deadline =
                tokio::time::Instant::now() + Duration::from_millis(step.publication_timeout_ms);
            loop {
                let reader = repository.clone();
                let window = scenario.contact_window_ms;
                let rows = tokio::task::spawn_blocking(move || reader.list_sync_instances(window))
                    .await??;
                let ready = !rows.is_empty()
                    && rows.iter().all(|row| row.target_revision == Some(revision));
                if ready {
                    break;
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err("timed out waiting for committed target revision".into());
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }
        let mut observation = json!({"step": step.name});
        if let Some(path) = step.request_file {
            let bytes = std::fs::read(path)?;
            let request = SyncConfigRequest::decode(bytes.as_slice())?;
            let expected_workspace = if step.name == "cross_workspace_rejected" {
                request.workspace_id != scenario.workspace
            } else {
                request.workspace_id == scenario.workspace
            };
            if !expected_workspace {
                return Err("request workspace does not match its acceptance case".into());
            }
            observation["request_workspace"] = json!(request.workspace_id);
            observation["submitted_confirmation_revision"] = json!(
                request
                    .confirmed_version
                    .as_ref()
                    .map(|version| version.bundle_revision)
            );
            observation["submitted_confirmation_epoch"] = json!(
                request
                    .confirmed_version
                    .as_ref()
                    .map(|version| &version.control_epoch)
            );
            let token_path = step
                .bearer_token_file
                .ok_or("request requires bearer token file")?;
            let token = std::fs::read_to_string(token_path)?;
            let identity = request
                .instance
                .as_ref()
                .ok_or("request identity required")?;
            observation["pod_name"] = json!(identity.pod_name);
            observation["pod_uid"] = json!(identity.pod_uid);
            observation["process_epoch"] = json!(identity.process_epoch);
            let mut call = Request::new(request);
            call.metadata_mut()
                .insert("authorization", format!("Bearer {}", token.trim()).parse()?);
            let (code, target) = match client.sync_config(call).await {
                Ok(response) => {
                    let target = response.into_inner().target_version.map(|version| {
                        json!({
                            "control_epoch": version.control_epoch,
                            "bundle_revision": version.bundle_revision,
                        })
                    });
                    ("Ok".to_owned(), target)
                }
                Err(status) => (format!("{:?}", status.code()), None),
            };
            if step.expected_code.as_deref() != Some(code.as_str()) {
                return Err(
                    format!("step {} returned unexpected RPC code {code}", step.name).into(),
                );
            }
            observation["rpc_code"] = json!(code);
            observation["target"] = json!(target);
        } else if step.bearer_token_file.is_some() || step.expected_code.is_some() {
            return Err("query-only step cannot contain RPC fields".into());
        }
        let reader = repository.clone();
        let window = scenario.contact_window_ms;
        let rows =
            tokio::task::spawn_blocking(move || reader.list_sync_instances(window)).await??;
        let rows = serde_json::to_value(rows)?;
        observation["rows"] = rows.clone();
        println!("{}", serde_json::to_string(&observation)?);
        assert_rows(&rows, &step.expected_rows)
            .map_err(|error| format!("step {} query mismatch: {error}", step.name))?;
        if let Some(previous) = step.same_rows_as {
            let prior = snapshots.get(&previous).ok_or("unknown prior step")?;
            if &rows != prior {
                return Err(format!("step {} changed rows from {previous}", step.name).into());
            }
        }
        if let Some(previous) = step.preserve_progress_from {
            let prior = snapshots.get(&previous).ok_or("unknown prior step")?;
            if progress(&rows)? != progress(prior)? {
                return Err(format!("step {} changed progress from {previous}", step.name).into());
            }
        }
        if snapshots.insert(step.name, rows).is_some() {
            return Err("step names must be unique".into());
        }
    }
    Ok(())
}

fn progress(rows: &Value) -> Result<Vec<Value>, &'static str> {
    rows.as_array()
        .ok_or("query result must be an array")?
        .iter()
        .map(|row| {
            let mut progress = serde_json::Map::new();
            for field in [
                "namespace",
                "service_account",
                "pod_name",
                "pod_uid",
                "process_epoch",
                "confirmed_revision",
                "last_contact_at_ms",
                "delivered_through",
                "cleared_through",
            ] {
                progress.insert(
                    field.to_owned(),
                    row.get(field).ok_or("missing progress field")?.clone(),
                );
            }
            Ok(Value::Object(progress))
        })
        .collect()
}

// Expected objects select fields to assert. Arrays still require exact length/order.
// This permits server-clock fields to be observed while tests assert stable identity.
fn assert_rows(actual: &Value, expected: &Value) -> Result<(), &'static str> {
    match (actual, expected) {
        (Value::Array(actual), Value::Array(expected)) if actual.len() == expected.len() => {
            for (actual, expected) in actual.iter().zip(expected) {
                assert_rows(actual, expected)?;
            }
            Ok(())
        }
        (Value::Object(actual), Value::Object(expected)) => {
            for (key, expected) in expected {
                assert_rows(actual.get(key).ok_or("missing expected field")?, expected)?;
            }
            Ok(())
        }
        _ if actual == expected => Ok(()),
        _ => Err("unexpected value"),
    }
}
