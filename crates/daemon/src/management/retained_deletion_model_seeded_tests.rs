//! Explicit native continuation of a stopped, real-model-populated owned fixture.
//! The seed driver owns public Console failure evidence; this case retains the
//! exact preview through a real PG connection loss with production host grants.
use super::*;
use std::path::Path;

struct StopPg<'a>(&'a common::Fixture);
impl Drop for StopPg<'_> {
    fn drop(&mut self) {
        self.0.control("stop");
    }
}

#[test]
#[ignore = "requires an exclusive stopped actual-model PG seed and native management authority"]
fn model_seeded_preview_survives_pg_disconnect_and_replays_once() {
    const NAME: &str = "management::retained_deletion_tests::model_seeded::model_seeded_preview_survives_pg_disconnect_and_replays_once";
    if crate::test_support::isolated_ignored_agent_home(NAME) {
        return;
    }
    let pg = common::Fixture::load_native();
    let seed: Value = serde_json::from_slice(
        &std::fs::read(
            std::env::var_os("HIROUTE_T34_MODEL_SEED").expect("actual model seed receipt"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(seed["schema"], "hiroute.t34-actual-model-seed/v1");
    assert_eq!(seed["pg_root"].as_str().unwrap(), pg.root.to_str().unwrap());
    assert_eq!(seed["model_calls"], 1);
    assert_eq!(seed["supplier_posts"], 1);
    assert_eq!(seed["actors_stopped"], true);
    assert_eq!(seed["public_pg_failure_confirmed"], true);
    let workspace = WorkspaceId::parse(seed["workspace"].as_str().unwrap()).unwrap();
    assert_ne!(workspace, WorkspaceId::default());
    let session_id = SessionId::parse(seed["session_id"].as_str().unwrap()).unwrap();
    let request_id = seed["request_id"].as_str().unwrap();
    let epoch = seed["control_epoch"].as_str().unwrap();
    assert!(!pg.root.join("data/postmaster.pid").exists());
    pg.control("start");
    let _stop_pg = StopPg(&pg);
    let directory = crate::test_support::private_tempdir();
    let root = directory.path().canonicalize().unwrap();
    let assets = root.join("assets");
    std::fs::create_dir(&assets).unwrap();
    std::fs::write(assets.join("index.html"), "T34 actual-model continuation").unwrap();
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
        diagnostics,
        ManagementStartOptions {
            observation: EnterpriseObservationPorts::postgres(
                SnapshotProtectionKey::read(Path::new(
                    seed["protection_key_file"].as_str().unwrap(),
                ))
                .unwrap(),
                Path::new(seed["cursor_key_file"].as_str().unwrap()),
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
    let evidence = pg.runtime().block_on(async {
        let pool = PgPool::open(pg.config("runtime")).await.unwrap();
        let db = pool.get().await.unwrap();
        let actual = db
            .query_one(
                "SELECT session_id, outcome, facts_completeness, \
                 (SELECT count(*) FROM observation_query_content c WHERE \
                  (c.workspace,c.control_epoch,c.request_id)=(r.workspace,r.control_epoch,r.request_id)) \
                 FROM observation_query_request r WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",
                &[&workspace.as_str(), &epoch, &request_id],
            )
            .await
            .unwrap();
        assert_eq!(actual.get::<_, String>(0), session_id.as_str());
        assert_eq!(actual.get::<_, String>(1), "accepted");
        assert_eq!(actual.get::<_, String>(2), "complete");
        assert!(actual.get::<_, i64>(3) > 0, "actual model content must exist");
        drop(db);
        let preview = session
            .deletion_preview(SessionDeletionSpecV1 {
                workspace_id: workspace.clone(),
                session_id,
                data_class: DeletionDataClass::FactsAndContent,
                delete_rollups: false,
            })
            .await
            .unwrap();
        assert_eq!(preview.session.requests, 1);
        assert!(preview.session.content_instances > 0);
        let original = serde_json::to_vec(&preview).unwrap();
        let apply_digest = CanonicalDigest::of(&ObservationDeleteApplyRequestV2 {
            accepted_digest: preview.change_digest.clone(),
            preview: preview.clone(),
        })
        .unwrap();
        let before = state(&pool, &workspace, epoch, &preview.change_digest, &apply_digest).await;
        for field in ["request_tombstones", "session_tombstones", "jobs", "outbox", "barriers"] {
            assert_eq!(before["storage"][field], 0, "{field}");
        }
        // This runs after local erasure in the same outer transaction. Killing
        // the current backend drops its real connection and rolls back all rows.
        pg.operator_sql(&format!(
            "CREATE FUNCTION hiroute.t34_disconnect_owned() RETURNS trigger LANGUAGE plpgsql AS \
             $$ BEGIN PERFORM pg_terminate_backend(pg_backend_pid()); RETURN NEW; END $$; \
             CREATE TRIGGER t34_disconnect_owned BEFORE INSERT ON hiroute.deletion_compensation \
             FOR EACH ROW WHEN (NEW.workspace='{}') EXECUTE FUNCTION hiroute.t34_disconnect_owned();",
            workspace.as_str()
        ));
        let failed = session.deletion_apply(preview.clone()).await;
        assert!(failed.is_err(), "disconnected transaction cannot return local success");
        pg.operator_sql("DROP TRIGGER t34_disconnect_owned ON hiroute.deletion_compensation; DROP FUNCTION hiroute.t34_disconnect_owned();");
        let after_failure =
            state(&pool, &workspace, epoch, &preview.change_digest, &apply_digest).await;
        assert_eq!(after_failure["storage"], before["storage"]);
        assert_eq!(after_failure["apply_grants"], 1);
        let first = session.deletion_apply(preview.clone()).await.unwrap();
        let after_first =
            state(&pool, &workspace, epoch, &preview.change_digest, &apply_digest).await;
        let replay = session.deletion_apply(preview.clone()).await.unwrap();
        let after_replay =
            state(&pool, &workspace, epoch, &preview.change_digest, &apply_digest).await;
        assert_eq!(serde_json::to_vec(&preview).unwrap(), original);
        assert_eq!(after_first["storage"], after_replay["storage"]);
        assert_eq!(after_first["apply_grants"], 2);
        assert_eq!(after_replay["apply_grants"], 3);
        assert_eq!(after_replay["distinct_apply_grants"], 3);
        assert_eq!(first.session, replay.session);
        assert_eq!(first.distributed_cleanup, replay.distributed_cleanup);
        let progress = replay.distributed_cleanup.as_ref().unwrap();
        let operation = preview.change_digest.as_str().strip_prefix("sha256:").unwrap();
        assert_eq!(progress.operation_id, operation);
        assert!(progress.local_committed);
        assert!(!progress.shared_cleanup_complete);
        assert_eq!(progress.deletion_sequence, 1);
        assert_eq!(progress.session_generation, 1);
        assert_eq!(after_replay["storage"]["revision"], preview.session.store_revision + 1);
        assert_eq!(after_replay["storage"]["requests"], 0);
        assert_eq!(after_replay["storage"]["content"], 0);
        for field in ["request_tombstones", "session_tombstones", "jobs", "outbox", "barriers"] {
            assert_eq!(after_replay["storage"][field], 1, "{field}");
        }
        for field in ["original_job", "original_outbox", "original_barrier"] {
            assert_eq!(after_replay["storage"][field], true, "{field}");
        }
        json!({
            "scope":"actual model-populated PG, native ProductSession authority; no observation seeding, model retry or Redis completion claim",
            "workspace":workspace,"control_epoch":epoch,"original_request_id":request_id,
            "seed":seed,"preview":preview,"failed_apply":format!("{failed:?}"),
            "preview_calls":1,"same_preview_apply_calls":3,"genuine_distinct_apply_grants":3,
            "fault":"pg_terminate_backend(pg_backend_pid()) at outbox insert, after local erase before COMMIT",
            "before":before,"after_failure":after_failure,"first":first,"replay":replay,
            "after_first":after_first,"after_replay":after_replay
        })
    });
    management.shutdown();
    management.join(Duration::from_secs(5)).unwrap();
    pg.evidence("t34-model-seeded-retained-preview.json", &evidence);
}
