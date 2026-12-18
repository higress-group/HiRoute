//! This case owns the database instance and exercises an actual restart.
use hiroute_control_protocol::v1::{
    BundleVersion, ReportUsageBatchRequest, UsageRecord, UsageStream,
};
use hiroute_management_storage::{PgConfig, PgPool, tier1::ReportError};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::Path;

const WS: &str = "personal/default";
const EPOCH: &str = "accounting-a";
fn relation(sequence: u64, event: &str) -> UsageRecord {
    let bytes = serde_json::to_vec(&json!({
        "workspace_id":WS,"request_id":"request-example","task_id":"task","run_id":"run",
        "producer_epoch":"producer-a","source_event_id":event,"plan_id":"plan","plan_revision":"1",
        "publication_ref":"publication","harness_id":"harness","protocol_kind":"responses"
    }))
    .unwrap();
    UsageRecord {
        producer_epoch: "producer-a".into(),
        stream: UsageStream::RunRelation as i32,
        sequence,
        event_id: event.into(),
        request_id: "request-example".into(),
        bundle_version: Some(BundleVersion {
            workspace_id: WS.into(),
            control_epoch: EPOCH.into(),
            bundle_revision: 2,
            bundle_sha256: vec![42; 32],
        }),
        envelope_schema: "hiroute.domain.run-observation-link/v1".into(),
        envelope_sha256: Sha256::digest(&bytes).to_vec(),
        envelope: bytes,
    }
}

fn native() -> UsageRecord {
    let mut row = relation(1, "native-one");
    row.stream = UsageStream::NativeContinuation as i32;
    row.envelope_schema = hiroute_domain::NATIVE_CONTINUATION_SCHEMA_V1.to_string();
    row.envelope = serde_json::to_vec(&json!({
        "schema_version":row.envelope_schema, "workspace_id":WS,
        "request_id":row.request_id, "current_session_id":"test-session",
        "ids":["test-session"], "complete":false, "proof_observation":null,
        "current_state":null,"invalid_edges":null,"ingress_at_ms":1,
        "producer_id":"gateway-native-continuation","producer_epoch":row.producer_epoch,
        "stream_id":"native-stream","sequence":1,"event_id":row.event_id
    }))
    .unwrap();
    row.envelope_sha256 = Sha256::digest(&row.envelope).to_vec();
    row
}

fn batch(records: Vec<UsageRecord>) -> ReportUsageBatchRequest {
    ReportUsageBatchRequest {
        instance: None,
        control_epoch: EPOCH.into(),
        batch_id: "batch".into(),
        records,
    }
}
async fn through(pool: &PgPool, records: Vec<UsageRecord>) -> u64 {
    pool.commit_tier1_batch(WS, EPOCH, &batch(records))
        .await
        .unwrap()
        .committed[0]
        .through_sequence
}
#[tokio::test]
#[ignore = "requires an isolated, disposable PostgreSQL 16.16 fixture"]
async fn commit_retry_conflict_hole_and_restart() {
    let manifest: Value = serde_json::from_slice(
        &std::fs::read(std::env::var("HIROUTE_PG_FIXTURE_MANIFEST").unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(manifest["backend"], "native");
    let root = Path::new(manifest["root"].as_str().unwrap());
    assert!(root.join(".hiroute-management-pg-fixture").is_file());
    let config = |name: &str| -> PgConfig {
        serde_json::from_slice(&std::fs::read(manifest["configs"][name].as_str().unwrap()).unwrap())
            .unwrap()
    };
    let migration = PgPool::open(config("migrate")).await.unwrap();
    migration.bootstrap("hiroute_runtime").await.unwrap();
    migration.install_tier1_schema().await.unwrap();
    let runtime = PgPool::open(config("runtime")).await.unwrap();
    assert_eq!(through(&runtime, vec![relation(3, "third")]).await, 0);
    // A successful commit may be followed by loss of the response. Repeat the identical record.
    // The receiver commits but its connection closes before a single reply byte is written.
    // This is a local adapter fault harness. The authenticated RPC belongs to T12.
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let commit_pool = runtime.clone();
    let receiver = tokio::spawn(async move {
        let (mut connection, _) = listener.accept().await.unwrap();
        assert_eq!(connection.read_u8().await.unwrap(), 1);
        assert_eq!(through(&commit_pool, vec![relation(1, "first")]).await, 1);
        drop(connection);
    });
    let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
    client.write_u8(1).await.unwrap();
    let mut reply = Vec::new();
    client.read_to_end(&mut reply).await.unwrap();
    assert!(reply.is_empty());
    receiver.await.unwrap();

    assert_eq!(through(&runtime, vec![relation(1, "first")]).await, 1);
    // The first insert must roll back when the second record reuses an event ID.
    let conflict = batch(vec![relation(2, "second"), relation(4, "first")]);
    assert!(matches!(
        runtime.commit_tier1_batch(WS, EPOCH, &conflict).await,
        Err(ReportError::DataLoss)
    ));
    assert_eq!(
        runtime
            .tier1_request_records(WS, EPOCH, "request-example")
            .await
            .unwrap()
            .len(),
        2
    );
    // Identical sequence with changed bundle metadata is a conflict even for identical raw payload.
    let mut changed = relation(1, "first");
    changed.bundle_version.as_mut().unwrap().bundle_revision = 3;
    assert!(matches!(
        runtime
            .commit_tier1_batch(WS, EPOCH, &batch(vec![changed]))
            .await,
        Err(ReportError::DataLoss)
    ));
    let (left, right) = tokio::join!(
        through(&runtime, vec![relation(2, "second")]),
        through(&runtime, vec![relation(2, "second")])
    );
    assert_eq!((left, right), (3, 3));
    assert!(
        runtime
            .tier1_request_records("other", EPOCH, "request-example")
            .await
            .unwrap()
            .is_empty()
    );
    for command in ["stop", "start"] {
        let status = tokio::process::Command::new("python3")
            .arg(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../scripts/management-pg-fixture.py"),
            )
            .arg("--root")
            .arg(root)
            .arg(command)
            .status()
            .await
            .unwrap();
        assert!(status.success());
    }
    let after = PgPool::open(config("runtime")).await.unwrap();
    let records = after
        .tier1_request_records(WS, EPOCH, "request-example")
        .await
        .unwrap();
    assert_eq!(
        records.iter().map(|r| r.sequence).collect::<Vec<_>>(),
        [1, 2, 3]
    );
    assert_eq!(through(&after, vec![relation(3, "third")]).await, 3);
    let both = batch(vec![relation(3, "third"), native()]);
    for _ in 0..2 {
        let response = after.commit_tier1_batch(WS, EPOCH, &both).await.unwrap();
        assert_eq!(response.committed.len(), 2);
        assert_eq!(response.committed[0].through_sequence, 3);
        assert_eq!(response.committed[1].through_sequence, 1);
    }
    assert_eq!(
        after
            .tier1_request_records(WS, EPOCH, "request-example")
            .await
            .unwrap()
            .len(),
        4
    );
    let mut wrong = native();
    wrong.request_id = "different".into();
    assert!(matches!(
        after
            .commit_tier1_batch(WS, EPOCH, &batch(vec![wrong]))
            .await,
        Err(ReportError::InvalidRecord)
    ));
    assert!(matches!(
        after.commit_tier1_batch(WS, "old", &both).await,
        Err(ReportError::WrongScope)
    ));
}

#[derive(serde::Deserialize)]
struct Captured {
    epoch: String,
    sequence: u64,
    id: String,
    request: String,
    version: CapturedVersion,
    schema: String,
    digest: Vec<u8>,
    body: Vec<u8>,
}
#[derive(serde::Deserialize)]
struct CapturedVersion {
    workspace_id: String,
    control_epoch: String,
    bundle_revision: u64,
    bundle_sha256: Vec<u8>,
}

#[tokio::test]
#[ignore = "requires original T13 ordinary WAL bytes and an isolated PG fixture"]
async fn replay_recovered_gateway_records_and_read_billing() {
    let captured: Vec<Captured> = serde_json::from_slice(
        &std::fs::read(std::env::var("HIROUTE_WAL_CAPTURE").unwrap()).unwrap(),
    )
    .unwrap();
    let manifest: Value = serde_json::from_slice(
        &std::fs::read(std::env::var("HIROUTE_PG_FIXTURE_MANIFEST").unwrap()).unwrap(),
    )
    .unwrap();
    let config = |role: &str| {
        serde_json::from_slice(&std::fs::read(manifest["configs"][role].as_str().unwrap()).unwrap())
            .unwrap()
    };
    let management = PgPool::open(config("migrate")).await.unwrap();
    management.bootstrap("hiroute_runtime").await.unwrap();
    management.install_tier1_schema().await.unwrap();
    let pg = PgPool::open(config("runtime")).await.unwrap();
    let epoch = captured[0].version.control_epoch.clone();
    let records = captured
        .into_iter()
        .map(|r| UsageRecord {
            producer_epoch: r.epoch,
            sequence: r.sequence,
            event_id: r.id,
            request_id: r.request,
            stream: UsageStream::ExecutionFact as i32,
            bundle_version: Some(BundleVersion {
                workspace_id: r.version.workspace_id,
                control_epoch: r.version.control_epoch,
                bundle_revision: r.version.bundle_revision,
                bundle_sha256: r.version.bundle_sha256,
            }),
            envelope_schema: r.schema,
            envelope_sha256: r.digest,
            envelope: r.body,
        })
        .collect::<Vec<_>>();
    let ids = records
        .iter()
        .map(|r| r.request_id.clone())
        .collect::<std::collections::BTreeSet<_>>();
    let mut request = batch(records);
    request.control_epoch = epoch.clone();
    let initial = pg.commit_tier1_batch(WS, &epoch, &request).await.unwrap();
    let retry = pg.commit_tier1_batch(WS, &epoch, &request).await.unwrap();
    assert!(initial.committed == retry.committed);
    let mut all = std::collections::BTreeMap::new();
    let mut models = Vec::new();
    for id in ids {
        let attempts = pg.tier1_request_billing(WS, &epoch, &id).await.unwrap();
        for a in &attempts {
            assert_eq!(a.usage.input, Some(3));
            assert_eq!(a.usage.output, Some(2));
            assert_eq!(
                a.valuation.as_ref().unwrap().known_sum_micros,
                Some(7 * a.bundle_revision)
            );
            models.push(a.model.clone());
        }
        all.insert(id, attempts);
    }
    let suppliers: Vec<Value> = serde_json::from_slice(
        &std::fs::read(std::env::var("HIROUTE_SUPPLIER_LEDGER").unwrap()).unwrap(),
    )
    .unwrap();
    let mut billed_models = models;
    let mut upstream_models: Vec<String> = suppliers
        .iter()
        .filter(|v| v["status"] == 200)
        .map(|v| v["model"].as_str().unwrap().to_owned())
        .collect();
    billed_models.sort();
    upstream_models.sort();
    // The original producer lost an explicit range during the disk fault.
    // No accounting query may manufacture unseen calls. Compare recovered, covered attempts.
    for model in &billed_models {
        let index = upstream_models
            .iter()
            .position(|m| m == model)
            .expect("unexpected billed model");
        upstream_models.remove(index);
    }
    assert_eq!(billed_models.len(), 4);
    let receipt = json!({"verdict":"pass","report_records":request.records.len(),"attempts_by_request":all,"recovered_supplier_calls":billed_models.len(),"unmatched_supplier_models":upstream_models});
    std::fs::write(
        std::env::var("HIROUTE_BILLING_RECEIPT").unwrap(),
        serde_json::to_vec_pretty(&receipt).unwrap(),
    )
    .unwrap();
}
