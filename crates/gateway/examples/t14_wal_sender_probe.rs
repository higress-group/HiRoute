//! Component probe only: production WAL/reporter, explicitly injected authority
//! and test framed transport. Does not implement the T10 workload RPC assembly.
#[allow(dead_code)] // The companion receiver uses the other half of this fixture codec.
#[path = "t14_wal_wire/mod.rs"]
mod wire;
use async_trait::async_trait;
use hiroute_control_protocol::v1::{
    InstanceIdentity, ReportUsageBatchRequest, ReportUsageBatchResponse,
};
use hiroute_gateway::server::core_runtime::observation::wal::{
    Tier1Wal,
    reporter::{ReportGeneration, ReportUnavailable, UsageReportPort, run_reporter},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};
use tokio::net::TcpStream;
use tokio::sync::watch;

#[derive(Deserialize)]
struct Config {
    wal_root: PathBuf,
    endpoint: SocketAddr,
    control: PathBuf,
    trace: PathBuf,
    process_epoch: String,
}
#[derive(Deserialize)]
struct Generation {
    workspace_id: String,
    control_epoch: String,
}
#[derive(Deserialize)]
struct Control {
    generation: Option<Generation>,
    #[serde(default)]
    stop: bool,
}
fn control(path: &std::path::Path) -> Result<Control, wire::Error> {
    Ok(serde_json::from_slice(&std::fs::read(path)?)?)
}
fn generation(value: &Control) -> Option<ReportGeneration> {
    value.generation.as_ref().map(|v| ReportGeneration {
        workspace_id: v.workspace_id.clone(),
        control_epoch: v.control_epoch.clone(),
    })
}
struct Port {
    endpoint: SocketAddr,
    trace: wire::Trace,
}
#[async_trait]
impl UsageReportPort for Port {
    async fn report_usage_batch(
        &self,
        request: ReportUsageBatchRequest,
    ) -> Result<ReportUsageBatchResponse, ReportUnavailable> {
        let result = async {
            let value = wire::request_value(&request);
            wire::event(&self.trace, "report_attempt", value.clone())?;
            let mut stream = TcpStream::connect(self.endpoint).await?;
            wire::write_frame(&mut stream, &value).await?;
            let value = wire::read_frame(&mut stream).await?;
            wire::event(&self.trace, "report_reply", value.clone())?;
            wire::response(value)
        }
        .await;
        if result.is_err() {
            let _ = wire::event(
                &self.trace,
                "report_unavailable",
                json!({"batch_id":request.batch_id}),
            );
        }
        result.map_err(|_: wire::Error| ReportUnavailable)
    }
}
fn pending(wal: &Tier1Wal) -> Result<Value, wire::Error> {
    let mut rows = Vec::new();
    wal.visit_pending(|records| {
        rows.extend_from_slice(records);
        Ok(())
    })?;
    Ok(serde_json::to_value(rows)?)
}
#[tokio::main]
async fn main() -> Result<(), wire::Error> {
    let config: Config = serde_json::from_slice(&std::fs::read(
        std::env::args_os().nth(1).ok_or("expected probe config")?,
    )?)?;
    if !config.endpoint.ip().is_loopback() {
        return Err("probe endpoint must be loopback".into());
    }
    let trace = wire::trace_file(&config.trace)?;
    let initial = control(&config.control)?;
    let wal = Tier1Wal::open(&config.wal_root)?;
    wire::event(
        &trace,
        "opened",
        json!({"pid":std::process::id(),"registrations":wal.producer_registrations()?,"pending":pending(&wal)?}),
    )?;
    let (send, receive) = watch::channel(generation(&initial));
    let control_path = config.control;
    let worker_trace = trace.clone();
    let watcher = tokio::spawn(async move {
        loop {
            if let Ok(value) = control(&control_path) {
                if value.stop {
                    break;
                }
                let next = generation(&value);
                if *send.borrow() != next {
                    let _ = wire::event(
                        &worker_trace,
                        "scope_changed",
                        json!({"workspace_id":next.as_ref().map(|v|&v.workspace_id),"control_epoch":next.as_ref().map(|v|&v.control_epoch)}),
                    );
                    if send.send(next).is_err() {
                        break;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    let result = run_reporter(
        wal.clone(),
        InstanceIdentity {
            namespace: "owned-component-fixture".into(),
            service_account: "injected-test-authority".into(),
            pod_name: "wal-probe".into(),
            pod_uid: "fixture-volume-owner".into(),
            process_epoch: config.process_epoch,
        },
        receive,
        Arc::new(Port {
            endpoint: config.endpoint,
            trace: trace.clone(),
        }),
    )
    .await;
    watcher.abort();
    wire::event(
        &trace,
        "stopped",
        json!({"ok":result.is_ok(),"pending":pending(&wal)?}),
    )?;
    result?;
    Ok(())
}
