//! Upgrade the bounded grants written by 228c54025 through the actual DB CLI.
use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an exclusive owned PostgreSQL 16.16 TLS fixture"]
async fn real_pg_join_grant_upgrade_keeps_only_live_grants_and_preserves_registered_nodes() {
    let fixture = Fixture::load();
    let db = fixture.operator().await;
    let schema = format!("join_upgrade_{}", std::process::id());
    db.batch_execute(&format!(
        "CREATE SCHEMA {schema} AUTHORIZATION hiroute_migrate"
    ))
    .await
    .unwrap();
    let bootstrap = || {
        fixture.command(
            &schema,
            &[
                "bootstrap-gateway-sync",
                "--runtime-role",
                "hiroute_runtime",
            ],
            "migrate",
        )
    };
    output(bootstrap(), true).await;
    let columns = format!(
        "SELECT count(*) FROM information_schema.columns WHERE table_schema='{schema}' AND table_name='enterprise_node_join_grants' AND column_name IN ('expires_at_ms','max_nodes','used_nodes')"
    );
    assert_eq!(
        db.query_one(&columns, &[]).await.unwrap().get::<_, i64>(0),
        0
    );
    // A partial layout must never be interpreted as a grant with no restrictions.
    db.batch_execute(&format!("ALTER TABLE {schema}.enterprise_node_join_grants ADD COLUMN max_nodes integer NOT NULL CHECK(max_nodes BETWEEN 1 AND 1000)")).await.unwrap();
    output(bootstrap(), false).await;
    assert_eq!(
        db.query_one(&columns, &[]).await.unwrap().get::<_, i64>(0),
        1
    );
    db.batch_execute(&format!(
        "ALTER TABLE {schema}.enterprise_node_join_grants
           ADD COLUMN expires_at_ms bigint NOT NULL CHECK(expires_at_ms>created_at_ms),
           ADD COLUMN used_nodes integer NOT NULL DEFAULT 0 CHECK(used_nodes BETWEEN 0 AND max_nodes);
         INSERT INTO {schema}.enterprise_workspaces VALUES ('ws','Existing','active',1,1);
         INSERT INTO {schema}.enterprise_node_join_grants
             (grant_id,workspace_id,token_hash,created_at_ms,expires_at_ms,max_nodes,used_nodes,revoked)
         VALUES ('live','ws',decode(repeat('11',32),'hex'),1,9223372036854775807,2,1,false),
                ('expired','ws',decode(repeat('22',32),'hex'),1,2,8,1,false),
                ('exhausted','ws',decode(repeat('33',32),'hex'),1,9223372036854775807,1,1,false),
                ('disabled','ws',decode(repeat('44',32),'hex'),1,9223372036854775807,8,1,true);
         INSERT INTO {schema}.enterprise_gateway_nodes(node_id,workspace_id,grant_id,key_hash,created_at_ms)
           SELECT encode(token_hash,'hex'),workspace_id,grant_id,token_hash,1 FROM {schema}.enterprise_node_join_grants;"
    )).await.unwrap();

    let config = fixture.pg_config("runtime", &schema);
    let directory = hiroute_management_storage::workspace_directory::PgWorkspaceDirectory::new(
        PgControlRepository::open(config.clone(), WorkspaceId::parse("ws").unwrap()).unwrap(),
    );
    assert!(directory.require_schema().is_err());
    output(bootstrap(), true).await;
    output(bootstrap(), true).await;
    directory.require_schema().unwrap();
    assert_eq!(
        db.query_one(&columns, &[]).await.unwrap().get::<_, i64>(0),
        0
    );
    let pool = PgPool::open(config).await.unwrap();
    for (name, byte, disabled) in [
        ("live", 0x11, false),
        ("expired", 0x22, true),
        ("exhausted", 0x33, true),
        ("disabled", 0x44, true),
    ] {
        let old_key = [byte; 32];
        let old_id = format!("{byte:02x}").repeat(32);
        let row = db.query_one(&format!("SELECT revoked, token_hash FROM {schema}.enterprise_node_join_grants WHERE grant_id=$1"),&[&name]).await.unwrap();
        assert_eq!(row.get::<_, bool>(0), disabled);
        assert_eq!(row.get::<_, Vec<u8>>(1), old_key);
        assert!(
            pool.authorize_node(&old_id, &old_key)
                .await
                .unwrap()
                .is_some()
        );
        for n in [1, 2, 3] {
            let key = [byte + n; 32];
            let id = format!("{:02x}", byte + n).repeat(32);
            assert_eq!(
                pool.enroll_node(&old_key, &key, &id, Some("ws"))
                    .await
                    .unwrap()
                    .is_some(),
                !disabled
            );
        }
    }
    drop(pool);
    drop(directory);
    db.batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}
