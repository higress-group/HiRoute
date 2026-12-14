//! Explicitly seeded closed-target component checks, not an application restore
//! receipt. Actual acceptance invokes the deployable CLI on a genuine prepare.
#[allow(dead_code)]
#[path = "repository/common.rs"]
mod common;
use hiroute_management_storage::{PgPool, observation_query::RecoveryReadQualification};
use hiroute_observation::DigestAuthority;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

fn pin(plan: &Value) -> String {
    let mut canonical = plan.clone();
    canonical.sort_all_objects();
    format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&canonical).unwrap())
    )
}

#[test]
#[ignore = "requires fresh owned native PostgreSQL16 fixture; seeded operator component only"]
fn closed_target_qualifies_production_binding_without_opening_admission_or_writing() {
    let f = common::Fixture::load_native();
    f.bootstrap();
    f.runtime().block_on(async {
        let migrate = PgPool::open(f.config("migrate")).await.unwrap();
        migrate
            .bootstrap_gateway_sync("hiroute_runtime")
            .await
            .unwrap();
        migrate.install_tier1_schema().await.unwrap();
        migrate.install_observation_query_schema().await.unwrap();
        migrate.close();
    });
    let mut config = f.config("runtime");
    config.username = "hiroute_operator".into();
    config.password_file = f.root.join("secrets/operator.password");
    config.pool_max_size = 1;
    f.runtime().block_on(async {
        let pool=PgPool::open(config).await.unwrap();
        let db=pool.get().await.unwrap();
        let physical=db.query_one("SELECT current_database(),oid::text,(pg_control_system()).system_identifier::text FROM pg_database WHERE datname=current_database()",&[]).await.unwrap();
        let workspace=common::workspace();
        let old="operator-checkpoint";
        let current="operator-next";
        let recovery="8ef7d768-0a58-4cad-a358-dcc38f423789";
        let authority=DigestAuthority::new([47;32]);
        let fingerprint=authority.worker_cursor_signature("postgres-observation-authority/v1",
            serde_json::to_string(&(workspace.as_str(),old)).unwrap().as_bytes());
        db.batch_execute("SET search_path=hiroute,pg_catalog; CREATE SCHEMA hiroute_recovery; REVOKE ALL ON SCHEMA hiroute_recovery FROM PUBLIC; CREATE TABLE hiroute_recovery.transitions(side text,recovery_id uuid,receipt jsonb,readiness jsonb)").await.unwrap();
        db.execute("INSERT INTO workspace_revision_heads(workspace_id) VALUES($1)",&[&workspace.as_str()]).await.unwrap();
        db.execute("INSERT INTO gateway_control_epochs(workspace_id,control_epoch,previous_control_epoch,recovery_id,recovery_ready) VALUES($1,$2,NULL,NULL,false),($1,$3,$2,$4,false)",&[&workspace.as_str(),&old,&current,&recovery]).await.unwrap();
        db.execute("INSERT INTO gateway_sync_workspaces(workspace_id,control_epoch,protection_key_id) VALUES($1,$2,'component-fixture')",&[&workspace.as_str(),&current]).await.unwrap();
        db.batch_execute("CREATE TABLE observation_recovery_lineage(workspace text,control_epoch text,recovery_id text,checkpoint_control_epoch text,checkpoint_inventory_sha256 text,read_epochs text[]); REVOKE ALL ON observation_recovery_lineage FROM PUBLIC,hiroute_runtime; GRANT SELECT ON observation_recovery_lineage TO hiroute_runtime").await.unwrap();
        db.execute("INSERT INTO observation_recovery_lineage VALUES($1,$2,$3,$4,repeat('a',64),$5)",&[&workspace.as_str(),&current,&recovery,&old,&vec![old,current]]).await.unwrap();
        db.execute("INSERT INTO observation_query_authority(workspace,control_epoch,fingerprint) VALUES($1,$2,$3)",&[&workspace.as_str(),&old,&fingerprint]).await.unwrap();
        let plan=json!({"workspace":workspace,"schema":"hiroute","next_epoch":current,
            "read_epochs":[old,current],"recovery_id":recovery,"observation_queries":true,
            "target":{"database":physical.get::<_,String>(0),"database_oid":physical.get::<_,String>(1),"system_identifier":physical.get::<_,String>(2)}});
        db.execute("INSERT INTO hiroute_recovery.transitions VALUES('target',$1::text::uuid,$2::text::jsonb,NULL)",&[&recovery,&plan.to_string()]).await.unwrap();
        let plan_sha256=pin(&plan);
        let mut input=RecoveryReadQualification{prepared:json!({"phase":"prepared","plan":plan,"plan_sha256":plan_sha256}),plan_sha256,runtime_role:"hiroute_runtime".into()};
        drop(db);
        // An ordinary open database cannot yield a restore-owner proof.
        assert!(pool.qualify_observation_recovery(&input,&authority).await.is_err());
        let db=pool.get().await.unwrap();
        db.batch_execute("ALTER DATABASE hiroute_enterprise CONNECTION LIMIT 0").await.unwrap();
        drop(db);
        // A replaced plan or physical target must be rejected, never re-bound.
        let expected=input.plan_sha256.clone();
        input.plan_sha256="0".repeat(64);
        assert!(pool.qualify_observation_recovery(&input,&authority).await.is_err());
        input.plan_sha256=expected;
        let receipt=pool.qualify_observation_recovery(&input,&authority).await.unwrap();
        assert_eq!(receipt.read_epochs,vec![old,current]);
        assert_eq!(receipt.evidence["consumer"]["normal_admission_refused"],true);
        assert_eq!(receipt.evidence["rollback"],true);
        assert_eq!(receipt.evidence["consumer"]["projection"]["projected_historical_requests"],0);
        // Ordinary state remains fenced and no current authority/projection was installed.
        let db=pool.get().await.unwrap();
        let state=db.query_one("SELECT recovery_ready,(SELECT count(*) FROM observation_query_authority WHERE control_epoch=$1) FROM gateway_control_epochs WHERE control_epoch=$1",&[&current]).await.unwrap();
        assert!(!state.get::<_,bool>(0));
        assert_eq!(state.get::<_,i64>(1),0);
        db.batch_execute("ALTER DATABASE hiroute_enterprise CONNECTION LIMIT -1").await.unwrap();
        drop(db);
        pool.close();
    });
    f.control("stop");
}
