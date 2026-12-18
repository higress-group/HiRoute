//! Authenticated loss evidence through the ordinary TLS serving entry.
#![cfg(unix)]

#[allow(dead_code)]
mod support;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hiroute_control_protocol::loss::v1::ReportLossEvidenceRequest;
use hiroute_control_protocol::v1::UsageStream;
use hiroute_management_rpc::{
    WorkloadIdentity,
    usage::{UsageAuthority, UsageReceiver, WalClaim, WalProducer},
};
use hiroute_management_storage::{
    PgConfig, PgPool,
    tier1::loss::{Alert, registration_identities},
};
use serde_json::Value;
use support::{ApiFixture, Harness, authenticated, instance};
use tonic::{Code, Status};

const CAPTURE: &str =
    include_str!("../../management-storage/tests/fixtures/tier1-loss/mixed-before-report.jsonl");

fn config(manifest: &Value, role: &str) -> PgConfig {
    serde_json::from_slice(&std::fs::read(manifest["configs"][role].as_str().unwrap()).unwrap())
        .unwrap()
}

#[tokio::test]
#[ignore = "requires an isolated, disposable native PostgreSQL fixture"]
async fn authenticated_loss_commit_replay_and_unknown_generation_isolation() {
    let manifest: Value = serde_json::from_slice(
        &std::fs::read(std::env::var("HIROUTE_PG_FIXTURE_MANIFEST").unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(manifest["backend"], "native");
    let epoch = format!(
        "loss-rpc-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let migration = PgPool::open(config(&manifest, "migrate")).await.unwrap();
    migration.bootstrap("hiroute_runtime").await.unwrap();
    migration.install_tier1_schema().await.unwrap();
    let runtime = PgPool::open(config(&manifest, "runtime")).await.unwrap();

    let mut lines = CAPTURE.lines();
    let registrations: Vec<Value> = serde_json::from_str(lines.next().unwrap()).unwrap();
    let registration = serde_json::to_vec(&registrations[0]).unwrap();
    let identities = registration_identities(&registration).unwrap();
    let caller = instance();
    let holder = WorkloadIdentity {
        namespace: caller.namespace.clone(),
        service_account: caller.service_account.clone(),
        pod_name: caller.pod_name.clone(),
        pod_uid: caller.pod_uid.clone(),
    };
    let authority = UsageAuthority::new(
        "workspace-1".into(),
        epoch.clone(),
        vec![WalClaim {
            claim_uid: "loss-rpc-pvc".into(),
            holder,
            producers: identities
                .iter()
                .map(|identity| WalProducer {
                    producer_epoch: identity.producer_epoch.clone(),
                    producer_id: identity.producer_id.clone(),
                    stream_id: identity.stream_id.clone(),
                    stream: match identity.channel.as_str() {
                        "execution_fact" => UsageStream::ExecutionFact,
                        "run_relation" => UsageStream::RunRelation,
                        "native_continuation" => UsageStream::NativeContinuation,
                        _ => unreachable!(),
                    },
                })
                .collect(),
        }],
    )
    .unwrap();
    let receiver = UsageReceiver::new(runtime.clone(), authority);
    let managed = receiver.clone().with_management_epoch_fence();
    // The component fixture has Tier 1 but no current management epoch row for
    // this synthetic scope. It must not be mistaken for production admission.
    let denied = managed
        .report_loss_evidence(
            WorkloadIdentity {
                namespace: caller.namespace.clone(),
                service_account: caller.service_account.clone(),
                pod_name: caller.pod_name.clone(),
                pod_uid: caller.pod_uid.clone(),
            },
            ReportLossEvidenceRequest {
                instance: Some(caller.clone()),
                workspace_id: "workspace-1".into(),
                control_epoch: epoch.clone(),
                batch_id: "unadmitted-managed-scope".into(),
                registration: registration.clone(),
                declarations: vec![],
            },
        )
        .await
        .err()
        .unwrap();
    assert!(matches!(
        denied.code(),
        Code::FailedPrecondition | Code::Unavailable
    ));
    assert!(
        runtime
            .tier1_loss_alerts("workspace-1", &epoch, None, 100)
            .await
            .unwrap()
            .is_empty()
    );
    let handlers = receiver
        .clone()
        .with_sync_config(|_, _| async { Err(Status::unimplemented("loss acceptance endpoint")) });
    let api = ApiFixture::start().await;
    let mut harness = Harness::start_with_internal(
        &api,
        Duration::from_secs(2),
        handlers,
        std::sync::Arc::new(receiver.clone()),
    )
    .await;
    let mut request = ReportLossEvidenceRequest {
        instance: Some(caller),
        workspace_id: "workspace-1".into(),
        control_epoch: epoch.clone(),
        batch_id: "registration-only".into(),
        registration,
        declarations: vec![],
    };
    let receipt = harness
        .loss_client
        .report_loss_evidence(authenticated(request.clone(), "valid", None))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(receipt.control_epoch, epoch);
    assert_eq!(receipt.batch_id, request.batch_id);
    let initial = runtime
        .tier1_loss_alerts("workspace-1", &epoch, None, 100)
        .await
        .unwrap();
    assert_eq!(initial.len(), 1);
    assert_eq!(initial[0].streams.len(), 3);
    for stream in &initial[0].streams {
        assert_eq!(stream.alerts, vec![Alert::PossibleTail]);
        assert_eq!(stream.through_sequence, None);
    }

    request.batch_id = "declared-gap".into();
    request.declarations = lines
        .filter_map(|line| {
            let row: Value = serde_json::from_str(line).unwrap();
            (row["gap"] == true && row["identity"]["producer_epoch"] == "boot-a-run_relation")
                .then(|| line.as_bytes().to_vec())
        })
        .collect();
    // The frozen capture repeats the same raw heartbeat twice.
    assert_eq!(request.declarations.len(), 2);
    assert_eq!(request.declarations[0], request.declarations[1]);
    for _ in 0..2 {
        let receipt = harness
            .loss_client
            .report_loss_evidence(authenticated(request.clone(), "valid", None))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(receipt.batch_id, "declared-gap");
    }
    let snapshots = runtime
        .tier1_loss_alerts("workspace-1", &epoch, None, 100)
        .await
        .unwrap();
    assert_eq!(snapshots.len(), 1);
    assert_eq!(
        snapshots[0].declaration_records.as_slice(),
        &request.declarations[..1]
    );
    let relation = snapshots[0]
        .streams
        .iter()
        .find(|stream| stream.identity.channel == "run_relation")
        .unwrap();
    assert_eq!(relation.declarations.len(), 1);
    assert_eq!(
        relation.alerts,
        vec![
            Alert::PossibleTail,
            Alert::Exact {
                ranges: vec![(2, 4)],
                count: 3
            },
        ]
    );
    assert_eq!(relation.through_sequence, None);

    // The second cohort exists in the retained volume capture, but this trusted
    // management snapshot grants it no original accounting scope or PVC binding.
    let mut unknown = request.clone();
    unknown.registration = serde_json::to_vec(&registrations[1]).unwrap();
    unknown.declarations.clear();
    let denied = harness
        .loss_client
        .report_loss_evidence(authenticated(unknown, "valid", None))
        .await
        .err()
        .unwrap();
    assert_eq!(denied.code(), Code::FailedPrecondition);
    request.control_epoch = "unresolved-old-epoch".into();
    let denied = harness
        .loss_client
        .report_loss_evidence(authenticated(request.clone(), "valid", None))
        .await
        .err()
        .unwrap();
    assert_eq!(denied.code(), Code::FailedPrecondition);
    assert_eq!(
        runtime
            .tier1_loss_alerts("workspace-1", &epoch, None, 100)
            .await
            .unwrap()
            .len(),
        1
    );
    let ordinary_rows: i64 = runtime.get().await.unwrap().query_one(
        "SELECT count(*) FROM tier1_event e JOIN tier1_stream s ON s.id=e.stream_id WHERE s.workspace=$1 AND s.control_epoch=$2",
        &[&"workspace-1", &epoch],
    ).await.unwrap().get(0);
    assert_eq!(ordinary_rows, 0);
    receiver.fence().await;
    request.control_epoch = epoch;
    let fenced = harness
        .loss_client
        .report_loss_evidence(authenticated(request, "valid", None))
        .await
        .err()
        .unwrap();
    assert_eq!(fenced.code(), Code::FailedPrecondition);
    harness.finish().await;
}
