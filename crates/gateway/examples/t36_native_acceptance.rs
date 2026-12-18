//! Native QA launcher: real HTTP/Sync/Tier1 and real management Tier2 transport.
//! Only confirmed Content sends may wait on an owned external gate. No ACK is invented.
//!
//! Build this exact committed source with the managed validation runner, example
//! `t36_native_acceptance` and the same `e2e-test-control` feature as the fixture
//! Gateway. This is an acceptance assembly around a supported public seam, not
//! a new product CLI or a substitute receiver. It creates no PG/schema/grant.
//!
//! Run the archived executable with one private JSON config matching `Config`
//! below. All paths are absolute; it contains identities/paths, never secret bytes.
//! Current lab provider URLs require the SAME existing transport-only
//! `HIROUTE_E2E_DIAL_CONFIG` with the e2e-test-control build feature as normal CLI.
//! It supplies loopback addresses/fixture CA while preserving authority/SNI.
//! `test_control=None` does not disable this independent TargetResolver path;
//! no test-control listener, fake publication or adjustable clock is enabled.
//! Precreate private canonical WAL/Content/Replay/diagnostics directories, set
//! only the owned `HIROUTE_REPLAY_ROOT` (other Replay settings stay default), and
//! create control JSON `{"hold_content":false}`. Atomically replace that file to
//! hold/resume Content only. Lifecycle/Sync/Tier1 keep their normal real channel.
//! Management/Sync keep their normal5s defaults; Tier2 keeps the selected5s
//! baseline (a required native CLI value). The public launcher owns all limits.
//!
//! The controller owns the bounded load: deterministic distinct64KiB logical
//! blocks (request/chunk indices), total input<=1GiB, initial concurrency1 and
//! maximum4 only after each prior batch has complete Tier1 receipts. Stop on
//! the first real cap/refusal; never adjust a limit to manufacture512MiB. Record
//! real supplier counts, complete foreground bytes and public PG effects. No
//! request generator or model call runs automatically in this executable.
//!
//! Monitor samples are100ms; `/bin/ps` RSS/cumulative process CPU samples are1s.
//! RSS peak is sampled, not a whole-process bound. Existing info-level
//! `request_timing_summary` provides local/wait foreground partitions and
//! separately asynchronous work after drain. The external controller records
//! complete client duration; do not subtract gate waiting from model time.
//! Audit records carry original fixture identity/source/digest and outcomes,
//! never raw body/credentials/HMAC bytes/marker text. Configure only synthetic privacy sentinels;
//! optional chunk decoding is skipped entirely during ordinary pressure.
//! Nonzero observer failures invalidate QA but cannot alter transport feedback.
//! SIGKILL leaves no final observer record: preserve prior evidence and original
//! producer registration, and report unknown tails without guessed counts.
#![forbid(unsafe_code)]

use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD};
use hiroute_control_protocol::v1::{BundleVersion, InstanceIdentity};
use hiroute_diagnostics::{
    DiagnosticLevel,
    event::ProcessRole,
    record::Component,
    runtime::{DiagnosticRuntime, RuntimeConfig},
};
use hiroute_domain::WorkspaceId;
use hiroute_gateway::{
    replay::ReplayConfig,
    server::{
        GatewayLaunchIdentity, GatewayLauncher,
        core_runtime::observation::{
            ObservationFeedbackIdentityV1,
            tier2::{Tier2Feedback, Tier2ProducerRun, Tier2ReportPort, Tier2Unavailable},
            wal::{Tier1Wal, reporter::ReportGeneration},
        },
        remote::{
            RemoteSyncOptions, Tier2SenderMonitor, Tier2SenderOptions, channel::ManagementChannel,
        },
    },
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

type Failure = Box<dyn std::error::Error + Send + Sync>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    listen: SocketAddr,
    management_origin: String,
    management_ca_file: PathBuf,
    projected_token_file: PathBuf,
    workspace: String,
    namespace: String,
    service_account: String,
    pod_name: String,
    pod_uid: String,
    wal_directory: PathBuf,
    content_directory: PathBuf,
    capture_content: bool,
    control_file: PathBuf,
    audit_file: PathBuf,
    diagnostics_directory: PathBuf,
    #[serde(default)]
    forbidden_test_markers: Vec<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Control {
    hold_content: bool,
}
fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, Failure> {
    let mut bytes = Vec::new();
    hiroute_platform::private_fs::open_regular_file(path)?
        .take(65_537)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 65_536 {
        return Err("QA configuration exceeds 64 KiB".into());
    }
    serde_json::from_slice(&bytes).map_err(|_| "invalid QA configuration".into())
}
struct Audit {
    file: Mutex<File>,
    failed_writes: AtomicU64,
    unclassified: AtomicU64,
    marker_scan_failures: AtomicU64,
    forbidden_hits: AtomicU64,
}
impl Audit {
    fn open(path: &Path) -> Result<Arc<Self>, Failure> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        Ok(Arc::new(Self {
            file: Mutex::new(options.open(path)?),
            failed_writes: AtomicU64::new(0),
            unclassified: AtomicU64::new(0),
            marker_scan_failures: AtomicU64::new(0),
            forbidden_hits: AtomicU64::new(0),
        }))
    }
    fn write(&self, mut value: Value) {
        if let Some(object) = value.as_object_mut() {
            object.insert(
                "at_unix_ns".into(),
                json!(
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_nanos()
                ),
            );
        }
        let result = (|| -> Result<(), Failure> {
            let mut bytes = serde_json::to_vec(&value)?;
            bytes.push(b'\n');
            self.file
                .lock()
                .map_err(|_| "QA audit lock failed")?
                .write_all(&bytes)?;
            Ok(())
        })();
        if result.is_err() {
            self.failed_writes.fetch_add(1, Ordering::Relaxed);
        }
    }
}
#[derive(Deserialize)]
struct Producer<'a> {
    producer_id: &'a str,
    producer_epoch: &'a str,
    stream_id: &'a str,
}
#[derive(Deserialize)]
struct DeclaredLoss {
    first_sequence: u64,
    last_sequence: u64,
}

// Borrow identity/sequence, declared range and optional chunk; skip unknown body fields.
#[derive(Deserialize)]
struct Header<'a> {
    channel: &'a str,
    #[serde(borrow)]
    producer: Producer<'a>,
    sequence: u64,
    event_id: &'a str,
    #[serde(default)]
    loss_watermark: Option<DeclaredLoss>,
    #[serde(default, borrow)]
    canonical_bytes_base64: Option<&'a str>,
}

fn classified_channel(
    accepted: &[(InstanceIdentity, ObservationFeedbackIdentityV1)],
    instance: &InstanceIdentity,
    header: &Header<'_>,
) -> Option<&'static str> {
    if !accepted.iter().any(|(owner, stream)| {
        owner == instance
            && stream.channel == header.channel
            && stream.producer_id == header.producer.producer_id
            && stream.producer_epoch == header.producer.producer_epoch
            && stream.stream_id == header.producer.stream_id
    }) {
        return None;
    }
    match header.channel {
        "conversation_content" => Some("conversation_content"),
        "lifecycle" => Some("lifecycle"),
        _ => None,
    }
}
fn contains(bytes: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && bytes.windows(needle.len()).any(|part| part == needle)
}
fn marker_hits(payload: &[u8], header: &Header<'_>, markers: &[String]) -> Result<Vec<usize>, ()> {
    if markers.is_empty() {
        return Ok(Vec::new());
    }
    // Observer-only bound for current 64 KiB semantic chunks. An incomplete audit
    // invalidates QA; it never refuses or alters the original transport.
    let decoded = match header.canonical_bytes_base64 {
        Some(encoded) if encoded.len() <= 90_000 => Some(STANDARD.decode(encoded).map_err(|_| ())?),
        Some(_) => return Err(()),
        None => None,
    };
    Ok(markers
        .iter()
        .enumerate()
        .filter_map(|(index, marker)| {
            (contains(payload, marker.as_bytes())
                || contains(payload, STANDARD.encode(marker.as_bytes()).as_bytes())
                || decoded
                    .as_ref()
                    .is_some_and(|bytes| contains(bytes, marker.as_bytes())))
            .then_some(index)
        })
        .collect())
}
fn source(version: &BundleVersion) -> Value {
    json!({"workspace_id": version.workspace_id, "control_epoch": version.control_epoch,
        "bundle_revision": version.bundle_revision, "bundle_sha256": version.bundle_sha256})
}
struct Attempt {
    audit: Arc<Audit>,
    metadata: Value,
    started: Instant,
    wait_ns: u128,
    delegated: bool,
    finished: bool,
}
impl Attempt {
    fn finish(mut self, result: &Result<Tier2Feedback, Tier2Unavailable>) {
        let outcome = match result {
            Ok(Ok(ack)) => json!({"kind":"ack", "contiguous":ack.highest_contiguous_sequence,
                "accounted":ack.highest_accounted_sequence}),
            Ok(Err(nack)) => json!({"kind":"nack", "retryable":nack.retryable,
                "expected_sequence":nack.expected_sequence}),
            Err(_) => json!({"kind":"unavailable"}),
        };
        self.metadata["phase"] = json!("outcome");
        self.metadata["outcome"] = outcome;
        self.metadata["elapsed_ns"] = json!(self.started.elapsed().as_nanos());
        self.metadata["gate_wait_ns"] = json!(self.wait_ns);
        self.audit.write(self.metadata.clone());
        self.finished = true;
    }
}
impl Drop for Attempt {
    fn drop(&mut self) {
        if !self.finished {
            self.metadata["phase"] = json!("cancelled");
            self.metadata["delegated"] = json!(self.delegated);
            self.metadata["elapsed_ns"] = json!(self.started.elapsed().as_nanos());
            self.metadata["gate_wait_ns"] = json!(if self.delegated {
                self.wait_ns
            } else {
                self.started.elapsed().as_nanos()
            });
            self.audit.write(self.metadata.clone());
        }
    }
}
struct Port {
    real: ManagementChannel,
    accepted: Mutex<Vec<(InstanceIdentity, ObservationFeedbackIdentityV1)>>,
    hold_content: Arc<AtomicBool>,
    audit: Arc<Audit>,
    markers: Vec<String>,
}
#[async_trait]
impl Tier2ReportPort for Port {
    async fn announce(
        &self,
        instance: &InstanceIdentity,
        generation: &ReportGeneration,
        run: &Tier2ProducerRun,
    ) -> Result<(), Tier2Unavailable> {
        let result = self.real.announce(instance, generation, run).await;
        if result.is_ok() {
            let mut accepted = self.accepted.lock().expect("QA identity lock");
            for stream in &run.streams {
                if !accepted
                    .iter()
                    .any(|(owner, prior)| owner == instance && prior == stream)
                {
                    accepted.push((instance.clone(), stream.clone()));
                }
            }
        }
        self.audit
            .write(json!({"phase":"announce", "confirmed":result.is_ok(),
            "source":source(&run.anchor), "streams":run.streams, "recovery":run.recovery,
            "process_epoch":instance.process_epoch}));
        result
    }

    async fn send(
        &self,
        instance: &InstanceIdentity,
        version: &BundleVersion,
        payload: &[u8],
    ) -> Result<Tier2Feedback, Tier2Unavailable> {
        let header = serde_json::from_slice::<Header<'_>>(payload);
        let mut metadata = json!({"phase":"submit", "source":source(version),
            "payload_bytes":payload.len(), "payload_sha256":format!("{:x}",Sha256::digest(payload))});
        let channel = if let Ok(header) = &header {
            let channel = classified_channel(
                &self.accepted.lock().expect("QA identity lock"),
                instance,
                header,
            );
            metadata["channel"] = json!(channel);
            metadata["producer"] = json!({"producer_id":header.producer.producer_id,
                "producer_epoch":header.producer.producer_epoch,"stream_id":header.producer.stream_id});
            metadata["sequence"] = json!(header.sequence);
            metadata["event_id"] = json!(header.event_id);
            metadata["declared_loss_range"] = json!(
                header
                    .loss_watermark
                    .as_ref()
                    .map(|loss| [loss.first_sequence, loss.last_sequence])
            );
            match marker_hits(payload, header, &self.markers) {
                Ok(hits) => {
                    self.audit
                        .forbidden_hits
                        .fetch_add(hits.len() as u64, Ordering::Relaxed);
                    metadata["forbidden_test_marker_indexes"] = json!(hits);
                }
                Err(()) => {
                    self.audit
                        .marker_scan_failures
                        .fetch_add(1, Ordering::Relaxed);
                }
            }
            channel
        } else {
            None
        };
        if channel.is_none() {
            self.audit.unclassified.fetch_add(1, Ordering::Relaxed);
        }
        self.audit.write(metadata.clone());
        let mut attempt = Attempt {
            audit: self.audit.clone(),
            metadata,
            started: Instant::now(),
            wait_ns: 0,
            delegated: false,
            finished: false,
        };
        let mut held = false;
        while channel == Some("conversation_content") && self.hold_content.load(Ordering::Acquire) {
            held = true;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        attempt.wait_ns = if held {
            attempt.started.elapsed().as_nanos()
        } else {
            0
        };
        attempt.delegated = true;
        let result = self.real.send(instance, version, payload).await;
        attempt.finish(&result);
        result
    }
}
fn cpu_seconds(text: &str) -> Option<f64> {
    let (days, clock) = text.split_once('-').map_or(Some((0.0, text)), |(d, c)| {
        Some((d.parse::<f64>().ok()?, c))
    })?;
    let total = clock.split(':').try_fold(0.0, |total, part| {
        Some(total * 60.0 + part.parse::<f64>().ok()?)
    })? + days * 86_400.0;
    (total.is_finite() && total >= 0.0).then_some(total)
}
fn process_usage() -> Option<Value> {
    let output = Command::new("/bin/ps")
        .args([
            "-p",
            &std::process::id().to_string(),
            "-o",
            "rss=",
            "-o",
            "time=",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = std::str::from_utf8(&output.stdout).ok()?;
    let mut fields = text.split_whitespace();
    let rss_bytes = fields.next()?.parse::<u64>().ok()?.checked_mul(1024)?;
    let cpu = cpu_seconds(fields.next()?)?;
    Some(json!({"rss_bytes":rss_bytes,"cumulative_cpu_seconds":cpu}))
}

fn observe(
    monitor: Tier2SenderMonitor,
    control: PathBuf,
    hold: Arc<AtomicBool>,
    audit: Arc<Audit>,
    stopped: Arc<AtomicBool>,
) -> bool {
    let started = Instant::now();
    let mut control_failures = 0_u64;
    let mut os_failures = 0_u64;
    let mut os = None;
    let mut os_at = Instant::now() - Duration::from_secs(1);
    let mut rss_peak = 0_u64;
    while !stopped.load(Ordering::Acquire) {
        match read_json::<Control>(&control) {
            Ok(next) => hold.store(next.hold_content, Ordering::Release),
            Err(_) => control_failures += 1,
        }
        if os_at.elapsed() >= Duration::from_secs(1) {
            os = process_usage();
            if let Some(sample) = &os {
                rss_peak = rss_peak.max(sample["rss_bytes"].as_u64().unwrap());
            } else {
                os_failures += 1;
            }
            os_at = Instant::now();
        }
        audit.write(json!({"phase":"resources", "elapsed_ns":started.elapsed().as_nanos(),
            "content":monitor.content_resources(), "retired_without_feedback":monitor.retired_without_feedback(),
            "hold_content":hold.load(Ordering::Acquire), "os":os,
            "rss_sampled_peak_bytes":rss_peak, "control_read_failures":control_failures,
            "os_sample_failures":os_failures, "audit_write_failures":audit.failed_writes.load(Ordering::Relaxed),
            "unclassified_records":audit.unclassified.load(Ordering::Relaxed),
            "marker_scan_failures":audit.marker_scan_failures.load(Ordering::Relaxed),
            "forbidden_test_marker_hits":audit.forbidden_hits.load(Ordering::Relaxed)}));
        std::thread::sleep(Duration::from_millis(100));
    }
    // Main sets stopped only after serve/drain returns; include that final CPU tail.
    let final_os = process_usage();
    if let Some(sample) = &final_os {
        rss_peak = rss_peak.max(sample["rss_bytes"].as_u64().unwrap());
    } else {
        os_failures += 1;
    }
    audit.write(
        json!({"phase":"observer_stopped", "content":monitor.content_resources(),
        "retired_without_feedback":monitor.retired_without_feedback(),
        "control_read_failures":control_failures,"os_sample_failures":os_failures,
        "os_after_serve":final_os,"rss_sampled_peak_bytes":rss_peak}),
    );
    control_failures == 0 && os_failures == 0
}

fn main() -> Result<(), Failure> {
    if !cfg!(unix) {
        return Err("native QA launcher requires Unix".into());
    }
    let config: Config = read_json(Path::new(
        &std::env::args_os()
            .nth(1)
            .ok_or("expected private QA config")?,
    ))?;
    if !config.listen.ip().is_loopback() || config.listen.port() == 0 {
        return Err("native QA listener must be loopback".into());
    }
    for name in [
        "HIROUTE_MODEL_CONNECT_TIMEOUT_MS",
        "HIROUTE_E2E_ATTEMPT_TIMEOUT_MS",
    ] {
        if std::env::var_os(name).is_some() {
            return Err("QA does not override production request timeouts".into());
        }
    }
    let dial_map_present = std::env::var_os("HIROUTE_E2E_DIAL_CONFIG").is_some();
    if dial_map_present && !cfg!(feature = "e2e-test-control") {
        return Err("normal controlled dial mapping requires e2e-test-control".into());
    }
    if std::env::var_os("HIROUTE_REPLAY_ROOT").is_none() {
        return Err("set the owned HIROUTE_REPLAY_ROOT explicitly".into());
    }
    let replay = ReplayConfig::from_environment()?;
    let defaults = ReplayConfig::production_default();
    if replay.memory_threshold_bytes != defaults.memory_threshold_bytes
        || replay.record_bytes != defaults.record_bytes
        || replay.orphan_ttl != defaults.orphan_ttl
    {
        return Err("QA does not override production Replay limits".into());
    }
    let audit_parent = config
        .audit_file
        .parent()
        .ok_or("QA audit parent required")?
        .canonicalize()?;
    let audit_path = audit_parent.join(
        config
            .audit_file
            .file_name()
            .ok_or("QA audit filename required")?,
    );
    let diagnostics_root = config.diagnostics_directory.canonicalize()?;
    let control_path = config.control_file.canonicalize()?;
    if diagnostics_root != config.diagnostics_directory
        || control_path != config.control_file
        || audit_path.starts_with(&diagnostics_root)
    {
        return Err("use separate canonical QA control/audit/diagnostics paths".into());
    }
    for root in [
        &config.wal_directory,
        &config.content_directory,
        &replay.root,
    ] {
        if root.canonicalize()? != *root
            || audit_path.starts_with(root)
            || control_path.starts_with(root)
            || diagnostics_root.starts_with(root)
            || root.starts_with(&diagnostics_root)
        {
            return Err("precreate canonical owned roots; keep QA audit outside storage".into());
        }
    }
    if config.forbidden_test_markers.len() > 8
        || config
            .forbidden_test_markers
            .iter()
            .any(|m| m.is_empty() || m.len() > 256)
    {
        return Err("use at most eight nonempty bounded synthetic test markers".into());
    }
    let initial: Control = read_json(&config.control_file)?;
    let hold = Arc::new(AtomicBool::new(initial.hold_content));
    let audit = Audit::open(&audit_path)?;
    let channel = ManagementChannel::new(
        config.management_origin.parse()?,
        config.management_ca_file,
        config.projected_token_file,
        Duration::from_secs(5),
    )?;
    let port = Arc::new(Port {
        real: channel.clone(),
        accepted: Mutex::new(Vec::new()),
        hold_content: hold.clone(),
        audit: audit.clone(),
        markers: config.forbidden_test_markers,
    });
    let wal = Tier1Wal::open_isolated(&config.wal_directory, &replay.root)?;
    let (launcher, monitor) = GatewayLauncher::standalone_control_plane_with_tier2(
        config.listen,
        GatewayLaunchIdentity::from_environment()?,
        RemoteSyncOptions {
            channel,
            workspace: WorkspaceId::parse(&config.workspace)?,
            instance: InstanceIdentity {
                namespace: config.namespace,
                service_account: config.service_account,
                pod_name: config.pod_name,
                pod_uid: config.pod_uid,
                ..Default::default()
            },
            interval: Duration::from_secs(5),
        },
        wal,
        None,
        Tier2SenderOptions {
            content_directory: config.content_directory,
            capture_content: config.capture_content,
            managed_capture: false,
            rpc_timeout: Duration::from_secs(5),
            port,
        },
        #[cfg(feature = "e2e-test-control")]
        None,
    )?;
    // The existing info diagnostics partition local foreground and external waits;
    // summaries close after their asynchronous observation work also finishes.
    let diagnostics = DiagnosticRuntime::start(RuntimeConfig {
        root: diagnostics_root,
        role: ProcessRole::Daemon,
        component: Component::Gateway,
        parent_session_id: None,
        level_override: Some(DiagnosticLevel::Info),
    });
    let launcher = launcher.with_diagnostics(diagnostics.port());
    audit.write(json!({"phase":"started", "pid":std::process::id(),
        "source_revision":option_env!("HIROUTE_BUILD_SOURCE_SHA"),
        "capture_content":config.capture_content, "normal_dial_map_present":dial_map_present,
        "replay_root":replay.root,
        "wal_root":config.wal_directory, "audit_scope":"QA metadata only; never raw body/credentials/HMAC bytes"}));
    let stopped = Arc::new(AtomicBool::new(false));
    let done = stopped.clone();
    let observer_audit = audit.clone();
    let watcher = std::thread::spawn(move || {
        observe(monitor, config.control_file, hold, observer_audit, done)
    });
    let result = launcher.serve();
    stopped.store(true, Ordering::Release);
    let observer_ok = watcher.join().map_err(|_| "QA observer panicked")?;
    diagnostics.shutdown();
    audit.write(json!({"phase":"stopped", "serve_ok":result.is_ok()}));
    result?;
    if !observer_ok
        || audit.failed_writes.load(Ordering::Relaxed) != 0
        || audit.unclassified.load(Ordering::Relaxed) != 0
        || audit.marker_scan_failures.load(Ordering::Relaxed) != 0
        || audit.forbidden_hits.load(Ordering::Relaxed) != 0
    {
        return Err("QA observation evidence incomplete".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn envelope(chunk: Option<&str>) -> Vec<u8> {
        serde_json::to_vec(&json!({"channel":"conversation_content", "producer":{
            "producer_id":"p", "producer_epoch":"e", "stream_id":"s"},
            "sequence":1,"event_id":"event", "canonical_bytes_base64":chunk,
            "ignored_body":{"text":"not retained by the header"}}))
        .unwrap()
    }
    #[test]
    fn header_is_borrowed_and_only_confirmed_content_is_held() {
        let payload = envelope(None);
        let header: Header<'_> = serde_json::from_slice(&payload).unwrap();
        let pointer = header.channel.as_ptr() as usize;
        assert!(
            (payload.as_ptr() as usize..payload.as_ptr() as usize + payload.len())
                .contains(&pointer)
        );
        let instance = InstanceIdentity::default();
        let stream = ObservationFeedbackIdentityV1 {
            channel: "conversation_content".into(),
            producer_id: "p".into(),
            producer_epoch: "e".into(),
            stream_id: "s".into(),
        };
        let accepted = vec![(instance.clone(), stream)];
        assert_eq!(
            classified_channel(&accepted, &instance, &header),
            Some("conversation_content")
        );
        assert!(classified_channel(&[], &instance, &header).is_none());
        let mut other = instance.clone();
        other.process_epoch = "other-process".into();
        assert!(classified_channel(&accepted, &other, &header).is_none());
        let mut lifecycle: Value = serde_json::from_slice(&payload).unwrap();
        lifecycle["channel"] = json!("lifecycle");
        let lifecycle = serde_json::to_vec(&lifecycle).unwrap();
        let header: Header<'_> = serde_json::from_slice(&lifecycle).unwrap();
        let stream = ObservationFeedbackIdentityV1 {
            channel: "lifecycle".into(),
            producer_id: "p".into(),
            producer_epoch: "e".into(),
            stream_id: "s".into(),
        };
        assert_eq!(
            classified_channel(&[(instance.clone(), stream)], &instance, &header),
            Some("lifecycle")
        );
    }
    #[test]
    fn opaque_marker_is_detected_inside_a_misaligned_base64_chunk() {
        let payload = envelope(Some(&STANDARD.encode(b"abF43_OPAQUE_TESTz")));
        let header: Header<'_> = serde_json::from_slice(&payload).unwrap();
        assert_eq!(
            marker_hits(&payload, &header, &["F43_OPAQUE_TEST".into()]).unwrap(),
            vec![0]
        );
        assert!(marker_hits(&payload, &header, &[]).unwrap().is_empty());
    }
    #[test]
    fn cpu_clock_keeps_days_hours_and_fractional_seconds() {
        assert_eq!(cpu_seconds("01:02:03.50"), Some(3723.5));
        assert_eq!(cpu_seconds("2-01:02:03"), Some(176523.0));
        assert!(cpu_seconds("invalid").is_none());
    }
}
