//! Test-only framed JSON for two independent WAL/PG adapter probes.
//! This is not the authenticated T10/T12 production RPC transport.
use hiroute_control_protocol::v1::{
    BundleVersion, DurableWatermark, InstanceIdentity, ReportUsageBatchRequest,
    ReportUsageBatchResponse, UsageRecord,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Trace = Arc<Mutex<File>>;
const MAX_FRAME: usize = 512 * 1024 * 1024;

pub fn trace_file(path: &Path) -> Result<Trace, Error> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    Ok(Arc::new(Mutex::new(options.open(path)?)))
}
pub fn event(trace: &Trace, kind: &str, fields: Value) -> Result<(), Error> {
    let row = json!({"event":kind,"unix_ms":std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?.as_millis(),"fields":fields});
    writeln!(trace.lock().map_err(|_| "trace lock")?, "{row}")?;
    Ok(())
}
pub async fn write_frame(stream: &mut TcpStream, value: &Value) -> Result<(), Error> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() > MAX_FRAME {
        return Err("probe frame too large".into());
    }
    stream.write_u32(bytes.len().try_into()?).await?;
    stream.write_all(&bytes).await?;
    stream.flush().await?;
    Ok(())
}
pub async fn read_frame(stream: &mut TcpStream) -> Result<Value, Error> {
    let length = stream.read_u32().await? as usize;
    if length > MAX_FRAME {
        return Err("probe frame too large".into());
    }
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes).await?;
    Ok(serde_json::from_slice(&bytes)?)
}
pub fn request_value(request: &ReportUsageBatchRequest) -> Value {
    json!({"instance":request.instance.as_ref().map(|i|json!({
        "namespace":i.namespace,"service_account":i.service_account,"pod_name":i.pod_name,
        "pod_uid":i.pod_uid,"process_epoch":i.process_epoch})),
        "control_epoch":request.control_epoch,"batch_id":request.batch_id,
        "records":request.records.iter().map(|r|json!({"producer_epoch":r.producer_epoch,
            "stream":r.stream,"sequence":r.sequence,"event_id":r.event_id,"request_id":r.request_id,
            "bundle_version":r.bundle_version.as_ref().map(|v|json!({"workspace_id":v.workspace_id,
                "control_epoch":v.control_epoch,"bundle_revision":v.bundle_revision,
                "bundle_sha256":v.bundle_sha256})),"envelope_schema":r.envelope_schema,
            "envelope":r.envelope,"envelope_sha256":r.envelope_sha256})).collect::<Vec<_>>()})
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    namespace: String,
    service_account: String,
    pod_name: String,
    pod_uid: String,
    process_epoch: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Version {
    workspace_id: String,
    control_epoch: String,
    bundle_revision: u64,
    bundle_sha256: Vec<u8>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    producer_epoch: String,
    stream: i32,
    sequence: u64,
    event_id: String,
    request_id: String,
    bundle_version: Option<Version>,
    envelope_schema: String,
    envelope: Vec<u8>,
    envelope_sha256: Vec<u8>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    instance: Option<Identity>,
    control_epoch: String,
    batch_id: String,
    records: Vec<Record>,
}
pub fn request(value: Value) -> Result<ReportUsageBatchRequest, Error> {
    let r: Request = serde_json::from_value(value)?;
    Ok(ReportUsageBatchRequest {
        instance: r.instance.map(|i| InstanceIdentity {
            namespace: i.namespace,
            service_account: i.service_account,
            pod_name: i.pod_name,
            pod_uid: i.pod_uid,
            process_epoch: i.process_epoch,
        }),
        control_epoch: r.control_epoch,
        batch_id: r.batch_id,
        records: r
            .records
            .into_iter()
            .map(|r| UsageRecord {
                producer_epoch: r.producer_epoch,
                stream: r.stream,
                sequence: r.sequence,
                event_id: r.event_id,
                request_id: r.request_id,
                bundle_version: r.bundle_version.map(|v| BundleVersion {
                    workspace_id: v.workspace_id,
                    control_epoch: v.control_epoch,
                    bundle_revision: v.bundle_revision,
                    bundle_sha256: v.bundle_sha256,
                }),
                envelope_schema: r.envelope_schema,
                envelope: r.envelope,
                envelope_sha256: r.envelope_sha256,
            })
            .collect(),
    })
}
pub fn response_value(r: &ReportUsageBatchResponse) -> Value {
    json!({"control_epoch":r.control_epoch,"batch_id":r.batch_id,"committed":r.committed.iter()
        .map(|m|json!({"producer_epoch":m.producer_epoch,"stream":m.stream,"through_sequence":m.through_sequence}))
        .collect::<Vec<_>>()})
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Mark {
    producer_epoch: String,
    stream: i32,
    through_sequence: u64,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Response {
    control_epoch: String,
    batch_id: String,
    committed: Vec<Mark>,
}
pub fn response(value: Value) -> Result<ReportUsageBatchResponse, Error> {
    let r: Response = serde_json::from_value(value)?;
    Ok(ReportUsageBatchResponse {
        control_epoch: r.control_epoch,
        batch_id: r.batch_id,
        committed: r
            .committed
            .into_iter()
            .map(|m| DurableWatermark {
                producer_epoch: m.producer_epoch,
                stream: m.stream,
                through_sequence: m.through_sequence,
            })
            .collect(),
    })
}
