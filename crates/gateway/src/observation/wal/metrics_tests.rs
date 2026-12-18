use super::super::tests::PrivateWalRoot;
use super::*;
use base64::Engine;
use serde_json::json;
use std::collections::BTreeSet;

fn record(sequence: u64) -> WalRecord {
    let event = format!("event-{sequence}");
    let envelope = serde_json::to_vec(&json!({
        "workspace_id":"workspace", "request_id":"private-request", "task_id":"task", "run_id":"run",
        "producer_epoch":"private-epoch", "source_event_id":event,
        "plan_id":"plan", "plan_revision":"1", "publication_ref":"publication",
        "harness_id":"test", "protocol_kind":"responses"
    })).unwrap();
    WalRecord {
        identity: ObservationFeedbackIdentityV1 {
            channel: "run_relation".into(),
            producer_id: "private-producer".into(),
            producer_epoch: "private-epoch".into(),
            stream_id: "private-stream".into(),
        },
        sequence,
        event_id: event,
        request_id: Some("private-request".into()),
        bundle_version: Some(WalBundleVersion {
            workspace_id: "workspace".into(),
            control_epoch: "control".into(),
            bundle_revision: 1,
            bundle_sha256: vec![1; 32],
        }),
        envelope_schema: "hiroute.domain.run-observation-link/v1".into(),
        envelope_sha256: digest(&envelope),
        envelope_base64: base64::engine::general_purpose::STANDARD.encode(envelope),
        gap: false,
    }
}

fn value(text: &str, name: &str) -> f64 {
    text.lines()
        .find_map(|line| line.strip_prefix(&format!("{name} ")))
        .unwrap()
        .parse()
        .unwrap()
}

fn recover(wal: &Arc<Tier1Wal>) {
    wal.metrics.enabled.store(true, Ordering::Relaxed);
    wal.metrics.begin_scan();
    wal.metrics.finish_scan(scan(&Arc::downgrade(wal)));
}

#[test]
fn restored_partial_ack_counts_only_unconfirmed_rows_and_keeps_segment_bytes() {
    let root = PrivateWalRoot::new();
    let wal = Tier1Wal::open(root.path()).unwrap();
    wal.write_segment(vec![record(1), record(2), record(3)])
        .unwrap();
    let path = wal.pending_segments().unwrap().remove(0);
    let bytes = fs::metadata(&path).unwrap().len() as f64;
    let sent = wal.read_segment(&path).unwrap();
    wal.acknowledge_segment(&sent, &BTreeSet::from([0]))
        .unwrap();
    drop(wal);
    let wal = Tier1Wal::open(root.path()).unwrap();
    recover(&wal);
    let text = wal.metrics.render_prometheus();
    assert_eq!(value(&text, "hiroute_wal_pending_records"), 2.0);
    assert_eq!(value(&text, "hiroute_wal_pending_segments"), 1.0);
    assert_eq!(value(&text, "hiroute_wal_pending_bytes"), bytes);
    assert!(value(&text, "hiroute_wal_oldest_pending_seconds") >= 0.0);
    let sent = wal.read_segment(&path).unwrap();
    wal.acknowledge_segment(&sent, &BTreeSet::from([0]))
        .unwrap();
    assert_eq!(
        value(
            &wal.metrics.render_prometheus(),
            "hiroute_wal_pending_records"
        ),
        2.0
    );
    assert_eq!(
        value(
            &wal.metrics.render_prometheus(),
            "hiroute_wal_last_ack_timestamp_seconds"
        ),
        0.0
    );
    wal.acknowledge_segment(&sent, &BTreeSet::from([1]))
        .unwrap();
    assert_eq!(
        value(
            &wal.metrics.render_prometheus(),
            "hiroute_wal_pending_records"
        ),
        1.0
    );
    assert!(
        value(
            &wal.metrics.render_prometheus(),
            "hiroute_wal_last_ack_timestamp_seconds"
        ) > 0.0
    );
    wal.acknowledge_segment(&sent, &BTreeSet::from([2]))
        .unwrap();
    let text = wal.metrics.render_prometheus();
    assert_eq!(value(&text, "hiroute_wal_pending_records"), 0.0);
    assert_eq!(value(&text, "hiroute_wal_pending_segments"), 0.0);
    assert_eq!(value(&text, "hiroute_wal_pending_bytes"), 0.0);
    assert_eq!(value(&text, "hiroute_wal_oldest_pending_seconds"), 0.0);
}

#[test]
fn background_snapshot_cannot_resurrect_acknowledged_rows_or_erase_new_appends() {
    let root = PrivateWalRoot::new();
    let wal = Tier1Wal::open(root.path()).unwrap();
    recover(&wal);
    wal.write_segment(vec![record(1)]).unwrap();
    let path = wal.pending_segments().unwrap().remove(0);
    let sent = wal.read_segment(&path).unwrap();
    wal.metrics.begin_scan();
    let stale = scan(&Arc::downgrade(&wal)).unwrap();
    wal.acknowledge_segment(&sent, &BTreeSet::from([0]))
        .unwrap();
    wal.write_segment(vec![record(2), record(3)]).unwrap();
    wal.metrics.finish_scan(Ok(stale));
    let text = wal.metrics.render_prometheus();
    assert_eq!(value(&text, "hiroute_wal_pending_records"), 2.0);
    assert_eq!(value(&text, "hiroute_wal_pending_segments"), 1.0);
    assert!(
        !wal.metrics
            .state
            .lock()
            .inventory
            .entries
            .contains_key(&path)
    );
}

#[test]
fn invalid_recovery_omits_unknown_backlog_and_later_recovery_restores_it() {
    let root = PrivateWalRoot::new();
    let wal = Tier1Wal::open(root.path()).unwrap();
    wal.write_segment(vec![record(1)]).unwrap();
    recover(&wal);
    let path = wal.pending_segments().unwrap().remove(0);
    let original = fs::read(&path).unwrap();
    durable::write_private_atomic(&path, b"damaged").unwrap();
    recover(&wal);
    let text = wal.metrics.render_prometheus();
    assert_eq!(value(&text, "hiroute_wal_metrics_ready"), 0.0);
    assert!(!text.contains("hiroute_wal_pending_records"));
    durable::write_private_atomic(&path, &original).unwrap();
    recover(&wal);
    assert_eq!(
        value(
            &wal.metrics.render_prometheus(),
            "hiroute_wal_pending_records"
        ),
        1.0
    );
}

#[test]
fn render_has_only_closed_labels_and_disabled_metrics_do_not_track_payloads() {
    let root = PrivateWalRoot::new();
    let wal = Tier1Wal::open(root.path()).unwrap();
    wal.write_segment(vec![record(1)]).unwrap();
    assert!(wal.metrics.state.lock().inventory.entries.is_empty());
    wal.metrics.failed_report(true);
    assert_eq!(wal.metrics.timeout_failures.load(Ordering::Relaxed), 0);
    recover(&wal);
    wal.metrics.failed_report(true);
    wal.metrics.failed_report(false);
    let text = wal.metrics.render_prometheus();
    assert_eq!(
        value(
            &text,
            "hiroute_wal_report_failures_total{reason=\"timeout\"}"
        ),
        1.0
    );
    assert_eq!(
        value(
            &text,
            "hiroute_wal_report_failures_total{reason=\"unavailable\"}"
        ),
        1.0
    );
    assert!(!text.contains("private-") && !text.contains(&root.path().display().to_string()));
}

#[test]
fn metrics_handle_has_no_wal_owner_and_scrapes_never_read_replaced_storage() {
    let root = PrivateWalRoot::new();
    let wal = Tier1Wal::open(root.path()).unwrap();
    recover(&wal);
    let handle = wal.metrics.clone();
    assert_eq!(Arc::strong_count(&wal), 1);
    drop(wal);
    let reopened = Tier1Wal::open(root.path()).unwrap();
    let _ = handle.render_prometheus();
    assert_eq!(Arc::strong_count(&reopened), 1);
}

#[test]
fn fully_confirmed_retained_file_is_not_pending_after_recovery() {
    let root = PrivateWalRoot::new();
    let wal = Tier1Wal::open(root.path()).unwrap();
    wal.write_segment(vec![record(1)]).unwrap();
    let path = wal.pending_segments().unwrap().remove(0);
    let name = path.file_name().unwrap().to_str().unwrap();
    let mut ack = json!({"schema_version":"hiroute.gateway.tier1-segment-ack/v1","segment":name,"acknowledged":[0],"sha256":""});
    ack["sha256"] = json!(digest(
        &serde_json::to_vec(&(
            "hiroute.gateway.tier1-segment-ack/v1",
            name,
            BTreeSet::from([0_usize])
        ))
        .unwrap()
    ));
    durable::write_private_atomic(
        &PathBuf::from(format!("{}.ack", path.display())),
        &serde_json::to_vec(&ack).unwrap(),
    )
    .unwrap();
    recover(&wal);
    assert!(path.exists());
    assert_eq!(
        value(
            &wal.metrics.render_prometheus(),
            "hiroute_wal_pending_records"
        ),
        0.0
    );
    assert_eq!(
        value(
            &wal.metrics.render_prometheus(),
            "hiroute_wal_pending_bytes"
        ),
        0.0
    );
}

#[test]
fn initializing_and_contended_metrics_never_claim_an_empty_inventory() {
    let metrics = WalMetrics::default();
    let text = metrics.render_prometheus();
    assert_eq!(value(&text, "hiroute_wal_metrics_ready"), 0.0);
    assert!(!text.contains("hiroute_wal_pending_records"));
    let _busy = metrics.state.lock();
    let text = metrics.render_prometheus();
    assert_eq!(value(&text, "hiroute_wal_metrics_ready"), 0.0);
    assert!(!text.contains("hiroute_wal_pending_records"));
}

#[test]
fn enabling_metrics_recovers_in_background_and_counts_new_writes_without_scraping_disk() {
    let root = PrivateWalRoot::new();
    let wal = Tier1Wal::open(root.path()).unwrap();
    wal.write_segment(vec![record(1)]).unwrap();
    let handle = wal.metrics().unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while value(&handle.render_prometheus(), "hiroute_wal_metrics_ready") == 0.0 {
        assert!(
            std::time::Instant::now() < deadline,
            "background inventory did not initialize"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        value(&handle.render_prometheus(), "hiroute_wal_pending_records"),
        1.0
    );
    wal.write_segment(vec![record(2)]).unwrap();
    let text = handle.render_prometheus();
    assert_eq!(value(&text, "hiroute_wal_pending_records"), 2.0);
    assert_eq!(value(&text, "hiroute_wal_pending_segments"), 2.0);
}
