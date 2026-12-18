//! Explicitly unprivileged test transport around the real PG batch adapter.
//! Operator-supplied scope is fixture authority; this is not T12 authentication.
#[allow(dead_code)] // The sender uses the complementary fixture codec functions.
#[path = "../../gateway/examples/t14_wal_wire/mod.rs"]
mod wire;
use hiroute_management_storage::{PgConfig, PgPool};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::net::{TcpListener, TcpStream};

#[derive(Deserialize)]
struct Config {
    migrate: PathBuf,
    runtime: PathBuf,
    workspace_id: String,
    control_epoch: String,
    listen: SocketAddr,
    ready: PathBuf,
    control: PathBuf,
    trace: PathBuf,
    #[serde(default)]
    query_requests: Vec<String>,
}
#[derive(Default, Deserialize)]
struct Control {
    #[serde(default)]
    mode: String,
    #[serde(default)]
    hold_before: bool,
    #[serde(default)]
    hold_after_commit: bool,
}
fn control(path: &std::path::Path) -> Control {
    std::fs::read(path)
        .ok()
        .and_then(|v| serde_json::from_slice(&v).ok())
        .unwrap_or_default()
}
fn pg_config(path: &std::path::Path) -> Result<PgConfig, wire::Error> {
    Ok(serde_json::from_slice(&std::fs::read(path)?)?)
}
async fn pause(path: &std::path::Path, after: bool) {
    loop {
        let c = control(path);
        if !(if after {
            c.hold_after_commit
        } else {
            c.hold_before
        }) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
struct Receiver {
    pool: PgPool,
    config: Config,
    trace: wire::Trace,
    partial_sent: AtomicBool,
}
async fn serve(mut stream: TcpStream, state: Arc<Receiver>) -> Result<(), wire::Error> {
    let raw = wire::read_frame(&mut stream).await?;
    wire::event(&state.trace, "received", raw.clone())?;
    pause(&state.config.control, false).await;
    // Deterministic partial-ACK boundary: a later batch cannot race ahead of
    // the harness's sender stop/reopen snapshot while this test mode is armed.
    while state.partial_sent.load(Ordering::SeqCst)
        && control(&state.config.control).mode == "partial"
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let request = wire::request(raw)?;
    let mut response = state
        .pool
        .commit_tier1_batch(
            &state.config.workspace_id,
            &state.config.control_epoch,
            &request,
        )
        .await?;
    wire::event(
        &state.trace,
        "pg_committed",
        json!({"request":wire::request_value(&request),"response":wire::response_value(&response)}),
    )?;
    pause(&state.config.control, true).await;
    let mode = control(&state.config.control).mode;
    match mode.as_str() {
        "drop" => {
            wire::event(
                &state.trace,
                "reply_lost_after_commit",
                json!({"batch_id":response.batch_id}),
            )?;
            return Ok(());
        }
        "partial"
            if request.records.len() > 1 && !state.partial_sent.swap(true, Ordering::SeqCst) =>
        {
            for mark in &mut response.committed {
                let mut rows = request
                    .records
                    .iter()
                    .filter(|r| r.producer_epoch == mark.producer_epoch && r.stream == mark.stream)
                    .map(|r| r.sequence)
                    .collect::<Vec<_>>();
                rows.sort_unstable();
                if let Some(sequence) = rows.get(rows.len().saturating_sub(1) / 2) {
                    mark.through_sequence = mark.through_sequence.min(*sequence);
                }
            }
        }
        "wrong_batch" => response.batch_id.push_str("-wrong"),
        "wrong_epoch" => response.control_epoch.push_str("-wrong"),
        "wrong_producer" => {
            if let Some(mark) = response.committed.first_mut() {
                mark.producer_epoch.push_str("-wrong");
            }
        }
        "wrong_stream" => {
            if let Some(mark) = response.committed.first_mut() {
                mark.stream = 99;
            }
        }
        "duplicate" => {
            if let Some(mark) = response.committed.first().cloned() {
                response.committed.push(mark);
            }
        }
        "overshoot" => {
            if let Some(mark) = response.committed.first_mut() {
                mark.through_sequence = u64::MAX;
            }
        }
        "empty" => response.committed.clear(),
        _ => {}
    }
    let reply = wire::response_value(&response);
    wire::event(&state.trace, "reply", reply.clone())?;
    wire::write_frame(&mut stream, &reply).await?;
    Ok(())
}
#[tokio::main]
async fn main() -> Result<(), wire::Error> {
    let config: Config = serde_json::from_slice(&std::fs::read(
        std::env::args_os()
            .nth(1)
            .ok_or("expected receiver config")?,
    )?)?;
    if !config.listen.ip().is_loopback() {
        return Err("probe listener must be loopback".into());
    }
    let pool = PgPool::open(pg_config(&config.runtime)?).await?;
    if !config.query_requests.is_empty() {
        let mut result = Vec::new();
        for id in &config.query_requests {
            result.push(json!({"request_id":id,"records":pool.tier1_request_records(&config.workspace_id,&config.control_epoch,id).await?.len(),
            "billing":pool.tier1_request_billing(&config.workspace_id,&config.control_epoch,id).await?}));
        }
        println!("{}", serde_json::to_string(&result)?);
        return Ok(());
    }
    let migration = PgPool::open(pg_config(&config.migrate)?).await?;
    migration.bootstrap("hiroute_runtime").await?;
    migration.install_tier1_schema().await?;
    let listener = TcpListener::bind(config.listen).await?;
    let address = listener.local_addr()?;
    let trace = wire::trace_file(&config.trace)?;
    wire::event(
        &trace,
        "receiver_started",
        json!({"pid":std::process::id(),"address":address,"authority":"explicit component fixture; no production authentication"}),
    )?;
    std::fs::write(
        &config.ready,
        serde_json::to_vec(&json!({"address":address,"pid":std::process::id()}))?,
    )?;
    let state = Arc::new(Receiver {
        pool,
        config,
        trace,
        partial_sent: AtomicBool::new(false),
    });
    loop {
        let (stream, _) = listener.accept().await?;
        let state = state.clone();
        tokio::spawn(async move {
            if serve(stream, state.clone()).await.is_err() {
                let _ = wire::event(&state.trace, "connection_failed", Value::Null);
            }
        });
    }
}
