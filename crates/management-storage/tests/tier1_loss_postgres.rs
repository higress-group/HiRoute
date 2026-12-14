//! Source-only acceptance case. Run on the integrated main with an isolated PG fixture.
use base64::{Engine, engine::general_purpose::STANDARD};
use hiroute_control_protocol::v1::{
    BundleVersion, ReportUsageBatchRequest, UsageRecord, UsageStream,
};
use hiroute_domain::{
    ObservationQueryError, ObservationQueryPort, Tier1LossCursorV1, Tier1LossQueryV1, WorkspaceId,
};
use hiroute_management_storage::{
    PgConfig, PgPool,
    observation_query::PgObservationStore,
    tier1::loss::{Alert, EvidenceScope, LossSnapshot, StorageLossError, registration_identities},
};
use serde_json::Value;
use sha2::{Digest, Sha256};

const WS: &str = "workspace-1";
const EPOCH: &str = "scope-a";
const CAPTURE: &str = include_str!("fixtures/tier1-loss/mixed-before-report.jsonl");

fn scope(registration: &[u8]) -> EvidenceScope {
    EvidenceScope {
        workspace: WS.into(),
        control_epoch: EPOCH.into(),
        claim_uid: "t37-loss-pvc".into(),
        identities: registration_identities(registration).unwrap().to_vec(),
    }
}

fn ordinary(row: &Value) -> UsageRecord {
    let bundle = &row["bundle_version"];
    let envelope = STANDARD
        .decode(row["envelope_base64"].as_str().unwrap())
        .unwrap();
    let digest = Sha256::digest(&envelope).to_vec();
    assert_eq!(
        format!("{:x}", Sha256::digest(&envelope)),
        row["envelope_sha256"].as_str().unwrap()
    );
    UsageRecord {
        producer_epoch: row["identity"]["producer_epoch"].as_str().unwrap().into(),
        stream: UsageStream::RunRelation as i32,
        sequence: row["sequence"].as_u64().unwrap(),
        event_id: row["event_id"].as_str().unwrap().into(),
        request_id: row["request_id"].as_str().unwrap().into(),
        bundle_version: Some(BundleVersion {
            workspace_id: bundle["workspace_id"].as_str().unwrap().into(),
            control_epoch: bundle["control_epoch"].as_str().unwrap().into(),
            bundle_revision: bundle["bundle_revision"].as_u64().unwrap(),
            bundle_sha256: bundle["bundle_sha256"]
                .as_array()
                .unwrap()
                .iter()
                .map(|n| n.as_u64().unwrap() as u8)
                .collect(),
        }),
        envelope_schema: row["envelope_schema"].as_str().unwrap().into(),
        envelope_sha256: digest,
        envelope,
    }
}

fn exact(snapshot: &LossSnapshot) -> (Vec<(u64, u64)>, u64, Option<u64>) {
    let stream = snapshot
        .streams
        .iter()
        .find(|s| s.identity.channel == "run_relation")
        .unwrap();
    let (ranges, count) = stream
        .alerts
        .iter()
        .find_map(|alert| match alert {
            Alert::Exact { ranges, count } => Some((ranges.clone(), *count)),
            Alert::PossibleTail => None,
        })
        .unwrap();
    (ranges, count, stream.through_sequence)
}

#[tokio::test]
#[ignore = "requires an isolated, disposable PostgreSQL 16.16 fixture on integrated main"]
async fn retained_loss_replays_rebuilds_and_retracts_without_advancing_ordinary_ack() {
    let manifest: Value = serde_json::from_slice(
        &std::fs::read(std::env::var("HIROUTE_PG_FIXTURE_MANIFEST").unwrap()).unwrap(),
    )
    .unwrap();
    let config = |role: &str| -> PgConfig {
        serde_json::from_slice(&std::fs::read(manifest["configs"][role].as_str().unwrap()).unwrap())
            .unwrap()
    };
    let migration = PgPool::open(config("migrate")).await.unwrap();
    migration.bootstrap("hiroute_runtime").await.unwrap();
    migration.install_tier1_schema().await.unwrap();
    // Re-enter the production installer with existing tables and evidence support.
    migration.install_tier1_schema().await.unwrap();
    let pool = PgPool::open(config("runtime")).await.unwrap();
    let mut lines = CAPTURE.lines();
    let registrations: Vec<Value> = serde_json::from_str(lines.next().unwrap()).unwrap();
    let registration = serde_json::to_vec(&registrations[0]).unwrap();
    let current_scope = scope(&registration);
    let rows: Vec<Value> = lines
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let gap = serde_json::to_vec(rows.iter().find(|r| r["gap"] == true).unwrap()).unwrap();
    pool.commit_tier1_loss(&current_scope, &registration, std::slice::from_ref(&gap))
        .await
        .unwrap();
    let first = pool
        .tier1_loss_alerts(WS, EPOCH, None, 51)
        .await
        .unwrap()
        .remove(0);
    assert_eq!(exact(&first), (vec![(2, 4)], 3, None));
    assert_eq!(first.declaration_records, vec![gap.clone()]);
    assert_eq!(first.registration, registration);
    pool.commit_tier1_loss(&current_scope, &registration, std::slice::from_ref(&gap))
        .await
        .unwrap();
    let replay = pool
        .tier1_loss_alerts(WS, EPOCH, None, 51)
        .await
        .unwrap()
        .remove(0);
    assert_eq!(replay.registration_id, first.registration_id);
    assert_eq!(exact(&replay), exact(&first));

    let records = rows
        .iter()
        .filter(|r| r["gap"] == false && r["identity"]["producer_epoch"] == "boot-a-run_relation")
        .map(ordinary)
        .collect();
    let batch = ReportUsageBatchRequest {
        instance: None,
        control_epoch: EPOCH.into(),
        batch_id: "t37-loss-ordinary".into(),
        records,
    };
    let sparse = ReportUsageBatchRequest {
        instance: None,
        control_epoch: EPOCH.into(),
        batch_id: "t37-loss-sparse".into(),
        records: vec![
            batch
                .records
                .iter()
                .find(|record| record.sequence == 5)
                .unwrap()
                .clone(),
        ],
    };
    assert_eq!(
        pool.commit_tier1_batch(WS, EPOCH, &sparse)
            .await
            .unwrap()
            .committed[0]
            .through_sequence,
        0
    );
    let sparse_snapshot = pool.tier1_loss_alerts(WS, EPOCH, None, 51).await.unwrap();
    assert_eq!(exact(&sparse_snapshot[0]), (vec![(2, 4)], 3, Some(0)));
    let ack = pool.commit_tier1_batch(WS, EPOCH, &batch).await.unwrap();
    assert_eq!(ack.committed.len(), 1);
    assert_eq!(ack.committed[0].through_sequence, 1);
    let snapshots = pool.tier1_loss_alerts(WS, EPOCH, None, 51).await.unwrap();
    assert_eq!(snapshots.len(), 1);
    assert_eq!(exact(&snapshots[0]), (vec![(2, 2), (4, 4)], 2, Some(1)));
    assert!(
        pool.tier1_loss_alerts("other", EPOCH, None, 51)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        pool.tier1_loss_alerts(WS, "old", None, 51)
            .await
            .unwrap()
            .is_empty()
    );

    let mut conflicting_scope = scope(&registration);
    conflicting_scope.claim_uid = "different-pvc".into();
    assert!(matches!(
        pool.commit_tier1_loss(&conflicting_scope, &registration, &[])
            .await,
        Err(StorageLossError::Conflict)
    ));
    let mut conflicting_gap: Value = serde_json::from_slice(&gap).unwrap();
    let mut heartbeat: Value = serde_json::from_slice(
        &STANDARD
            .decode(conflicting_gap["envelope_base64"].as_str().unwrap())
            .unwrap(),
    )
    .unwrap();
    heartbeat["producer"]["revision"] = Value::String("changed".into());
    let bytes = serde_json::to_vec(&heartbeat).unwrap();
    conflicting_gap["envelope_sha256"] = Value::String(format!("{:x}", Sha256::digest(&bytes)));
    conflicting_gap["envelope_base64"] = Value::String(STANDARD.encode(bytes));
    assert!(
        pool.commit_tier1_loss(
            &current_scope,
            &registration,
            &[serde_json::to_vec(&conflicting_gap).unwrap()]
        )
        .await
        .is_err()
    );

    let old_registration = serde_json::to_vec(&registrations[1]).unwrap();
    let old_scope = scope(&old_registration);
    // A foreign declaration rolls back the whole new cohort admission.
    assert!(
        pool.commit_tier1_loss(&old_scope, &old_registration, std::slice::from_ref(&gap))
            .await
            .is_err()
    );
    assert_eq!(
        pool.tier1_loss_alerts(WS, EPOCH, None, 51)
            .await
            .unwrap()
            .len(),
        1
    );
    pool.commit_tier1_loss(&old_scope, &old_registration, &[])
        .await
        .unwrap();
    let old = pool
        .tier1_loss_alerts(WS, EPOCH, Some(first.registration_id), 51)
        .await
        .unwrap()
        .remove(0);
    for stream in &old.streams {
        assert_eq!(stream.alerts, vec![Alert::PossibleTail]);
        assert!(stream.declarations.is_empty());
        assert_eq!(stream.through_sequence, None);
    }
    let page = pool.tier1_loss_alerts(WS, EPOCH, None, 1).await.unwrap();
    assert_eq!(page.len(), 1);
    let next = pool
        .tier1_loss_alerts(WS, EPOCH, Some(page[0].registration_id), 1)
        .await
        .unwrap();
    assert_eq!(next.len(), 1);
    assert!(next[0].registration_id > page[0].registration_id);
    drop(pool);
    let reopened = PgPool::open(config("runtime")).await.unwrap();
    let rebuilt = reopened
        .tier1_loss_alerts(WS, EPOCH, None, 51)
        .await
        .unwrap();
    assert_eq!(rebuilt.len(), 2);
    assert_eq!(exact(&rebuilt[0]), (vec![(2, 2), (4, 4)], 2, Some(1)));
    assert_eq!(rebuilt[0].declaration_records, vec![gap]);
    assert_eq!(
        reopened
            .commit_tier1_batch(WS, EPOCH, &batch)
            .await
            .unwrap()
            .committed[0]
            .through_sequence,
        1
    );

    // Read through the PG observation adapter used by GetObservationStatus.
    migration.install_observation_query_schema().await.unwrap();
    let config = config("runtime");
    tokio::task::spawn_blocking(move || {
        let reader = PgObservationStore::open(
            config,
            EPOCH.into(),
            std::sync::Arc::new(hiroute_observation::DigestAuthority::new([7; 32])),
        )
        .unwrap();
        let workspace = WorkspaceId::parse(WS).unwrap();
        let query = Tier1LossQueryV1::default();
        let page = reader.tier1_loss_alerts(&workspace, &query).unwrap();
        assert_eq!(page.streams.len(), 6);
        let stream = page
            .streams
            .iter()
            .find(|s| s.identity.producer_epoch == "boot-a-run_relation")
            .unwrap();
        assert_eq!(stream.through_sequence, Some(1));
        assert_eq!(stream.declarations.len(), 1);
        assert_eq!(
            stream.alerts,
            vec![
                Alert::PossibleTail,
                Alert::Exact {
                    ranges: vec![(2, 2), (4, 4)],
                    count: 2
                },
            ]
        );
        assert!(page.next.is_none());
        let stale = Tier1LossQueryV1 {
            after: Some(Tier1LossCursorV1 {
                control_epoch: "restored".into(),
                registration_id: first.registration_id,
                detail: None,
            }),
            ..query
        };
        assert_eq!(
            reader.tier1_loss_alerts(&workspace, &stale),
            Err(ObservationQueryError::StalePreview)
        );
    })
    .await
    .unwrap();
}
