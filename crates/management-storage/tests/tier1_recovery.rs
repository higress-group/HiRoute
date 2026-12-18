//! Transactional admission for the composed management receiver.
#![cfg(unix)]

#[allow(dead_code)]
#[path = "repository/common.rs"]
mod common;

use common::Fixture;
use hiroute_control_protocol::v1::{
    BundleVersion, InstanceIdentity, ReportUsageBatchRequest, UsageRecord, UsageStream,
};
use hiroute_domain::{ProtectedSecret, WorkspaceId};
use hiroute_management_storage::{
    PgPool,
    snapshot::{PgGatewaySnapshots, SnapshotProtectionKey},
    tier1::ReportError,
};
use serde_json::json;
use sha2::{Digest, Sha256};

const WORKSPACE: &str = "t18/usage-fence";
const RESTORED: &str = "restored-accounting";

fn batch(epoch: &str, process: &str) -> ReportUsageBatchRequest {
    let envelope = serde_json::to_vec(&json!({
        "workspace_id":WORKSPACE,"request_id":"request","task_id":"task","run_id":"run",
        "producer_epoch":"producer","source_event_id":"event","plan_id":"plan",
        "plan_revision":"1","publication_ref":"publication","harness_id":"harness",
        "protocol_kind":"responses"
    }))
    .unwrap();
    ReportUsageBatchRequest {
        instance: Some(InstanceIdentity {
            namespace: "gateway-system".into(),
            service_account: "gateway".into(),
            pod_name: "gateway-0".into(),
            pod_uid: "pod-uid".into(),
            process_epoch: process.into(),
        }),
        control_epoch: epoch.into(),
        batch_id: "report".into(),
        records: vec![UsageRecord {
            producer_epoch: "producer".into(),
            stream: UsageStream::RunRelation as i32,
            sequence: 1,
            event_id: "event".into(),
            request_id: "request".into(),
            bundle_version: Some(BundleVersion {
                workspace_id: WORKSPACE.into(),
                control_epoch: epoch.into(),
                bundle_revision: 1,
                bundle_sha256: vec![42; 32],
            }),
            envelope_schema: "hiroute.domain.run-observation-link/v1".into(),
            envelope_sha256: Sha256::digest(&envelope).to_vec(),
            envelope,
        }],
    }
}

async fn rejected(pool: &PgPool, epoch: &str, process: &str) {
    assert!(matches!(
        pool.commit_managed_tier1_batch(WORKSPACE, epoch, &batch(epoch, process))
            .await,
        Err(ReportError::WrongScope)
    ));
}

#[test]
#[ignore = "requires an exclusive owned PostgreSQL 16.16 fixture"]
fn restored_reporting_requires_ready_epoch_and_confirmed_current_process() {
    let fixture = Fixture::load_native();
    fixture.bootstrap();
    // Drop the setup runtime before synchronous repository admission so aborted
    // migration connections close and release their session locks first.
    fixture.runtime().block_on(async {
        let migration = PgPool::open(fixture.config("migrate")).await.unwrap();
        migration
            .bootstrap_gateway_sync("hiroute_runtime")
            .await
            .unwrap();
        migration.install_tier1_schema().await.unwrap();
    });
    let repository = fixture.repository(WorkspaceId::parse(WORKSPACE).unwrap());
    let key = SnapshotProtectionKey::new(ProtectedSecret::new(vec![19; 32]).unwrap()).unwrap();
    let store = PgGatewaySnapshots::open(repository, key).unwrap();
    let previous = store.initialize_workspace().unwrap();
    fixture.runtime().block_on(async {
        let pool = PgPool::open(fixture.config("runtime")).await.unwrap();
        let response = pool
            .commit_managed_tier1_batch(WORKSPACE, &previous, &batch(&previous, "before"))
            .await
            .unwrap();
        assert_eq!(response.committed[0].through_sequence, 1);
        fixture.operator_sql(&format!(
            "INSERT INTO hiroute.gateway_control_epochs \
             (workspace_id,control_epoch,previous_control_epoch,recovery_id) \
             VALUES('{WORKSPACE}','{RESTORED}','{previous}','restore-op'); \
             UPDATE hiroute.gateway_sync_workspaces SET control_epoch='{RESTORED}' \
             WHERE workspace_id='{WORKSPACE}';"
        ));
        rejected(&pool, &previous, "before").await;
        rejected(&pool, RESTORED, "after").await;
        fixture.operator_sql(&format!(
            "UPDATE hiroute.gateway_control_epochs SET recovery_ready=true \
             WHERE workspace_id='{WORKSPACE}' AND control_epoch='{RESTORED}';"
        ));
        rejected(&pool, RESTORED, "after").await;
        // These rows isolate the receiver admission contract. Full bundle
        // assembly and SyncConfig confirmation have their own product cases.
        fixture.operator_sql(&format!(
            "INSERT INTO hiroute.gateway_publications \
             (workspace_id,publication_revision,digest,publication_bytes) \
             VALUES('{WORKSPACE}',1,'fixture',decode('00','hex')); \
             INSERT INTO hiroute.gateway_bundle_versions \
             (workspace_id,control_epoch,bundle_revision,publication_revision,publication_digest, \
              configuration_revision,configuration_digest,material_revision,bundle_sha256,nonce,ciphertext) \
             VALUES('{WORKSPACE}','{RESTORED}',1,1,'fixture',0,'fixture',0, \
                    decode(repeat('2a',32),'hex'),decode(repeat('00',12),'hex'),decode('00','hex')); \
             INSERT INTO hiroute.gateway_sync_sessions \
             (workspace_id,namespace,service_account,pod_name,pod_uid,process_epoch,control_epoch, \
              offered_revision,offered_sha256,reset_through,last_contact_at_ms) \
             VALUES('{WORKSPACE}','gateway-system','gateway','gateway-0','pod-uid','after', \
                    '{RESTORED}',1,decode(repeat('2a',32),'hex'),0,1);"
        ));
        rejected(&pool, RESTORED, "after").await;
        fixture.operator_sql(&format!(
            "UPDATE hiroute.gateway_sync_sessions SET confirmed_revision=1, \
             confirmed_sha256=decode(repeat('2a',32),'hex') WHERE workspace_id='{WORKSPACE}';"
        ));
        rejected(&pool, RESTORED, "after").await;
        fixture.operator_sql(&format!(
            "UPDATE hiroute.gateway_sync_sessions SET reset_through=NULL \
             WHERE workspace_id='{WORKSPACE}'; \
             UPDATE hiroute.gateway_sync_workspaces SET active_bundle_revision=2 \
             WHERE workspace_id='{WORKSPACE}';"
        ));
        let response = pool
            .commit_managed_tier1_batch(WORKSPACE, RESTORED, &batch(RESTORED, "after"))
            .await
            .unwrap();
        assert_eq!(response.committed[0].through_sequence, 1);
        rejected(&pool, RESTORED, "other-process").await;
        fixture.operator_sql(&format!(
            "UPDATE hiroute.gateway_sync_sessions SET superseded=true \
             WHERE workspace_id='{WORKSPACE}';"
        ));
        rejected(&pool, RESTORED, "after").await;
        fixture.operator_sql(&format!(
            "UPDATE hiroute.gateway_sync_sessions SET superseded=false, \
             confirmed_sha256=decode(repeat('00',32),'hex') WHERE workspace_id='{WORKSPACE}';"
        ));
        rejected(&pool, RESTORED, "after").await;
        let db = pool.get().await.unwrap();
        let rows = db
            .query(
                "SELECT control_epoch,through_sequence::text FROM tier1_stream \
                 WHERE workspace=$1 ORDER BY control_epoch",
                &[&WORKSPACE],
            )
            .await
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.get::<_, String>(1) == "1"));
    });
}
