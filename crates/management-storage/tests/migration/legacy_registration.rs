use super::*;
use hiroute_management_storage::PgError;

// The claim_uid column and explicit historical values reproduce the retained
// enterprise development layout at 93e4277cb. This is not a released PG format.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an exclusive owned PostgreSQL 16.16 TLS fixture"]
async fn real_pg_retained_claim_upgrade_is_atomic_idempotent_and_preserves_authority() {
    let fixture = Fixture::load();
    let operator = fixture.operator().await;
    let schema = format!("direct_claim_{}", std::process::id());
    operator
        .batch_execute(&format!(
            "CREATE SCHEMA {schema} AUTHORIZATION hiroute_migrate"
        ))
        .await
        .unwrap();
    let bootstrap = || {
        fixture.command(
            &schema,
            &["bootstrap-observation", "--runtime-role", "hiroute_runtime"],
            "migrate",
        )
    };
    output(bootstrap(), true).await;
    let migration = PgPool::open(fixture.pg_config("migrate", &schema))
        .await
        .unwrap();
    let runtime = PgPool::open(fixture.pg_config("runtime", &schema))
        .await
        .unwrap();
    assert!(!operator.query_one(
        "SELECT EXISTS(SELECT FROM pg_proc p JOIN pg_namespace n ON n.oid=p.pronamespace WHERE n.nspname=$1 AND p.proname='mw_legacy_direct_claim')", &[&schema],
    ).await.unwrap().get::<_,bool>(0), "fresh installations need no historical adapter");

    // Retain old records and constraints, and emulate the pre-directory database.
    operator.batch_execute(&format!(
        "ALTER TABLE {schema}.observation_tier2_grant ADD COLUMN claim_uid text NOT NULL; \
         CREATE UNIQUE INDEX observation_tier2_grant_volume ON {schema}.observation_tier2_grant(workspace,control_epoch,claim_uid,channel) WHERE NOT revoked; \
         INSERT INTO {schema}.observation_tier2_grant(workspace,control_epoch,authorization_id,channel,namespace,service_account,pod_name,pod_uid,grant_digest,claim_uid) \
         VALUES('ws','epoch','direct:old','execution_fact','ns','sa','old-pod','old-uid','old-digest','original-claim'); \
         DROP TABLE {schema}.enterprise_workspace_workloads,{schema}.enterprise_workspaces"
    )).await.unwrap();
    output(bootstrap(), true).await;
    output(bootstrap(), true).await;
    let client = runtime.get().await.unwrap();
    client.batch_execute(&format!(
        "INSERT INTO {schema}.enterprise_workspaces VALUES('ws','Preserved','active',1,1); \
         INSERT INTO {schema}.enterprise_workspace_workloads VALUES('ns','sa','ws',1,true,1); \
         INSERT INTO {schema}.observation_tier2_grant(workspace,control_epoch,authorization_id,channel,namespace,service_account,pod_name,pod_uid,grant_digest) \
         VALUES('ws','epoch','direct:new','execution_fact','ns','sa','pod','uid','digest'); \
         INSERT INTO {schema}.observation_tier2_grant(workspace,control_epoch,authorization_id,channel,namespace,service_account,pod_name,pod_uid,grant_digest,revoked) \
         SELECT workspace,control_epoch,'retired-direct:old',channel,namespace,service_account,pod_name,pod_uid,grant_digest,true \
         FROM {schema}.observation_tier2_grant WHERE authorization_id='direct:new'"
    )).await.unwrap();
    let before = operator.query(&format!(
        "SELECT authorization_id,claim_uid,revoked FROM {schema}.observation_tier2_grant ORDER BY authorization_id"
    ), &[]).await.unwrap().into_iter().map(|r|(r.get::<_,String>(0),r.get::<_,String>(1),r.get::<_,bool>(2))).collect::<Vec<_>>();
    assert_eq!(
        before,
        vec![
            ("direct:new".into(), "direct:new".into(), false),
            ("direct:old".into(), "original-claim".into(), false),
            ("retired-direct:old".into(), "direct:new".into(), true),
        ]
    );
    assert!(!operator.query_one("SELECT has_table_privilege('hiroute_runtime',$1,'DELETE') OR has_table_privilege('hiroute_runtime',$2,'DELETE')", &[&format!("{schema}.enterprise_workspaces"),&format!("{schema}.enterprise_workspace_workloads")]).await.unwrap().get::<_,bool>(0));
    let err = client.batch_execute(&format!(
        "INSERT INTO {schema}.observation_tier2_grant(workspace,control_epoch,authorization_id,channel,namespace,service_account,pod_name,pod_uid,grant_digest) \
         VALUES('ws','epoch','unsupported','execution_fact','ns','sa','bad','bad','bad')"
    )).await.unwrap_err();
    assert_eq!(
        err.code(),
        Some(&tokio_postgres::error::SqlState::NOT_NULL_VIOLATION)
    );
    // A retired Direct identity cannot borrow another workload's claim.
    assert!(client.batch_execute(&format!(
        "INSERT INTO {schema}.observation_tier2_grant(workspace,control_epoch,authorization_id,channel,namespace,service_account,pod_name,pod_uid,grant_digest,revoked) \
         VALUES('ws','epoch','retired-direct:foreign','execution_fact','other','sa','pod','uid','digest',true)"
    )).await.is_err());
    drop(client);

    // Recreate the previously deployed helper under its original migration owner.
    operator.batch_execute(&format!(
        "SET ROLE hiroute_migrate; CREATE OR REPLACE FUNCTION {schema}.mw_legacy_direct_claim() RETURNS trigger \
         LANGUAGE plpgsql SECURITY INVOKER SET search_path=pg_catalog AS $$ BEGIN \
         IF NEW.authorization_id LIKE 'direct:%' THEN NEW.claim_uid:=NEW.authorization_id; END IF; \
         RETURN NEW; END $$; RESET ROLE"
    )).await.unwrap();
    // Adopt the exact same object names used by the prior manual upgrade.
    // Repeated installation keeps existing records, directory and DML grants.
    output(bootstrap(), true).await;
    let after = operator.query(&format!("SELECT authorization_id,claim_uid,revoked FROM {schema}.observation_tier2_grant ORDER BY authorization_id"), &[]).await.unwrap().into_iter().map(|r|(r.get::<_,String>(0),r.get::<_,String>(1),r.get::<_,bool>(2))).collect::<Vec<_>>();
    assert_eq!(after, before);
    assert_eq!(operator.query_one(&format!("SELECT display_name FROM {schema}.enterprise_workspaces WHERE workspace_id='ws'"), &[]).await.unwrap().get::<_,String>(0),"Preserved");
    operator.batch_execute(&format!(
        "ALTER TABLE {schema}.observation_tier2_grant ALTER COLUMN claim_uid SET DEFAULT 'unexpected'; \
         DROP INDEX {schema}.deletion_compensation_replica_pending"
    )).await.unwrap();
    assert_eq!(
        migration.install_observation_query_schema().await,
        Err(PgError::Schema)
    );
    assert!(
        operator
            .query_one(
                "SELECT to_regclass($1) IS NULL",
                &[&format!("{schema}.deletion_compensation_replica_pending")]
            )
            .await
            .unwrap()
            .get::<_, bool>(0),
        "failed upgrade rolls back preceding DDL"
    );
    operator
        .batch_execute(&format!(
            "ALTER TABLE {schema}.observation_tier2_grant ALTER COLUMN claim_uid DROP DEFAULT"
        ))
        .await
        .unwrap();
    output(bootstrap(), true).await;
    runtime.probe().await.unwrap();
    drop(runtime);
    drop(migration);
    operator
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}
