//! Prepared real-PG regressions for the production T34/T95/T07 transaction.
//! Not executed during the implementation-only handoff. Redis receipts below
//! are explicit component inputs; this is not a real Redis/cluster acceptance.
#[allow(dead_code)]
#[path = "repository/common.rs"]
mod common;
use hiroute_application::prices::PriceSnapshot;
use hiroute_control_protocol::{
    bundles::manifest_sha256,
    snapshots::{NATIVE_NETWORK_SNAPSHOT_SCHEMA_V1, NativeNetworkComponentV1, PricingSnapshotV1},
    v1,
};
use hiroute_domain::*;
use hiroute_management_storage::{
    PgPool,
    observation_query::PgObservationStore,
    snapshot::{PgGatewaySnapshots, SnapshotProtectionKey},
};
use sha2::{Digest, Sha256};
use std::sync::Arc;

const NODE_A: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const NODE_B: &str = "2222222222222222222222222222222222222222222222222222222222222222";

struct Case {
    fixture: common::Fixture,
    pool: PgPool,
    snapshots: PgGatewaySnapshots,
    store: PgObservationStore,
    workspace: WorkspaceId,
    epoch: String,
    principal: ObservationPrincipalV1,
}
async fn case() -> Case {
    let fixture = common::Fixture::load_native();
    fixture.control("start");
    let migrate = PgPool::open(fixture.config("migrate")).await.unwrap();
    migrate
        .bootstrap_gateway_sync("hiroute_runtime")
        .await
        .unwrap();
    migrate.install_tier1_schema().await.unwrap();
    migrate.install_observation_query_schema().await.unwrap();
    let workspace = common::workspace();
    let repository = fixture.repository(workspace.clone());
    let snapshots = PgGatewaySnapshots::open(
        repository.clone(),
        SnapshotProtectionKey::new(ProtectedSecret::new(vec![41; 32]).unwrap()).unwrap(),
    )
    .unwrap();
    let epoch = snapshots.initialize_workspace().unwrap();
    let pool = PgPool::open(fixture.config("runtime")).await.unwrap();
    let mut store = PgObservationStore::from_pool(
        pool.clone(),
        epoch.clone(),
        Arc::new(hiroute_observation::DigestAuthority::new([43; 32])),
    )
    .unwrap();
    store.bind_authority(&workspace).unwrap();
    store.enable_distributed_deletions(&workspace).unwrap();
    let principal = ObservationPrincipalV1::local_user(workspace.clone());
    Case {
        fixture,
        pool,
        snapshots,
        store,
        workspace,
        epoch,
        principal,
    }
}
async fn seed(case: &Case, request: &str, session: &str) {
    let db = case.pool.get().await.unwrap();
    db.execute("INSERT INTO observation_query_request(workspace,control_epoch,request_id,session_id,turn_id,facts_completeness,started_at_ms,updated_at_ms,summary) VALUES($1,$2,$3,$4,'turn-fixture','complete',1000,1000,'{}')",&[&case.workspace.as_str(),&case.epoch,&request,&session]).await.unwrap();
    db.execute("INSERT INTO observation_query_content(workspace,control_epoch,request_id,content_id,page,expires_at_ms) VALUES($1,$2,$3,'content-fixture','{}',999999)",&[&case.workspace.as_str(),&case.epoch,&request]).await.unwrap();
}
fn spec(case: &Case, session: &str) -> SessionDeletionSpecV1 {
    SessionDeletionSpecV1 {
        workspace_id: case.workspace.clone(),
        session_id: SessionId::parse(session).unwrap(),
        data_class: DeletionDataClass::FactsAndContent,
        delete_rollups: true,
    }
}
fn request(case: &Case, pod: &str, process: &str) -> v1::SyncConfigRequest {
    v1::SyncConfigRequest {
        workspace_id: case.workspace.to_string(),
        instance: Some(v1::InstanceIdentity {
            node_id: if pod == "a" {
                NODE_A.into()
            } else {
                NODE_B.into()
            },
            process_epoch: process.into(),
        }),
        ..Default::default()
    }
}
fn publish_deny_bundle(case: &Case) {
    case.fixture.operator_sql(&format!(
        "UPDATE hiroute.workspace_revision_heads SET revision=1 WHERE workspace_id='{}';",
        case.workspace
    ));
    let publication = GatewayPublicationV1::new(
        case.workspace.clone(),
        GatewayPublicationRevision::new(1).unwrap(),
        AliasRegistryV1::default(),
        vec![],
    )
    .unwrap();
    let record =
        PublicationRecordV1::from_publication(case.workspace.clone(), &publication).unwrap();
    let repo = case.snapshots.control_repository();
    repo.prepare_publication(&record, None).unwrap();
    repo.mark_publication_active(&case.workspace, record.publication_revision, &record.digest)
        .unwrap();
    let context = case.snapshots.current_context().unwrap();
    let payload =
        serde_json::to_vec(context.publication.gateway_snapshot().unwrap().as_ref()).unwrap();
    let price = PriceSnapshot::build(1, vec![], vec![]).unwrap();
    let mut manifest = v1::BundleManifest {
        version: Some(v1::BundleVersion {
            workspace_id: case.workspace.to_string(),
            control_epoch: case.epoch.clone(),
            bundle_revision: 1,
            bundle_sha256: vec![],
        }),
        validity: Some(v1::Validity {
            issued_at_unix_ms: 1000,
            expires_at_unix_ms: 999999,
        }),
        publication: Some(v1::SnapshotComponent {
            schema_version: GATEWAY_SNAPSHOT_SCHEMA_V3.into(),
            sha256: Sha256::digest(&payload).to_vec(),
            payload,
        }),
        pricing: Some(
            PricingSnapshotV1::from_snapshot(case.workspace.clone(), &price)
                .unwrap()
                .encode()
                .unwrap(),
        ),
        native_network: Some(
            NativeNetworkComponentV1 {
                schema_version: NATIVE_NETWORK_SNAPSHOT_SCHEMA_V1.into(),
                workspace_id: case.workspace.clone(),
                sources: vec![],
            }
            .encode()
            .unwrap(),
        ),
        write_hmac_key: Some(v1::HmacKey {
            key_epoch: context.stamp.key_epoch,
            key: case
                .snapshots
                .hmac_material(context.stamp.key_epoch)
                .unwrap()
                .expose()
                .to_vec(),
            validity: Some(v1::Validity {
                issued_at_unix_ms: 1000,
                expires_at_unix_ms: 999999,
            }),
        }),
        ..Default::default()
    };
    manifest.version.as_mut().unwrap().bundle_sha256 = manifest_sha256(&manifest).to_vec();
    case.snapshots
        .publish_bundle(&context.stamp, &manifest)
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "prepared only; requires explicit unified-owner PostgreSQL authorization"]
async fn deletion_failure_rolls_back_body_tombstones_outbox_and_cursor_then_replays_once() {
    let case = case().await;
    let session = "observation-session-atomic";
    seed(&case, "request-atomic", session).await;
    case.snapshots
        .append_deletion(&case.epoch, session, 7, "preexisting-t07-deletion")
        .unwrap();
    let preview = case
        .store
        .preview_session_deletion_v2(&case.principal, &spec(&case, session), 2000)
        .unwrap();
    case.fixture.operator_sql(&format!(
        "UPDATE hiroute.gateway_control_epochs SET recovery_ready=false WHERE workspace_id='{}';",
        case.workspace
    ));
    assert!(matches!(
        case.store.apply_session_deletion_v2(
            &case.principal,
            &preview,
            &preview.change_digest,
            2001
        ),
        Err(ObservationQueryError::Unavailable)
    ));
    case.fixture.operator_sql(&format!("UPDATE hiroute.gateway_control_epochs SET recovery_ready=true WHERE workspace_id='{}'; INSERT INTO hiroute.deletion_compensation_head(workspace,control_epoch,sequence) VALUES('{}','{}',100);",case.workspace,case.workspace,case.epoch));
    assert!(matches!(
        case.store.apply_session_deletion_v2(
            &case.principal,
            &preview,
            &preview.change_digest,
            2001
        ),
        Err(ObservationQueryError::Corrupt)
    ));
    case.fixture.operator_sql(&format!("DELETE FROM hiroute.deletion_compensation_head WHERE workspace='{}' AND control_epoch='{}';",case.workspace,case.epoch));
    case.fixture.operator_sql(&format!("CREATE FUNCTION hiroute.t34_owned_failure() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'owned rollback fixture'; END $$; CREATE TRIGGER t34_owned_failure BEFORE INSERT ON hiroute.deletion_compensation FOR EACH ROW WHEN (NEW.workspace='{}') EXECUTE FUNCTION hiroute.t34_owned_failure();",case.workspace));
    assert!(
        case.store
            .apply_session_deletion_v2(&case.principal, &preview, &preview.change_digest, 2001)
            .is_err()
    );
    let mut db = case.pool.get().await.unwrap();
    let row=db.query_one("SELECT (SELECT count(*) FROM observation_query_content WHERE workspace=$1 AND control_epoch=$2),(SELECT count(*) FROM observation_query_tombstone WHERE workspace=$1 AND control_epoch=$2),(SELECT count(*) FROM deletion_compensation WHERE workspace=$1 AND control_epoch=$2),deletion_head::text FROM gateway_sync_workspaces WHERE workspace_id=$1",&[&case.workspace.as_str(),&case.epoch]).await.unwrap();
    assert_eq!(row.get::<_, i64>(0), 1);
    assert_eq!(row.get::<_, i64>(1), 0);
    assert_eq!(row.get::<_, i64>(2), 0);
    assert_eq!(row.get::<_, String>(3), "1");
    case.fixture.operator_sql("DROP TRIGGER t34_owned_failure ON hiroute.deletion_compensation; DROP FUNCTION hiroute.t34_owned_failure();");
    let first = case
        .store
        .apply_session_deletion_v2(&case.principal, &preview, &preview.change_digest, 2001)
        .unwrap();
    let replay = case
        .store
        .apply_session_deletion_v2(&case.principal, &preview, &preview.change_digest, 2002)
        .unwrap();
    assert_eq!(first, replay);
    let progress = first.distributed_cleanup.unwrap();
    assert_eq!(progress.deletion_sequence, 2);
    assert_eq!(progress.session_generation, 8);
    assert!(progress.local_committed);
    assert!(!progress.shared_cleanup_complete);
    assert_eq!(progress.replica_cleanup_pending, 0);
    assert!(!progress.all_cleanup_complete);
    let operation = progress.operation_id;
    let rows=db.query("SELECT xmin::text AS witness FROM observation_query_tombstone WHERE workspace=$1 AND control_epoch=$2 UNION ALL SELECT xmin::text FROM observation_query_session_tombstone WHERE workspace=$1 AND control_epoch=$2 UNION ALL SELECT xmin::text FROM observation_query_delete_job WHERE workspace=$1 AND control_epoch=$2 UNION ALL SELECT xmin::text FROM deletion_compensation WHERE workspace=$1 AND control_epoch=$2 UNION ALL SELECT xmin::text FROM gateway_deletion_barriers WHERE workspace_id=$1 AND control_epoch=$2 AND operation_id=$3",&[&case.workspace.as_str(),&case.epoch,&operation]).await.unwrap();
    assert_eq!(rows.len(), 5);
    let xid: String = rows[0].get(0);
    assert!(rows.iter().all(|row| row.get::<_, String>(0) == xid));
    // Both production reads must complete alongside an existing reader fence.
    let reader = db.transaction().await.unwrap();
    reader
        .query_one(
            "SELECT revision FROM workspace_revision_heads WHERE workspace_id=$1 FOR SHARE",
            &[&case.workspace.as_str()],
        )
        .await
        .unwrap();
    assert_eq!(
        case.store
            .session_deletion_progress(&case.principal, &operation)
            .unwrap()
            .unwrap()
            .operation_id,
        operation
    );
    let (_, jobs) = case
        .store
        .pending_shared_deletions_in_sweep(&case.principal, 0, None, 32)
        .unwrap();
    reader.rollback().await.unwrap();
    assert_eq!(jobs.len(), 1);
    case.store
        .confirm_shared_deletion(&case.principal, &jobs[0], "explicit-component-receipt")
        .unwrap();
    assert!(
        case.store
            .session_deletion_progress(&case.principal, &operation)
            .unwrap()
            .unwrap()
            .all_cleanup_complete
    );
    case.fixture.operator_sql(&format!("DELETE FROM hiroute.gateway_deletion_barriers WHERE workspace_id='{}' AND control_epoch='{}' AND operation_id='{}';",case.workspace,case.epoch,operation));
    assert!(
        case.store
            .session_deletion_progress(&case.principal, &operation)
            .is_err()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "prepared only; requires explicit unified-owner PostgreSQL authorization"]
async fn content_only_deletion_purges_unpublished_tier2_in_the_outbox_transaction() {
    let case = case().await;
    let request = "request-staged-content";
    let session = "observation-session-staged-content";
    seed(&case, request, session).await;
    let db = case.pool.get().await.unwrap();
    let staged_body: &[u8] = b"staged-body";
    db.execute("INSERT INTO observation_tier2_part(workspace,control_epoch,request_id,content_id,metadata,expires_at_ms) VALUES($1,$2,$3,'staged-content','{}',999999)",&[&case.workspace.as_str(),&case.epoch,&request]).await.unwrap();
    db.execute("INSERT INTO observation_tier2_chunk(workspace,control_epoch,request_id,content_id,ordinal,body,sha256) VALUES($1,$2,$3,'staged-content',0,$4,'fixture-only')",&[&case.workspace.as_str(),&case.epoch,&request,&staged_body]).await.unwrap();
    db.execute("INSERT INTO observation_tier2_capture(workspace,control_epoch,request_id,direction,fork_id,producer_id,producer_epoch,stream_id,begin_sequence,metadata,bundle,expires_at_ms) VALUES($1,$2,$3,'request','fork-fixture','producer-fixture','epoch-fixture','stream-fixture',1,'{}',''::bytea,999999)",&[&case.workspace.as_str(),&case.epoch,&request]).await.unwrap();
    let mut deletion = spec(&case, session);
    deletion.data_class = DeletionDataClass::ContentOnly;
    let preview = case
        .store
        .preview_session_deletion_v2(&case.principal, &deletion, 2000)
        .unwrap();
    case.fixture.operator_sql(&format!("CREATE FUNCTION hiroute.t34_content_failure() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'owned content rollback fixture'; END $$; CREATE TRIGGER t34_content_failure BEFORE INSERT ON hiroute.deletion_compensation FOR EACH ROW WHEN (NEW.workspace='{}') EXECUTE FUNCTION hiroute.t34_content_failure();",case.workspace));
    assert!(
        case.store
            .apply_session_deletion_v2(&case.principal, &preview, &preview.change_digest, 2001)
            .is_err()
    );
    let retained = "SELECT (SELECT count(*) FROM observation_tier2_part WHERE workspace=$1 AND control_epoch=$2),(SELECT count(*) FROM observation_tier2_capture WHERE workspace=$1 AND control_epoch=$2),(SELECT count(*) FROM observation_tier2_chunk WHERE workspace=$1 AND control_epoch=$2),(SELECT retained_bytes FROM observation_tier2_usage WHERE workspace=$1 AND control_epoch=$2),(SELECT count(*) FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2),(SELECT count(*) FROM observation_query_content WHERE workspace=$1 AND control_epoch=$2)";
    let row = db
        .query_one(retained, &[&case.workspace.as_str(), &case.epoch])
        .await
        .unwrap();
    assert_eq!(row.get::<_, i64>(0), 1);
    assert_eq!(row.get::<_, i64>(1), 1);
    assert_eq!(row.get::<_, i64>(2), 1);
    assert_eq!(row.get::<_, i64>(3), b"staged-body".len() as i64);
    assert_eq!(row.get::<_, i64>(4), 1);
    assert_eq!(row.get::<_, i64>(5), 1);
    case.fixture.operator_sql("DROP TRIGGER t34_content_failure ON hiroute.deletion_compensation; DROP FUNCTION hiroute.t34_content_failure();");
    let outcome = case
        .store
        .apply_session_deletion_v2(&case.principal, &preview, &preview.change_digest, 2001)
        .unwrap();
    assert!(
        outcome
            .distributed_cleanup
            .as_ref()
            .unwrap()
            .local_committed
    );
    let row = db
        .query_one(retained, &[&case.workspace.as_str(), &case.epoch])
        .await
        .unwrap();
    for index in [0_usize, 1, 2, 3, 5] {
        assert_eq!(row.get::<_, i64>(index), 0);
    }
    assert_eq!(row.get::<_, i64>(4), 1);
    assert_eq!(
        case.store
            .apply_session_deletion_v2(&case.principal, &preview, &preview.change_digest, 2002)
            .unwrap(),
        outcome
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "prepared only; requires explicit unified-owner PostgreSQL authorization"]
async fn sync_ack_clears_only_issued_exact_process_and_restart_does_not_retire_offline_mirror() {
    let case = case().await;
    publish_deny_bundle(&case);
    let mut a = request(&case, "a", "process-a");
    let b = request(&case, "b", "process-b");
    case.snapshots
        .sync_reply(&a, NODE_A, 1100, 10000, 32)
        .unwrap();
    case.snapshots
        .sync_reply(&b, NODE_B, 1100, 10000, 32)
        .unwrap();
    let session = "observation-session-ack";
    seed(&case, "request-ack", session).await;
    let preview = case
        .store
        .preview_session_deletion_v2(&case.principal, &spec(&case, session), 2000)
        .unwrap();
    let result = case
        .store
        .apply_session_deletion_v2(&case.principal, &preview, &preview.change_digest, 2001)
        .unwrap();
    let progress = result.distributed_cleanup.unwrap();
    assert_eq!(progress.replica_cleanup_pending, 2);
    let mut unissued = a.clone();
    unissued.cleared_through = Some(v1::DeletionCursor {
        control_epoch: case.epoch.clone(),
        sequence: progress.deletion_sequence,
    });
    assert!(
        case.snapshots
            .sync_reply(&unissued, NODE_A, 2100, 10000, 32)
            .is_err()
    );
    let page = case
        .snapshots
        .sync_reply(&a, NODE_A, 2100, 10000, 32)
        .unwrap()
        .deletions
        .unwrap();
    a.deletion_cursor = page.next.clone();
    a.cleared_through = page.next;
    case.snapshots
        .sync_reply(&a, NODE_A, 2200, 10000, 32)
        .unwrap();
    case.snapshots
        .sync_reply(&a, NODE_A, 2300, 10000, 32)
        .unwrap();
    assert_eq!(
        case.store
            .session_deletion_progress(&case.principal, &progress.operation_id)
            .unwrap()
            .unwrap()
            .replica_cleanup_pending,
        1
    );
    let mut restarted = request(&case, "b", "process-b-new");
    let page = case
        .snapshots
        .sync_reply(&restarted, NODE_B, 2400, 10000, 32)
        .unwrap()
        .deletions
        .unwrap();
    restarted.deletion_cursor = page.next.clone();
    restarted.cleared_through = page.next;
    case.snapshots
        .sync_reply(&restarted, NODE_B, 2500, 10000, 32)
        .unwrap();
    assert!(
        case.snapshots
            .sync_reply(&b, NODE_B, 2600, 10000, 32)
            .is_err()
    );
    let pending = case
        .store
        .session_deletion_progress(&case.principal, &progress.operation_id)
        .unwrap()
        .unwrap();
    assert_eq!(pending.replica_cleanup_pending, 1);
    assert!(!pending.all_cleanup_complete);
    let job = case
        .store
        .pending_shared_deletions_in_sweep(&case.principal, 0, None, 32)
        .unwrap()
        .1
        .remove(0);
    case.store
        .confirm_shared_deletion(&case.principal, &job, "explicit-component-receipt")
        .unwrap();
    let pending = case
        .store
        .session_deletion_progress(&case.principal, &progress.operation_id)
        .unwrap()
        .unwrap();
    assert!(pending.shared_cleanup_complete);
    assert_eq!(pending.replica_cleanup_pending, 1);
    assert!(!pending.all_cleanup_complete);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires an exclusive owned PostgreSQL fixture"]
async fn shared_deletion_sweep_retries_old_jobs_despite_new_outbox_work() {
    let case = case().await;
    async fn append(case: &Case, number: u32) {
        let session = format!("deletion-sweep-{number}");
        seed(case, &format!("request-sweep-{number}"), &session).await;
        let preview = case
            .store
            .preview_session_deletion_v2(&case.principal, &spec(case, &session), 2000)
            .unwrap();
        case.store
            .apply_session_deletion_v2(&case.principal, &preview, &preview.change_digest, 2001)
            .unwrap();
    }
    append(&case, 1).await;
    append(&case, 2).await;
    let (head, first) = case
        .store
        .pending_shared_deletions_in_sweep(&case.principal, 0, None, 1)
        .unwrap();
    assert_eq!(head, 2);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].sequence, 1);
    // Redis failed for the first operation. Its receipt must stay absent, and
    // continuously appended jobs must not extend this sweep past the captured head.
    append(&case, 3).await;
    let (same_head, second) = case
        .store
        .pending_shared_deletions_in_sweep(&case.principal, first[0].sequence, Some(head), 32)
        .unwrap();
    assert_eq!(same_head, head);
    assert_eq!(
        second.iter().map(|job| job.sequence).collect::<Vec<_>>(),
        [2]
    );
    append(&case, 4).await;
    let (_, end) = case
        .store
        .pending_shared_deletions_in_sweep(&case.principal, second[0].sequence, Some(head), 32)
        .unwrap();
    assert!(end.is_empty());
    let (new_head, retried) = case
        .store
        .pending_shared_deletions_in_sweep(&case.principal, 0, None, 1)
        .unwrap();
    assert_eq!(new_head, 4);
    assert_eq!(retried, first);
    let progress = case
        .store
        .session_deletion_progress(&case.principal, &first[0].operation_id)
        .unwrap();
    assert!(!progress.unwrap().shared_cleanup_complete);
}
