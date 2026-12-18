//! Source-only drain regressions. Execution belongs to main integration.
use super::*;

fn start_with_drain(wal: Arc<Tier1Wal>, drain: Arc<ReporterDrain>) -> TestSession {
    let (generation, receive) = watch::channel(Some(scope("control-a")));
    let (calls, requests) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_reporter_with_drain(
        wal,
        instance(),
        receive,
        Arc::new(ControlledPort(calls)),
        drain,
    ));
    (generation, requests, task)
}

#[tokio::test]
async fn drain_wakes_retry_and_waits_for_the_durable_receipt() {
    let root = PrivateWalRoot::new();
    let wal = Tier1Wal::open(root.path()).unwrap();
    let original = record(1, "control-a", "producer-a");
    wal.write_segment(vec![original.clone()]).unwrap();
    let drain = Arc::new(ReporterDrain::default());
    let (generation, mut calls, task) = start_with_drain(wal.clone(), drain.clone());
    let failed = next(&mut calls).await;
    assert!(failed.reply.send(Err(ReportUnavailable)).is_ok());
    let draining = tokio::spawn(async move { drain.drain(Duration::from_secs(5)).await });
    let retry = next(&mut calls).await;
    assert_eq!(retry.request.records[0].event_id, original.event_id);
    assert_eq!(retained(&wal), vec![original]);
    assert!(!draining.is_finished());
    let receipt = response(&retry.request, 1);
    assert!(retry.reply.send(Ok(receipt)).is_ok());
    assert!(draining.await.unwrap());
    assert!(retained(&wal).is_empty());
    stop(generation, task).await;
}

#[tokio::test]
async fn expired_drain_preserves_the_exact_unconfirmed_record_for_reopen() {
    let root = PrivateWalRoot::new();
    let wal = Tier1Wal::open(root.path()).unwrap();
    let original = record(1, "control-a", "producer-a");
    wal.write_segment(vec![original.clone()]).unwrap();
    let drain = Arc::new(ReporterDrain::default());
    let (generation, mut calls, task) = start_with_drain(wal.clone(), drain.clone());
    let unconfirmed = next(&mut calls).await;
    assert!(!drain.drain(Duration::from_millis(40)).await);
    assert_eq!(retained(&wal), vec![original.clone()]);
    stop(generation, task).await;
    drop(unconfirmed);
    drop(wal);
    let reopened = Tier1Wal::open(root.path()).unwrap();
    assert_eq!(retained(&reopened), vec![original]);
}

#[tokio::test]
async fn cold_empty_wal_completes_drain_without_an_installed_generation() {
    let root = PrivateWalRoot::new();
    let wal = Tier1Wal::open(root.path()).unwrap();
    let drain = Arc::new(ReporterDrain::default());
    let (generation, receive) = watch::channel(None);
    let (calls, mut requests) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_reporter_with_drain(
        wal,
        instance(),
        receive,
        Arc::new(ControlledPort(calls)),
        drain.clone(),
    ));
    assert!(drain.drain(Duration::from_secs(5)).await);
    assert!(requests.try_recv().is_err());
    stop(generation, task).await;
}
