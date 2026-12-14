//! Owned post-retirement snapshots only; no user data or source paths are opened.
use super::*;
use crate::test_common as common;
use hiroute_domain::{ObservationPrincipalV1, ProtectedSecret};
use hiroute_local_storage::LocalStorageSet;
use hiroute_observation::{DigestAuthority, LocalObservationStore};
use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

#[test]
#[ignore = "requires owned native PG fixture; run only after unified implementation closes"]
fn mapped_capacity_phases_resume_through_real_maintenance_without_reviving_or_archiving_requests() {
    let fixture = common::Fixture::load_native();
    let mut config = fixture.config("migrate");
    config.schema = format!(
        "t96_capacity_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    fixture.operator_sql(&format!(
        "CREATE SCHEMA \"{}\" AUTHORIZATION hiroute_migrate",
        config.schema
    ));
    let runtime = fixture.runtime();
    runtime.block_on(async {
        let pool = PgPool::open(config.clone()).await.unwrap();
        pool.bootstrap_gateway_sync("hiroute_runtime")
            .await
            .unwrap();
        pool.install_tier1_schema().await.unwrap();
        pool.install_observation_query_schema().await.unwrap();
    });
    drop(runtime);
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("source");
    let scratch = temporary.path().join("scratch");
    std::fs::create_dir(&scratch).unwrap();
    drop(LocalStorageSet::open_for_daemon_startup(&root).unwrap());
    let workspace = WorkspaceId::parse("capacity/workspace").unwrap();
    hiroute_platform::durable::write_private_new(&root.join("observation-hmac-key"), &[7; 32])
        .unwrap();
    drop(
        LocalObservationStore::open(root.join("observation"), DigestAuthority::new([7; 32]))
            .unwrap(),
    );
    // This is the exact committed post-retirement shape: membership is absent,
    // its request barrier exists, and cleanup may have reached any known phase.
    let digest = format!("blob-{}", "ab".repeat(32));
    // Python's SQLite fixture writer avoids adding a SQLite dependency to the
    // management runtime. Every opened path is below this owned temporary root.
    assert!(std::process::Command::new("python3").arg("-c").arg(r#"
import pathlib, sqlite3, sys
root, workspace, digest = pathlib.Path(sys.argv[1]), sys.argv[2], sys.argv[3]
with sqlite3.connect(root / 'live/control.db') as db:
    db.execute('INSERT INTO workspace_revision_heads(workspace_id,revision) VALUES(?,0)', (workspace,))
with sqlite3.connect(root / 'observation/activity.db') as db:
    db.execute("INSERT INTO sessions(workspace_id,session_id,started_at_ms,updated_at_ms) VALUES(?,'capacity-session',100,1000)", (workspace,))
    for index, step in enumerate((0,1,2,22)):
        request = f'capacity-request-{index}'
        db.execute("INSERT INTO observation_capacity_pending_v5(workspace,request,session,step) VALUES(?,?,'capacity-session',?)", (workspace, request, step))
        db.execute('INSERT INTO observation_request_tombstones_v2(workspace_id,request_id,deleted_ms) VALUES(?,?,1000)', (workspace, request))
    db.execute('INSERT INTO observation_capacity_blobs_v5(workspace,digest) VALUES(?,?)', (workspace, digest))
"#).arg(&root).arg(workspace.as_str()).arg(&digest).status().unwrap().success());
    let source = OfflineImportSource::open(&root, &scratch, 1500, &ObservationVerifier).unwrap();
    let key = SnapshotProtectionKey::new(ProtectedSecret::new(vec![9; 32]).unwrap()).unwrap();
    let target = OfflineImportTarget::open(config.clone(), key.clone()).unwrap();
    target.stage(&source).unwrap();
    target.map_control(&source).unwrap();
    target.map_content(&source, &[7; 32]).unwrap();
    let mut db = target.runtime.block_on(target.pool.get()).unwrap();
    let tx = target.runtime.block_on(db.transaction()).unwrap();
    target.map_capacity_pending(&tx, source.manifest()).unwrap();
    let epoch = target.epoch(&tx, workspace.as_str()).unwrap();
    let jobs_table = format!("{}.observation_query_capacity_request", config.schema);
    let acl = target.runtime.block_on(tx.query_one("SELECT has_table_privilege('hiroute_runtime',$1,'INSERT'),has_column_privilege('hiroute_runtime',$1,'source_id','UPDATE'),has_column_privilege('hiroute_runtime',$1,'completed','UPDATE')",&[&jobs_table])).unwrap();
    assert!(!acl.get::<_, bool>(0));
    assert!(!acl.get::<_, bool>(1));
    assert!(acl.get::<_, bool>(2));
    let row = target.runtime.block_on(tx.query_one("SELECT count(*),bool_and(NOT completed AND target_step=0) FROM observation_query_capacity_request",&[])).unwrap();
    assert_eq!(row.get::<_, i64>(0), 4);
    assert!(row.get::<_, bool>(1));
    let row = target.runtime.block_on(tx.query_one("SELECT count(*) FROM observation_query_tombstone WHERE session_id='capacity-session' AND NOT content_only AND NOT delete_rollups",&[])).unwrap();
    assert_eq!(row.get::<_, i64>(0), 4);
    // A durable queue row cannot override missing logical retirement authority.
    target
        .runtime
        .block_on(tx.execute(
            "DELETE FROM observation_query_tombstone WHERE request_id='capacity-request-0'",
            &[],
        ))
        .unwrap();
    assert!(
        target
            .reconcile_capacity_pending(&tx, source.manifest())
            .is_err()
    );
    target.runtime.block_on(tx.rollback()).unwrap();
    assert!(target.reconcile(&source, true).unwrap().ready);
    drop(source);
    drop(target);
    let runtime = fixture.runtime();
    runtime.block_on(async {
        let pool = PgPool::open(config.clone()).await.unwrap();
        let mut db = pool.get().await.unwrap(); let tx = db.transaction().await.unwrap();
        crate::observation_query::ingest::lock(&tx,workspace.as_str(),&epoch).await.unwrap();
        tx.execute("INSERT INTO observation_query_fact(workspace,control_epoch,request_id,stream_id,sequence,safe_fact) SELECT $1,$2,'capacity-request-0',-1,n,'{}' FROM generate_series(1,300) n",&[&workspace.as_str(),&epoch]).await.unwrap();
        tx.execute("INSERT INTO observation_query_legacy_session(workspace,control_epoch,session_id,agent_id,correlation,started_at_ms,updated_at_ms,facts_completeness,content_completeness) VALUES($1,$2,'survivor-session','','unproven',2000,2000,'complete','complete')",&[&workspace.as_str(),&epoch]).await.unwrap();
        tx.execute("INSERT INTO observation_query_request(workspace,control_epoch,request_id,session_id,turn_id,facts_completeness,started_at_ms,updated_at_ms,summary) VALUES($1,$2,'capacity-survivor','survivor-session','survivor-turn','complete',2000,2000,'{}')",&[&workspace.as_str(),&epoch]).await.unwrap();
        let page = serde_json::json!({"original_digest":digest}).to_string();
        for request in ["capacity-request-0","capacity-orphan","capacity-survivor"] {
            tx.execute("INSERT INTO observation_query_content(workspace,control_epoch,request_id,content_id,page,expires_at_ms) VALUES($1,$2,$3,$3,$4,100000)",&[&workspace.as_str(),&epoch,&request,&page]).await.unwrap();
            tx.execute("INSERT INTO observation_query_content_chunk(workspace,control_epoch,request_id,content_id,ordinal,start_byte,body,search_start,folded,offsets,grams) VALUES($1,$2,$3,$3,0,0,'synthetic body',0,'synthetic body',''::bytea,ARRAY[]::text[])",&[&workspace.as_str(),&epoch,&request]).await.unwrap();
        }
        tx.execute("INSERT INTO observation_query_content(workspace,control_epoch,request_id,content_id,page,expires_at_ms) VALUES('other-workspace','other-epoch','other-request','other-content',$1,100000)",&[&page]).await.unwrap();
        tx.execute("INSERT INTO observation_query_archive(workspace,control_epoch,session_id,day,aggregate) VALUES($1,$2,'existing-capacity-archive',0,'{}')",&[&workspace.as_str(),&epoch]).await.unwrap();
        // A small committed pass can stop halfway and survive adapter reopen.
        assert_eq!(crate::observation_query::capacity_import::drain(&tx,workspace.as_str(),&epoch,1).await.unwrap(),1);
        tx.commit().await.unwrap();
    });
    drop(runtime);
    let mut serving = fixture.config("runtime");
    serving.schema = config.schema.clone();
    let store = crate::observation_query::PgObservationStore::open(
        serving,
        epoch.clone(),
        Arc::new(DigestAuthority::new([7; 32])),
    )
    .unwrap();
    let principal = ObservationPrincipalV1::local_user(workspace.clone());
    for _ in 0..12 {
        assert_eq!(store.run_retention(&principal, 1500).unwrap(), 0);
    }
    drop(store);
    let runtime = fixture.runtime();
    runtime.block_on(async {
        let pool = PgPool::open(config).await.unwrap(); let db = pool.get().await.unwrap();
        let row = db.query_one("SELECT (SELECT count(*) FROM observation_query_capacity_request WHERE completed),(SELECT count(*) FROM observation_query_capacity_blob WHERE completed),(SELECT count(*) FROM observation_query_fact WHERE request_id='capacity-request-0'),(SELECT count(*) FROM observation_query_content),(SELECT count(*) FROM observation_query_archive)",&[]).await.unwrap();
        assert_eq!(row.get::<_,i64>(0),4); assert_eq!(row.get::<_,i64>(1),1); assert_eq!(row.get::<_,i64>(2),0); assert_eq!(row.get::<_,i64>(3),2); assert_eq!(row.get::<_,i64>(4),1);
        assert_eq!(db.query_one("SELECT request_id FROM observation_query_content WHERE workspace=$1",&[&workspace.as_str()]).await.unwrap().get::<_,String>(0),"capacity-survivor");
        assert_eq!(db.query_one("SELECT count(*) FROM observation_query_content WHERE workspace='other-workspace'",&[]).await.unwrap().get::<_,i64>(0),1);
    });
}
