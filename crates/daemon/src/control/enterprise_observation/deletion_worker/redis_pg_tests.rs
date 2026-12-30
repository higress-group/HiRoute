//! Exercise the real worker with isolated, separately authenticated Redis and PG.
use super::*;
use crate::management::{ManagementDeletionRedisDeployment, deletion::SharedDeletion};
use hiroute_domain::{
    DeletionDataClass, ObservationQueryPort, ProtectedSecret, SessionDeletionSpecV1, SessionId,
};
use hiroute_management_storage::{
    PgPool,
    snapshot::{PgGatewaySnapshots, SnapshotProtectionKey},
    test_support as common,
};
use std::{path::Path, sync::Arc};

#[test]
#[ignore = "requires isolated native PostgreSQL and TLS Redis fixtures"]
fn management_deletion_acks_only_a_real_redis_receipt() {
    let fixture = common::Fixture::load_native();
    let manifest: serde_json::Value = serde_json::from_slice(
        &std::fs::read(std::env::var_os("HIROUTE_REDIS_FIXTURE_MANIFEST").unwrap()).unwrap(),
    )
    .unwrap();
    let root = Path::new(manifest["root"].as_str().unwrap());
    assert_eq!(
        std::fs::read_to_string(root.join(".hiroute-redis-fixture"))
            .unwrap()
            .trim(),
        "hiroute.redis-fixture/v1"
    );
    let user = &manifest["users"]["management"];
    assert_ne!(user["username"], manifest["users"]["gateway"]["username"]);
    let config = ManagementDeletionRedisDeployment {
        url: manifest["url"].as_str().unwrap().into(),
        prefix: manifest["prefix"].as_str().unwrap().into(),
        username: user["username"].as_str().unwrap().into(),
        password_file: user["password_file"].as_str().unwrap().into(),
        ca_file: manifest["tls"]["ca_file"].as_str().unwrap().into(),
        connection_timeout_ms: 2000,
        operation_timeout_ms: 5000,
        max_in_flight: 8,
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let workspace = common::workspace();
    let pool = runtime.block_on(async {
        let migrate = PgPool::open(fixture.config("migrate")).await.unwrap();
        migrate
            .bootstrap_gateway_sync("hiroute_runtime")
            .await
            .unwrap();
        migrate.install_tier1_schema().await.unwrap();
        migrate.install_observation_query_schema().await.unwrap();
        PgPool::open(fixture.config("runtime")).await.unwrap()
    });
    let snapshots = PgGatewaySnapshots::open(
        fixture.repository(workspace.clone()),
        SnapshotProtectionKey::new(ProtectedSecret::new(vec![41; 32]).unwrap()).unwrap(),
    )
    .unwrap();
    let epoch = snapshots.initialize_workspace().unwrap();
    let principal = ObservationPrincipalV1::local_user(workspace.clone());
    // The synchronous worker must not depend on the parked fixture runtime
    // to drive connections owned by the observation bridge.
    let mut store = PgObservationStore::open(
        fixture.config("runtime"),
        epoch.clone(),
        Arc::new(hiroute_observation::DigestAuthority::new([43; 32])),
    )
    .unwrap();
    store.bind_authority(&workspace).unwrap();
    store.enable_distributed_deletions(&workspace).unwrap();
    let session = "shared-delete-test";
    runtime.block_on(async {
        pool.get().await.unwrap().execute(
            "INSERT INTO observation_query_request(workspace,control_epoch,request_id,session_id,turn_id,facts_completeness,started_at_ms,updated_at_ms,summary)
             VALUES($1,$2,'request',$3,'turn','complete',1000,1000,'{}')",
            &[&workspace.as_str(),&epoch,&session]).await.unwrap();
    });
    let spec = SessionDeletionSpecV1 {
        workspace_id: workspace.clone(),
        session_id: SessionId::parse(session).unwrap(),
        data_class: DeletionDataClass::FactsAndContent,
        delete_rollups: true,
    };
    let preview = store
        .preview_session_deletion_v2(&principal, &spec, 2000)
        .unwrap();
    let pending = store
        .apply_session_deletion_v2(&principal, &preview, &preview.change_digest, 2001)
        .unwrap()
        .distributed_cleanup
        .unwrap();
    assert!(!pending.shared_cleanup_complete);
    let mut sweep = Sweep::default();
    let cancel = CancellationToken::new();
    let mut rejected = config.clone();
    rejected.username = "no-such-fixture-user".into();
    assert!(!step(
        runtime.handle(),
        &store,
        &principal,
        &SharedDeletion::open(rejected).unwrap(),
        &cancel,
        &mut sweep
    ));
    let progress = || {
        store
            .session_deletion_progress(&principal, &pending.operation_id)
            .unwrap()
            .unwrap()
    };
    assert!(!progress().shared_cleanup_complete);
    let shared = SharedDeletion::open(config).unwrap();
    assert!(step(
        runtime.handle(),
        &store,
        &principal,
        &shared,
        &cancel,
        &mut sweep
    ));
    assert!(progress().shared_cleanup_complete);
    assert!(
        store
            .pending_shared_deletions_in_sweep(&principal, 0, None, 32)
            .unwrap()
            .1
            .is_empty()
    );
    // A duplicate retry at Redis observes the same barrier committed by the worker.
    let target = SessionTarget::new(workspace.as_str(), &epoch, session).unwrap();
    let scope = ExecutionScope::new(std::time::Instant::now() + shared.call_budget, cancel);
    let receipt = runtime
        .block_on(
            shared
                .governance
                .invalidate(&target, &pending.operation_id, &scope),
        )
        .unwrap();
    let stored: String = runtime.block_on(async {
        let db = pool.get().await.unwrap();
        db.query_one(
            "SELECT barrier_generation FROM deletion_compensation
             WHERE workspace=$1 AND control_epoch=$2 AND operation_id=$3",
            &[&workspace.as_str(), &epoch, &pending.operation_id],
        )
        .await
        .unwrap()
        .get(0)
    });
    assert_eq!(receipt.deletion_generation, stored);
}
