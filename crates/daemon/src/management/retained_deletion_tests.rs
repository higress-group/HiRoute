//! Native management authority + PG retry coverage, with test-only observation rows.
//! This does not replace the normal Console/live-model or shared-cleanup acceptance.
use super::{EnterpriseObservationPorts, ManagementStartOptions, start_management};
use hiroute_application_api::ObservationDeleteApplyRequestV2;
use hiroute_domain::{
    CanonicalDigest, DeletionDataClass, SessionDeletionSpecV1, SessionId, WorkspaceId,
};
use hiroute_management_storage::{
    PgPool, snapshot::SnapshotProtectionKey, test_support as common,
};
use hiroute_product_session::{HostAuthority, ProductSession};
use serde_json::{Value, json};
use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const SESSION: &str = "observation-session-native-retained-preview";
const REQUEST: &str = "request-native-retained-preview";

#[path = "retained_deletion_model_seeded_tests.rs"]
mod model_seeded;

async fn state(
    pool: &PgPool,
    workspace: &WorkspaceId,
    epoch: &str,
    preview_digest: &CanonicalDigest,
    apply_digest: &CanonicalDigest,
) -> Value {
    let operation = preview_digest.as_str().strip_prefix("sha256:").unwrap();
    let db = pool.get().await.unwrap();
    let row = db
        .query_one(
            "SELECT jsonb_build_object(
              'storage',jsonb_build_object(
                'revision',(SELECT revision FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2),
                'requests',(SELECT count(*) FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2),
                'content',(SELECT count(*) FROM observation_query_content WHERE workspace=$1 AND control_epoch=$2),
                'request_tombstones',(SELECT count(*) FROM observation_query_tombstone WHERE workspace=$1 AND control_epoch=$2),
                'session_tombstones',(SELECT count(*) FROM observation_query_session_tombstone WHERE workspace=$1 AND control_epoch=$2),
                'jobs',(SELECT count(*) FROM observation_query_delete_job WHERE workspace=$1 AND control_epoch=$2),
                'outbox',(SELECT count(*) FROM deletion_compensation WHERE workspace=$1 AND control_epoch=$2),
                'barriers',(SELECT count(*) FROM gateway_deletion_barriers WHERE workspace_id=$1 AND control_epoch=$2),
                'original_job',EXISTS(SELECT 1 FROM observation_query_delete_job WHERE workspace=$1 AND control_epoch=$2 AND change_digest=$3),
                'original_outbox',EXISTS(SELECT 1 FROM deletion_compensation WHERE workspace=$1 AND control_epoch=$2 AND operation_id=$4),
                'original_barrier',EXISTS(SELECT 1 FROM gateway_deletion_barriers WHERE workspace_id=$1 AND control_epoch=$2 AND operation_id=$4),
                'deletion_head',(SELECT deletion_head::text FROM gateway_sync_workspaces WHERE workspace_id=$1 AND control_epoch=$2),
                'component_head',(SELECT sequence::text FROM deletion_compensation_head WHERE workspace=$1 AND control_epoch=$2)),
              'apply_grants',(SELECT count(*) FROM apply_capabilities WHERE workspace_id=$1 AND principal='desktop' AND operation_kind='ApplySessionDeletionV2' AND accepted_digest=$5 AND capability_scope='apply:one-shot'),
              'distinct_apply_grants',(SELECT count(DISTINCT capability_digest) FROM apply_capabilities WHERE workspace_id=$1 AND principal='desktop' AND operation_kind='ApplySessionDeletionV2' AND accepted_digest=$5 AND capability_scope='apply:one-shot')
            )::text",
            &[
                &workspace.as_str(),
                &epoch,
                &preview_digest.as_str(),
                &operation,
                &apply_digest.as_str(),
            ],
        )
        .await
        .unwrap();
    serde_json::from_str(&row.get::<_, String>(0)).unwrap()
}

#[test]
#[ignore = "requires an exclusive owned real PG and isolated actual management authority"]
fn retained_preview_reauthorizes_without_repeating_deletion() {
    const NAME: &str = "management::retained_deletion_tests::retained_preview_reauthorizes_without_repeating_deletion";
    if crate::test_support::isolated_ignored_agent_home(NAME) {
        return;
    }
    let pg = common::Fixture::load_native();
    pg.bootstrap();
    // Drop the setup runtime before production readiness to release migration sessions.
    pg.runtime().block_on(async {
        let pool = PgPool::open(pg.config("migrate")).await.unwrap();
        pool.bootstrap_gateway_sync("hiroute_runtime")
            .await
            .unwrap();
        pool.install_tier1_schema().await.unwrap();
        pool.install_observation_query_schema().await.unwrap();
    });
    let workspace = common::workspace();
    assert_ne!(workspace, WorkspaceId::default());
    let directory = crate::test_support::private_tempdir();
    let root = directory.path().canonicalize().unwrap();
    let assets = root.join("assets");
    std::fs::create_dir(&assets).unwrap();
    std::fs::write(assets.join("index.html"), "T34 native retained preview").unwrap();
    let protection = root.join("protection.key");
    let cursor = root.join("cursor.key");
    std::fs::write(&protection, [41; 32]).unwrap();
    std::fs::write(&cursor, [43; 32]).unwrap();
    let diagnostics = Arc::new(hiroute_diagnostics::runtime::DiagnosticRuntime::start(
        hiroute_diagnostics::runtime::RuntimeConfig {
            root: root.join("diagnostics"),
            role: hiroute_diagnostics::event::ProcessRole::Daemon,
            component: hiroute_diagnostics::record::Component::Daemon,
            parent_session_id: None,
            level_override: None,
        },
    ));
    let mut management = start_management(
        pg.config("runtime"),
        workspace.clone(),
        &root.join("storage"),
        &root.join("run"),
        assets,
        diagnostics.clone(),
        ManagementStartOptions {
            observation: EnterpriseObservationPorts::postgres(
                SnapshotProtectionKey::read(&protection).unwrap(),
                &cursor,
            )
            .unwrap(),
            ..Default::default()
        },
    )
    .unwrap();
    let client = hiroute_client_core::Client::in_process(
        "console",
        Arc::new(crate::control::InProcessControl {
            daemon: management.control.daemon.clone(),
            budgets: management.control.budgets.clone(),
        }),
    );
    let mut session = ProductSession::new(client, management._runtime.authority());
    assert_eq!(session.authority.workspace_id(), workspace);
    let runtime = pg.runtime();
    let evidence = runtime.block_on(async {
        let pool = PgPool::open(pg.config("runtime")).await.unwrap();
        let epoch: String = pool
            .get()
            .await
            .unwrap()
            .query_one(
                "SELECT control_epoch FROM gateway_sync_workspaces WHERE workspace_id=$1",
                &[&workspace.as_str()],
            )
            .await
            .unwrap()
            .get(0);
        // Only fixture data is seeded: grants and Apply always use production authority.
        let now = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis())
            .unwrap();
        let db = pool.get().await.unwrap();
        db.execute(
            "INSERT INTO observation_query_request(workspace,control_epoch,request_id,session_id,turn_id,facts_completeness,started_at_ms,updated_at_ms,summary) VALUES($1,$2,$3,$4,'turn-native','complete',$5,$5,'{}')",
            &[&workspace.as_str(), &epoch, &REQUEST, &SESSION, &now],
        )
        .await
        .unwrap();
        db.execute(
            "INSERT INTO observation_query_content(workspace,control_epoch,request_id,content_id,page,expires_at_ms) VALUES($1,$2,$3,'content-native','{}',9223372036854775807)",
            &[&workspace.as_str(), &epoch, &REQUEST],
        )
        .await
        .unwrap();
        drop(db);
        let preview = session
            .deletion_preview(SessionDeletionSpecV1 {
                workspace_id: session.authority.workspace_id(),
                session_id: SessionId::parse(SESSION).unwrap(),
                data_class: DeletionDataClass::FactsAndContent,
                delete_rollups: true,
            })
            .await
            .unwrap();
        assert_eq!(preview.session.requests, 1);
        assert_eq!(preview.session.content_instances, 1);
        let retained = preview.clone();
        let preview_bytes = serde_json::to_vec(&preview).unwrap();
        let apply_request = ObservationDeleteApplyRequestV2 {
            accepted_digest: preview.change_digest.clone(),
            preview: preview.clone(),
        };
        let apply_digest = CanonicalDigest::of(&apply_request).unwrap();
        let before = state(&pool, &workspace, &epoch, &preview.change_digest, &apply_digest).await;
        assert_eq!(before["apply_grants"], 0);
        assert_eq!(before["storage"]["requests"], 1);
        assert_eq!(before["storage"]["content"], 1);
        assert_eq!(before["storage"]["revision"], preview.session.store_revision);
        for field in ["request_tombstones", "session_tombstones", "jobs", "outbox", "barriers"] {
            assert_eq!(before["storage"][field], 0, "{field}");
        }
        for field in ["original_job", "original_outbox", "original_barrier"] {
            assert_eq!(before["storage"][field], false, "{field}");
        }
        let first = session.deletion_apply(preview.clone()).await.unwrap();
        assert_eq!(serde_json::to_vec(&preview).unwrap(), preview_bytes);
        let after_first = state(&pool, &workspace, &epoch, &preview.change_digest, &apply_digest).await;
        assert_eq!(after_first["apply_grants"], 1);
        assert_eq!(after_first["distinct_apply_grants"], 1);
        let replay = session.deletion_apply(preview).await.unwrap();
        let after_replay = state(&pool, &workspace, &epoch, &retained.change_digest, &apply_digest).await;
        assert_eq!(after_replay["apply_grants"], 2);
        assert_eq!(after_replay["distinct_apply_grants"], 2);
        assert_eq!(after_first["storage"], after_replay["storage"]);
        assert_eq!(first.session, replay.session);
        assert_eq!(first.session.new_store_revision, retained.session.store_revision + 1);
        let first_progress = first.distributed_cleanup.as_ref().unwrap();
        let replay_progress = replay.distributed_cleanup.as_ref().unwrap();
        let operation = retained.change_digest.as_str().strip_prefix("sha256:").unwrap();
        assert_eq!(first_progress.operation_id, operation);
        assert_eq!(replay_progress.operation_id, operation);
        assert_eq!(first_progress.deletion_sequence, replay_progress.deletion_sequence);
        assert_eq!(first_progress.session_generation, replay_progress.session_generation);
        assert_eq!(first_progress.deletion_sequence, 1);
        assert_eq!(first_progress.session_generation, 1);
        assert!(first_progress.local_committed && replay_progress.local_committed);
        assert!(!replay_progress.shared_cleanup_complete);
        for field in ["request_tombstones", "session_tombstones", "jobs", "outbox", "barriers"] {
            assert_eq!(after_replay["storage"][field], 1, "{field}");
        }
        for field in ["original_job", "original_outbox", "original_barrier"] {
            assert_eq!(after_replay["storage"][field], true, "{field}");
        }
        assert_eq!(after_replay["storage"]["requests"], 0);
        assert_eq!(after_replay["storage"]["content"], 0);
        assert_eq!(after_replay["storage"]["revision"], first.session.new_store_revision);
        assert_eq!(after_replay["storage"]["deletion_head"], first_progress.deletion_sequence.to_string());
        assert_eq!(after_replay["storage"]["component_head"], first_progress.deletion_sequence.to_string());
        let mut changed = retained.clone();
        changed.change_digest = CanonicalDigest::of_bytes(b"changed-retained-preview");
        assert!(session.deletion_apply(changed).await.is_err());
        let mut foreign = retained.clone();
        foreign.session.spec.workspace_id = WorkspaceId::default();
        assert!(session.deletion_apply(foreign).await.is_err());
        assert_eq!(
            state(&pool, &workspace, &epoch, &retained.change_digest, &apply_digest).await["storage"],
            after_replay["storage"]
        );
        json!({
            "scope":"native management authority and PG retained-preview retry; test-only seeded observation, no model or Redis receipt",
            "pid":std::process::id(),"workspace":workspace,"control_epoch":epoch,"preview_digest":retained.change_digest,
            "apply_digest":apply_digest,"preview_calls":1,"same_preview_apply_calls":2,
            "distinct_production_apply_grants":2,"first":first,"replay":replay,
            "before":before,"after_first":after_first,"after_replay":after_replay,
            "changed_digest":"rejected","foreign_workspace":"rejected"
        })
    });
    management.shutdown();
    management.join(Duration::from_secs(5)).unwrap();
    diagnostics.shutdown();
    pg.evidence("t34-native-retained-preview.json", &evidence);
}
