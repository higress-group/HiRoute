//! TLS/authenticated receiver acceptance with a dedicated PostgreSQL fixture.
#![cfg(unix)]

#[allow(dead_code)]
mod support;
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use hiroute_control_protocol::v1::{
    BundleVersion, ReportUsageBatchRequest, ReportUsageBatchResponse, SyncConfigRequest,
    SyncConfigResponse, UsageRecord, UsageStream,
};
use hiroute_management_rpc::{
    ManagementHandlers, WorkloadIdentity,
    usage::{UsageAuthority, UsageReceiver, WalClaim, WalProducer},
};
use hiroute_management_storage::{PgConfig, PgPool};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use support::{ApiFixture, Harness, authenticated};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::Notify,
};
use tonic::Status;

const WS: &str = "personal/default";
const PRODUCER: &str = "usage-producer-a";
const REQUEST: &str = "usage-request";

fn caller() -> WorkloadIdentity {
    WorkloadIdentity {
        namespace: "gateway-system".into(),
        service_account: "gateway".into(),
        pod_name: "gateway-1".into(),
        pod_uid: "pod-uid-1".into(),
    }
}

fn receiver(pool: PgPool, epoch: &str) -> UsageReceiver {
    let authority = UsageAuthority::new(
        WS.into(),
        epoch.into(),
        vec![WalClaim {
            claim_uid: "wal-volume-a".into(),
            holder: caller(),
            producers: vec![
                WalProducer {
                    producer_epoch: PRODUCER.into(),
                    stream: UsageStream::ExecutionFact,
                    producer_id: "usage-producer".into(),
                    stream_id: "execution-stream".into(),
                },
                WalProducer {
                    producer_epoch: PRODUCER.into(),
                    stream: UsageStream::RunRelation,
                    producer_id: "run-producer".into(),
                    stream_id: "run-stream".into(),
                },
                WalProducer {
                    producer_epoch: PRODUCER.into(),
                    stream: UsageStream::NativeContinuation,
                    producer_id: "gateway-native-continuation".into(),
                    stream_id: "native-stream".into(),
                },
            ],
        }],
    )
    .unwrap();
    UsageReceiver::new(pool, authority)
}

fn record(
    epoch: &str,
    stream: UsageStream,
    sequence: u64,
    event: &str,
    body: Value,
) -> UsageRecord {
    let envelope = serde_json::to_vec(&body).unwrap();
    let schema = match stream {
        UsageStream::ExecutionFact => "hiroute.observation.execution-fact-envelope/v3",
        UsageStream::RunRelation => "hiroute.domain.run-observation-link/v1",
        UsageStream::NativeContinuation => hiroute_domain::NATIVE_CONTINUATION_SCHEMA_V1,
        UsageStream::Unspecified => unreachable!(),
    };
    UsageRecord {
        producer_epoch: PRODUCER.into(),
        stream: stream as i32,
        sequence,
        event_id: event.into(),
        request_id: REQUEST.into(),
        bundle_version: Some(BundleVersion {
            workspace_id: WS.into(),
            control_epoch: epoch.into(),
            bundle_revision: 1,
            bundle_sha256: vec![42; 32],
        }),
        envelope_schema: schema.into(),
        envelope_sha256: Sha256::digest(&envelope).to_vec(),
        envelope,
    }
}

fn batch(epoch: &str) -> ReportUsageBatchRequest {
    // These two ordinary v3 envelopes derive from the T13 controlled supplier
    // capture used by T94. Transport IDs are normalized for this independent fixture.
    let execution: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/usage_execution.json")).unwrap();
    let mut records: Vec<_> = execution
        .into_iter()
        .enumerate()
        .map(|(index, body)| {
            record(
                epoch,
                UsageStream::ExecutionFact,
                index as u64 + 1,
                &format!("usage-event-{}", index + 1),
                body,
            )
        })
        .collect();
    records.push(record(
        epoch,
        UsageStream::RunRelation,
        1,
        "relation-event",
        json!({
            "workspace_id":WS,"request_id":REQUEST,"task_id":"usage-task","run_id":"usage-run",
            "producer_epoch":PRODUCER,"source_event_id":"relation-event","plan_id":"plan",
            "plan_revision":"1","publication_ref":"publication","harness_id":"harness",
            "protocol_kind":"responses"
        }),
    ));
    records.push(record(
        epoch,
        UsageStream::NativeContinuation,
        1,
        "native-event",
        json!({
            "schema_version":hiroute_domain::NATIVE_CONTINUATION_SCHEMA_V1,
            "workspace_id":WS,"request_id":REQUEST,"current_session_id":"usage-session",
            "ids":["usage-session"],"complete":false,"proof_observation":null,
            "current_state":null,"invalid_edges":null,"ingress_at_ms":1,
            "producer_id":"gateway-native-continuation","producer_epoch":PRODUCER,
            "stream_id":"native-stream","sequence":1,"event_id":"native-event"
        }),
    ));
    ReportUsageBatchRequest {
        instance: Some(support::instance()),
        control_epoch: epoch.into(),
        batch_id: "usage-batch".into(),
        records,
    }
}

struct Endpoint<H> {
    handlers: H,
    lose_ack: Arc<AtomicBool>,
    committed: Arc<Notify>,
    disconnected: Arc<Notify>,
}

#[tonic::async_trait]
impl<H: ManagementHandlers> ManagementHandlers for Endpoint<H> {
    async fn sync_config(
        &self,
        caller: WorkloadIdentity,
        request: SyncConfigRequest,
    ) -> Result<SyncConfigResponse, Status> {
        self.handlers.sync_config(caller, request).await
    }

    async fn report_usage_batch(
        &self,
        caller: WorkloadIdentity,
        request: ReportUsageBatchRequest,
    ) -> Result<ReportUsageBatchResponse, Status> {
        let response = self.handlers.report_usage_batch(caller, request).await?;
        if self.lose_ack.swap(false, Ordering::SeqCst) {
            self.committed.notify_one();
            // The proxy closes the live connection while this response is held.
            self.disconnected.notified().await;
        }
        Ok(response)
    }
}

fn config(manifest: &Value, role: &str) -> PgConfig {
    serde_json::from_slice(&std::fs::read(manifest["configs"][role].as_str().unwrap()).unwrap())
        .unwrap()
}

#[test]
fn acceptance_envelopes_project_validate_and_value_one_attempt() {
    use hiroute_domain::{ExecutionFactV1, NativeContinuationEvidenceV1, RunObservationLink};
    use hiroute_integrations::gateway::project_execution_payload;
    use hiroute_observation::{
        valuation::value_projected_attempt,
        writer::{validate_native_continuation, validate_run_link},
    };

    let request = batch("usage-control-fixture");
    let start = project_execution_payload(&request.records[0].envelope).unwrap();
    let usage = project_execution_payload(&request.records[1].envelope).unwrap();
    assert!(matches!(start.fact, ExecutionFactV1::AttemptStarted { .. }));
    assert!(matches!(usage.fact, ExecutionFactV1::UsageAndCache { .. }));
    assert!(start.attempt_id == usage.attempt_id);
    for (record, fact) in request.records[..2].iter().zip([&start, &usage]) {
        assert_eq!(fact.sequence, record.sequence);
        assert_eq!(fact.event_id.as_str(), record.event_id);
        assert_eq!(fact.producer.stream.producer_epoch.as_str(), PRODUCER);
        assert_eq!(fact.correlation.request_id.as_str(), REQUEST);
        assert_eq!(fact.correlation.workspace_id.as_str(), WS);
        assert_eq!(Sha256::digest(&record.envelope)[..], record.envelope_sha256);
    }
    let (reported, valuation) =
        value_projected_attempt(start.pricing.as_ref(), &[usage.fact]).unwrap();
    assert_eq!(reported.input, Some(3));
    assert_eq!(reported.output, Some(2));
    assert_eq!(valuation.unwrap().known_sum_micros, Some(7));
    let relation: RunObservationLink =
        serde_json::from_slice(&request.records[2].envelope).unwrap();
    let native: NativeContinuationEvidenceV1 =
        serde_json::from_slice(&request.records[3].envelope).unwrap();
    validate_run_link(&relation).unwrap();
    validate_native_continuation(&native).unwrap();
    assert_eq!(relation.request_id.as_str(), native.request_id);
    assert_eq!(native.request_id, REQUEST);
    assert_eq!(relation.producer_epoch, native.producer_epoch);
    assert_eq!(native.producer_epoch, PRODUCER);
}

#[tokio::test]
#[ignore = "requires this test's isolated, disposable native PostgreSQL 16.16 fixture"]
async fn failed_commit_has_no_ack_lost_ack_retry_and_restart_are_exactly_once() {
    let manifest: Value = serde_json::from_slice(
        &std::fs::read(std::env::var("HIROUTE_PG_FIXTURE_MANIFEST").unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(manifest["backend"], "native");
    let root = Path::new(manifest["root"].as_str().unwrap());
    assert!(root.join(".hiroute-management-pg-fixture").is_file());
    let epoch = format!(
        "usage-control-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let migration = PgPool::open(config(&manifest, "migrate")).await.unwrap();
    migration.bootstrap("hiroute_runtime").await.unwrap();
    migration.install_tier1_schema().await.unwrap();
    let runtime = PgPool::open(config(&manifest, "runtime")).await.unwrap();
    let lose_ack = Arc::new(AtomicBool::new(false));
    let committed = Arc::new(Notify::new());
    let disconnected = Arc::new(Notify::new());
    let endpoint = Endpoint {
        handlers: receiver(runtime.clone(), &epoch).with_sync_config(|_, _| async {
            Err(Status::unimplemented("usage acceptance endpoint"))
        }),
        lose_ack: lose_ack.clone(),
        committed: committed.clone(),
        disconnected: disconnected.clone(),
    };
    let api = ApiFixture::start().await;
    let mut harness = Harness::start_with_handlers(&api, Duration::from_secs(2), endpoint).await;
    let address = harness.address;

    // A deferred trigger fails COMMIT after all event/stream statements ran.
    // This changes only the owned fixture and leaves the T94 transaction intact.
    migration
        .get()
        .await
        .unwrap()
        .batch_execute(
            "CREATE SEQUENCE hiroute.t12_commit_probe;
         GRANT USAGE ON SEQUENCE hiroute.t12_commit_probe TO hiroute_runtime;
         CREATE OR REPLACE FUNCTION hiroute.t12_fail_commit() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           PERFORM nextval('hiroute.t12_commit_probe');
           RAISE EXCEPTION 'T12 injected commit failure';
         END $$;
         CREATE CONSTRAINT TRIGGER t12_fail_commit AFTER INSERT ON hiroute.tier1_event
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION hiroute.t12_fail_commit();",
        )
        .await
        .unwrap();
    let before_probe: bool = migration
        .get()
        .await
        .unwrap()
        .query_one("SELECT is_called FROM hiroute.t12_commit_probe", &[])
        .await
        .unwrap()
        .get(0);
    assert!(!before_probe);
    let request = batch(&epoch);
    let failure = harness
        .client
        .report_usage_batch(authenticated(request.clone(), "valid", None))
        .await
        .err()
        .unwrap();
    assert_eq!(failure.code(), tonic::Code::Unavailable);
    // Sequence increments survive the failed transaction. This proves that the
    // deferred trigger ran during COMMIT, after authentication and all inserts.
    let probe = migration
        .get()
        .await
        .unwrap()
        .query_one(
            "SELECT last_value,is_called FROM hiroute.t12_commit_probe",
            &[],
        )
        .await
        .unwrap();
    let commit_probe =
        json!({"last_value":probe.get::<_, i64>(0),"is_called":probe.get::<_, bool>(1)});
    assert_eq!(commit_probe, json!({"last_value":1,"is_called":true}));
    assert!(
        runtime
            .tier1_request_records(WS, &epoch, REQUEST)
            .await
            .unwrap()
            .is_empty()
    );
    let stream_count: i64 = runtime
        .get()
        .await
        .unwrap()
        .query_one(
            "SELECT count(*) FROM hiroute.tier1_stream WHERE workspace=$1 AND control_epoch=$2",
            &[&WS, &epoch],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(stream_count, 0);
    migration
        .get()
        .await
        .unwrap()
        .batch_execute(
            "DROP TRIGGER t12_fail_commit ON hiroute.tier1_event;
         DROP FUNCTION hiroute.t12_fail_commit(); DROP SEQUENCE hiroute.t12_commit_probe;",
        )
        .await
        .unwrap();

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_address = proxy_listener.local_addr().unwrap();
    let signal = committed.clone();
    let mut proxy = tokio::spawn(async move {
        let (mut downstream, _) = proxy_listener.accept().await.unwrap();
        let mut upstream = TcpStream::connect(address).await.unwrap();
        tokio::select! {
            _ = signal.notified() => {},
            result = tokio::io::copy_bidirectional(&mut downstream, &mut upstream) => panic!("connection ended before commit: {result:?}"),
        }
        // Release the held reply only after both sockets have closed.
        drop((upstream, downstream));
        disconnected.notify_one();
    });
    lose_ack.store(true, Ordering::SeqCst);
    let loss_result = tokio::time::timeout(Duration::from_secs(5), async {
        harness
            .connect_via(proxy_address)
            .await
            .report_usage_batch(authenticated(request.clone(), "valid", None))
            .await
    })
    .await;
    if loss_result.is_err() {
        proxy.abort();
    }
    let loss = loss_result
        .expect("lost ACK call ends within five seconds")
        .err()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), &mut proxy)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        loss.code(),
        tonic::Code::Unavailable | tonic::Code::Cancelled | tonic::Code::Unknown
    ));
    let committed_before_retry = runtime
        .tier1_request_records(WS, &epoch, REQUEST)
        .await
        .unwrap();
    assert!(committed_before_retry == request.records);
    let first = harness
        .client
        .report_usage_batch(authenticated(request.clone(), "valid", None))
        .await
        .unwrap()
        .into_inner();
    let retry = harness
        .client
        .report_usage_batch(authenticated(request.clone(), "valid", None))
        .await
        .unwrap()
        .into_inner();
    assert!(first == retry);
    assert_eq!(first.batch_id, request.batch_id);
    assert_eq!(first.control_epoch, epoch);
    assert!(
        first
            .committed
            .iter()
            .all(|watermark| watermark.producer_epoch == PRODUCER)
    );
    assert_eq!(
        first
            .committed
            .iter()
            .map(|w| (w.stream, w.through_sequence))
            .collect::<Vec<_>>(),
        vec![(1, 2), (2, 1), (3, 1)]
    );

    assert_eq!(api.count("valid").entered, 4);
    harness.finish().await;
    api.stop();
    runtime.close();
    migration.close();
    for command in ["stop", "start"] {
        assert!(
            tokio::process::Command::new("python3")
                .arg(
                    Path::new(env!("CARGO_MANIFEST_DIR"))
                        .join("../../scripts/management-pg-fixture.py")
                )
                .arg("--root")
                .arg(root)
                .arg(command)
                .status()
                .await
                .unwrap()
                .success()
        );
    }
    let reopened = PgPool::open(config(&manifest, "runtime")).await.unwrap();
    let records = reopened
        .tier1_request_records(WS, &epoch, REQUEST)
        .await
        .unwrap();
    assert!(records == request.records);
    let billing = reopened
        .tier1_request_billing(WS, &epoch, REQUEST)
        .await
        .unwrap();
    assert_eq!(billing.len(), 1);
    assert_eq!(billing[0].usage.input, Some(3));
    assert_eq!(billing[0].usage.output, Some(2));
    assert_eq!(
        billing[0].valuation.as_ref().unwrap().known_sum_micros,
        Some(7)
    );
    let relation: Value = serde_json::from_slice(&records[2].envelope).unwrap();
    let native: Value = serde_json::from_slice(&records[3].envelope).unwrap();
    assert_eq!(relation["run_id"], "usage-run");
    assert_eq!(native["current_session_id"], "usage-session");
    assert_eq!(relation["request_id"], native["request_id"]);
    let recovered_receiver = receiver(reopened.clone(), &epoch);
    let after = recovered_receiver
        .report_usage_batch(caller(), request.clone())
        .await
        .unwrap();
    assert!(after == first);
    recovered_receiver.fence().await;
    let fenced = recovered_receiver
        .report_usage_batch(caller(), request)
        .await
        .err()
        .unwrap();
    assert_eq!(fenced.code(), tonic::Code::FailedPrecondition);
    let counts = reopened
        .get()
        .await
        .unwrap()
        .query(
            "SELECT s.stream,count(*),count(DISTINCT e.event_id),max(s.through_sequence)::text
         FROM hiroute.tier1_stream s JOIN hiroute.tier1_event e ON e.stream_id=s.id
         WHERE s.workspace=$1 AND s.control_epoch=$2 GROUP BY s.stream ORDER BY s.stream",
            &[&WS, &epoch],
        )
        .await
        .unwrap()
        .into_iter()
        .map(|row| {
            json!({
                "stream":row.get::<_, i32>(0),"rows":row.get::<_, i64>(1),
                "unique_event_ids":row.get::<_, i64>(2),"through_sequence":row.get::<_, String>(3)
            })
        })
        .collect::<Vec<_>>();
    assert_eq!(
        counts,
        vec![
            json!({"stream":1,"rows":2,"unique_event_ids":2,"through_sequence":"2"}),
            json!({"stream":2,"rows":1,"unique_event_ids":1,"through_sequence":"1"}),
            json!({"stream":3,"rows":1,"unique_event_ids":1,"through_sequence":"1"}),
        ]
    );
    let watermarks = first
        .committed
        .iter()
        .map(|watermark| {
            json!({
                "producer_epoch":watermark.producer_epoch,"stream":watermark.stream,
                "through_sequence":watermark.through_sequence
            })
        })
        .collect::<Vec<_>>();
    let reopened_identities = records
        .iter()
        .map(|record| {
            json!({
                "producer_epoch":record.producer_epoch,"stream":record.stream,
                "sequence":record.sequence,"event_id":record.event_id,"request_id":record.request_id
            })
        })
        .collect::<Vec<_>>();
    let receipt = json!({"verdict":"pass","scope":"T09 TLS and HTTPS TokenReview substitute through T12 receiver with generated gRPC client",
        "control_epoch":epoch,"batch_id":first.batch_id,
        "failed_commit":{"rpc_code":format!("{:?}",failure.code()),"deferred_trigger_sequence":commit_probe,
            "durable_event_count":0,"durable_stream_count":stream_count},
        "lost_ack":{"rpc_code":format!("{:?}",loss.code()),"disconnected_after_commit":true,
            "durable_record_count_before_retry":committed_before_retry.len()},
        "retry":{"identical_ack":first == retry,"watermarks":watermarks},
        "restart":{"operation":"actual fixture stop/start","record_count":records.len(),
            "records":reopened_identities,"identical_ack":after == first,"dedup_query":counts,
            "fenced_rpc_code":format!("{:?}",fenced.code())},
        "billing_attempts":billing,"run_relation":relation,"native_continuation":native});
    if let Ok(path) = std::env::var("HIROUTE_USAGE_RECEIPT") {
        std::fs::write(path, serde_json::to_vec_pretty(&receipt).unwrap()).unwrap();
    }
    println!("{receipt}");
}
