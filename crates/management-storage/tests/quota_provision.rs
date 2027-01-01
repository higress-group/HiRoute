//! Real PostgreSQL authority and privilege checks for retired quota cleanup.
#[allow(dead_code)]
#[path = "repository/common.rs"]
mod common;

use common::Fixture;
use hiroute_control_protocol::snapshots::KeySpendingBudgetV1;
use hiroute_domain::{CanonicalDigest, KeyBudgetDefinitionV1};
use hiroute_management_storage::{
    PgPool,
    quota_provision::{QuotaProvisionError as Error, QuotaProvisionGrant, companion_schema},
};

fn literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn insert_grant(
    server: &Fixture,
    grant: &QuotaProvisionGrant,
    claimed: bool,
    corrupt_digest: bool,
) {
    let schema = companion_schema("hiroute");
    let definition: KeyBudgetDefinitionV1 = serde_json::from_value(serde_json::json!({
        "budget_id": grant.budget_id, "revision": 1, "display_name": "Retired fixture",
        "policy": {"currency":"USD", "amount_micros":5000, "renewal":null}
    }))
    .unwrap();
    let budget = KeySpendingBudgetV1 {
        definition,
        period_id: grant.period_id.clone(),
        budget_epoch: grant.budget_epoch,
        expires_at_unix_ms: grant.expires_at_unix_ms,
    };
    let digest = if corrupt_digest {
        CanonicalDigest::of(&"wrong grant").unwrap()
    } else {
        CanonicalDigest::of(grant).unwrap()
    };
    server.operator_sql(&format!(
        "INSERT INTO \"{schema}\".quota_provision_grants(grant_id,workspace_id,redis_target,redis_prefix,ledger_address,grant_json,grant_digest,claimed) VALUES({},{},{},{},{},{},{},{claimed})",
        literal(&grant.grant_id), literal(grant.workspace_id.as_str()),
        literal(&grant.redis_target), literal(&grant.redis_prefix),
        literal(&budget.ledger_address(grant.workspace_id.as_str(), &grant.control_epoch)),
        literal(&serde_json::to_string(grant).unwrap()), literal(digest.as_str())
    ));
}

fn variant(grant: &QuotaProvisionGrant, name: &str) -> QuotaProvisionGrant {
    let mut value = grant.clone();
    value.grant_id = name.into();
    value.period_id = name.into();
    value
}

async fn retired(
    pool: &PgPool,
    grant: &QuotaProvisionGrant,
) -> Result<hiroute_management_storage::quota_provision::QuotaProvisionClaim, Error> {
    pool.retired_quota_provision(
        &grant.workspace_id,
        &grant.grant_id,
        &grant.redis_target,
        &grant.redis_prefix,
    )
    .await
}

struct DatabaseCreate<'a>(&'a Fixture);
impl Drop for DatabaseCreate<'_> {
    fn drop(&mut self) {
        self.0
            .operator_sql("REVOKE CREATE ON DATABASE hiroute_enterprise FROM hiroute_migrate");
    }
}

#[test]
#[ignore = "requires an exclusive owned PostgreSQL fixture"]
fn real_pg_retired_quota_preserves_grants_and_restricts_authority_and_privileges() {
    let server = Fixture::load();
    server.bootstrap();
    let workspace = common::workspace();
    let provisioner = format!("retired_provisioner_{}", std::process::id());
    let issuer = format!("retired_issuer_{}", std::process::id());
    let runtime_config = server.config("runtime");
    let password = std::fs::read_to_string(&runtime_config.password_file).unwrap();
    for role in [&provisioner, &issuer] {
        server.operator_sql(&format!(
            "CREATE ROLE {role} LOGIN NOINHERIT PASSWORD {}; GRANT CONNECT ON DATABASE hiroute_enterprise TO {role}",
            literal(password.trim_end())
        ));
    }
    server.operator_sql("GRANT CREATE ON DATABASE hiroute_enterprise TO hiroute_migrate");
    let create = DatabaseCreate(&server);
    server.runtime().block_on(async {
        let migration = PgPool::open(server.config("migrate")).await.unwrap();
        migration
            .bootstrap_gateway_sync("hiroute_runtime")
            .await
            .unwrap();
        migration
            .bootstrap_quota_provision(&provisioner, &issuer)
            .await
            .unwrap();
        migration
            .bootstrap_quota_provision(&provisioner, &issuer)
            .await
            .unwrap();
    });
    drop(create);
    let definition: KeyBudgetDefinitionV1 = serde_json::from_value(serde_json::json!({
        "budget_id":"retired-fixture-budget", "revision":1, "display_name":"Retired fixture",
        "policy":{"currency":"USD", "amount_micros":5000, "renewal":null}
    }))
    .unwrap();
    let grant = QuotaProvisionGrant {
        grant_id: "retired-original".into(),
        workspace_id: workspace.clone(),
        control_epoch: "retired-control".into(),
        budget_id: definition.budget_id.clone(),
        definition_digest: CanonicalDigest::of(&definition).unwrap(),
        definition_owner_operation_id: format!("retired-owner-{workspace}"),
        period_id: "retired-original-period".into(),
        budget_epoch: 1,
        expires_at_unix_ms: 1,
        opening_micros: 1000,
        redis_target: "rediss://localhost:6379/0".into(),
        redis_prefix: "retired-fixture:".into(),
    };
    server.operator_sql(&format!(
        "INSERT INTO hiroute.workspace_revision_heads(workspace_id,revision) VALUES('{workspace}',1);
         INSERT INTO hiroute.operations(operation_id,workspace_id,principal,operation_kind,idempotency_key,request_digest,accepted_change_digest,expected_revisions_json,schema_version,plan_json,state,steps_json)
           VALUES('{}','{workspace}','fixture','fixture','retired','fixture','fixture','{{}}',1,'{{}}','succeeded','[]');
         INSERT INTO hiroute.key_budget_definitions(workspace_id,budget_id,definition_json,definition_digest,owner_operation_id)
           VALUES('{workspace}','{}',{},'{}','{}');
         INSERT INTO hiroute.gateway_control_epochs(workspace_id,control_epoch,recovery_ready) VALUES('{workspace}','retired-control',true),('{workspace}','replacement-control',true);
         INSERT INTO hiroute.gateway_sync_workspaces(workspace_id,control_epoch,protection_key_id) VALUES('{workspace}','retired-control','fixture-key')",
        grant.definition_owner_operation_id, grant.budget_id, literal(&serde_json::to_string(&definition).unwrap()),
        grant.definition_digest, grant.definition_owner_operation_id
    ));
    insert_grant(&server, &grant, true, false);
    let schema = companion_schema("hiroute");
    server.runtime().block_on(async {
        let runtime_pool = PgPool::open(runtime_config.clone()).await.unwrap();
        assert!(runtime_pool.managed_retired_quota_candidates(&workspace, &grant.redis_target, &grant.redis_prefix, None).await.is_err(), "uninstalled read permissions must not be bypassed");
        let migration = PgPool::open(server.config("migrate")).await.unwrap();
        // This is the existing reader installation. No new grant, financial
        // role or permission is introduced for resident maintenance.
        migration.bootstrap_gateway_sync("hiroute_runtime").await.unwrap();
        let managed = |grant: &QuotaProvisionGrant| {
            let pool = runtime_pool.clone();
            let grant = grant.clone();
            async move { pool.managed_retired_quota_provision(&grant.workspace_id, &grant.grant_id,
                &grant.redis_target, &grant.redis_prefix).await }
        };
        let mut config = runtime_config;
        config.username = provisioner.clone();
        let pool = PgPool::open(config).await.unwrap();
        let db = pool.get().await.unwrap();
        let permissions = db.query_one(
            "SELECT has_column_privilege(current_user,$1,'claimed','UPDATE'),has_column_privilege(current_user,$1,'grant_json','UPDATE'),has_table_privilege(current_user,$1,'INSERT'),has_table_privilege(current_user,$1,'DELETE'),has_table_privilege(current_user,$1,'TRUNCATE'),has_column_privilege(current_user,'hiroute.gateway_sync_workspaces','control_epoch','SELECT'),has_column_privilege(current_user,'hiroute.gateway_control_epochs','recovery_ready','SELECT'),has_function_privilege(current_user,$2,'EXECUTE'),has_function_privilege($3,$2,'EXECUTE'),has_function_privilege('hiroute_runtime',$2,'EXECUTE')",
            &[&format!("{schema}.quota_provision_grants"), &format!("{schema}.quota_retired_workspace(text,text)"), &issuer],
        ).await.unwrap();
        assert!(permissions.get::<_, bool>(0));
        assert!(permissions.get::<_, bool>(7));
        for i in [1, 2, 3, 4, 5, 6, 8, 9] {
            assert!(!permissions.get::<_, bool>(i));
        }
        let denied = db.execute(&format!("UPDATE \"{schema}\".quota_provision_grants SET grant_json=grant_json"), &[]).await.unwrap_err();
        assert_eq!(denied.code(), Some(&tokio_postgres::error::SqlState::INSUFFICIENT_PRIVILEGE));
        let before: String = db.query_one(&format!("SELECT json_agg(g ORDER BY grant_id)::text FROM \"{schema}\".quota_provision_grants g"), &[]).await.unwrap().get(0);
        for _ in 0..2 {
            let claim = retired(&pool, &grant).await.unwrap();
            assert!(!claim.first_use);
            assert_eq!(claim.budget.expires_at_unix_ms, 1);
            assert_eq!(claim.control_epoch, grant.control_epoch);
            assert_eq!(claim.opening_micros, grant.opening_micros);
            assert_eq!(claim.grant_digest, CanonicalDigest::of(&grant).unwrap().as_str());
        }
        let after: String = db.query_one(&format!("SELECT json_agg(g ORDER BY grant_id)::text FROM \"{schema}\".quota_provision_grants g"), &[]).await.unwrap().get(0);
        assert_eq!(before, after, "retirement cannot register or change grants");
        for _ in 0..2 {
            let claim = managed(&grant).await.unwrap();
            assert!(!claim.first_use);
            assert_eq!(claim.grant_digest, CanonicalDigest::of(&grant).unwrap().as_str());
            assert_eq!(claim.opening_micros, grant.opening_micros);
        }
        let managed_rows: String = runtime_pool.get().await.unwrap().query_one(
            &format!("SELECT json_agg(g ORDER BY grant_id)::text FROM \"{schema}\".quota_provision_grants g"), &[]).await.unwrap().get(0);
        assert_eq!(before, managed_rows, "resident maintenance must only read grants");
        assert!(runtime_pool.retired_quota_candidates(&workspace, &grant.redis_target, &grant.redis_prefix, None).await.is_err());
        assert!(retired(&runtime_pool, &grant).await.is_err());
        assert!(pool.managed_retired_quota_candidates(&workspace, &grant.redis_target, &grant.redis_prefix, None).await.is_err());
        assert!(pool.managed_retired_quota_provision(&workspace, &grant.grant_id, &grant.redis_target, &grant.redis_prefix).await.is_err());
        let permissions = runtime_pool.get().await.unwrap().query_one(
            "SELECT has_column_privilege(current_user,$1,'claimed','UPDATE'),has_table_privilege(current_user,$1,'INSERT'),has_function_privilege(current_user,$2,'EXECUTE')",
            &[&format!("{schema}.quota_provision_grants"), &format!("{schema}.quota_retired_workspace(text,text)")]).await.unwrap();
        assert!((0..3).all(|n| !permissions.get::<_,bool>(n)));

        assert!(matches!(pool.claim_quota_provision(&workspace, &grant.grant_id, &grant.redis_target, &grant.redis_prefix).await, Err(Error::InvalidGrant)));

        let unclaimed = variant(&grant, "retired-unclaimed");
        insert_grant(&server, &unclaimed, false, false);
        assert!(matches!(retired(&pool, &unclaimed).await, Err(Error::InvalidGrant)));
        assert!(matches!(managed(&unclaimed).await, Err(Error::InvalidGrant)));
        assert!(!db.query_one(&format!("SELECT claimed FROM \"{schema}\".quota_provision_grants WHERE grant_id=$1"), &[&unclaimed.grant_id]).await.unwrap().get::<_, bool>(0));
        let mut active = variant(&grant, "retired-active");
        active.expires_at_unix_ms = 9_007_199_254_740_991;
        insert_grant(&server, &active, false, false);
        assert!(matches!(retired(&pool, &active).await, Err(Error::InvalidGrant)));
        assert!(matches!(managed(&active).await, Err(Error::InvalidGrant)));
        for expected in [true, false] {
            assert_eq!(pool.claim_quota_provision(&workspace, &active.grant_id, &active.redis_target, &active.redis_prefix).await.unwrap().first_use, expected);
        }
        assert!(matches!(retired(&pool, &active).await, Err(Error::InvalidGrant)));
        assert!(matches!(managed(&active).await, Err(Error::InvalidGrant)));
        assert!(matches!(retired(&pool, &variant(&grant, "retired-missing")).await, Err(Error::MissingAuthority)));
        for (target, prefix) in [("rediss://localhost:6379/1", grant.redis_prefix.as_str()), (grant.redis_target.as_str(), "other:")] {
            assert!(matches!(pool.retired_quota_provision(&workspace, &grant.grant_id, target, prefix).await, Err(Error::InvalidGrant)));
            assert!(matches!(runtime_pool.managed_retired_quota_provision(&workspace, &grant.grant_id, target, prefix).await, Err(Error::InvalidGrant)));
        }
        // Discover via the restricted provisioner role. Active, unclaimed,
        // wrong epoch and wrong Redis bindings must never be selected.
        let mut previous = variant(&grant, "retired-previous");
        previous.control_epoch = "replacement-control".into();
        insert_grant(&server, &previous, true, false);
        let mut other = variant(&grant, "retired-other-redis");
        other.redis_prefix = "other:".into();
        insert_grant(&server, &other, true, false);
        let candidates = |after| pool.retired_quota_candidates(
            &workspace, &grant.redis_target, &grant.redis_prefix, after
        );
        assert_eq!(candidates(None).await.unwrap(), [grant.grant_id.as_str()]);
        assert_eq!(runtime_pool.managed_retired_quota_candidates(&workspace, &grant.redis_target, &grant.redis_prefix, None).await.unwrap(), [grant.grant_id.as_str()]);
        assert!(matches!(managed(&previous).await, Err(Error::MissingAuthority)));
        for n in 0..34 {
            insert_grant(&server, &variant(&grant, &format!("retired-page-{n:02}")), true, false);
        }
        let first = candidates(None).await.unwrap();
        assert_eq!(first.len(), 32);
        assert_eq!(runtime_pool.managed_retired_quota_candidates(&workspace, &grant.redis_target, &grant.redis_prefix, None).await.unwrap(), first);
        let last = candidates(Some(first.last().unwrap().as_str())).await.unwrap();
        assert_eq!(last, ["retired-page-31", "retired-page-32", "retired-page-33"]);
        assert_eq!(runtime_pool.managed_retired_quota_candidates(&workspace, &grant.redis_target, &grant.redis_prefix, Some(first.last().unwrap().as_str())).await.unwrap(), last);
        assert!(candidates(Some("retired-page-33")).await.unwrap().is_empty());
        let corrupt = variant(&grant, "retired-corrupt");
        insert_grant(&server, &corrupt, true, true);
        assert!(matches!(retired(&pool, &corrupt).await, Err(Error::InvalidGrant)));
        assert!(matches!(managed(&corrupt).await, Err(Error::InvalidGrant)));

        let foreign = common::workspace();
        server.operator_sql(&format!("INSERT INTO hiroute.workspace_revision_heads(workspace_id,revision) VALUES('{foreign}',0)"));
        assert!(matches!(pool.retired_quota_provision(&foreign, &grant.grant_id, &grant.redis_target, &grant.redis_prefix).await, Err(Error::InvalidGrant)));
        server.operator_sql(&format!("UPDATE hiroute.key_budget_definitions SET definition_digest='stale' WHERE workspace_id='{workspace}'"));
        assert!(matches!(retired(&pool, &grant).await, Err(Error::StaleDefinition)));
        assert!(matches!(managed(&grant).await, Err(Error::StaleDefinition)));
        server.operator_sql(&format!("UPDATE hiroute.key_budget_definitions SET definition_digest='{}' WHERE workspace_id='{workspace}'", grant.definition_digest));
        for change in ["state='failed'", "finalization_pending=true"] {
            server.operator_sql(&format!("UPDATE hiroute.operations SET {change} WHERE operation_id='{}'", grant.definition_owner_operation_id));
            assert!(matches!(retired(&pool, &grant).await, Err(Error::RecoveryRequired)));
            assert!(matches!(managed(&grant).await, Err(Error::RecoveryRequired)));
            server.operator_sql(&format!("UPDATE hiroute.operations SET state='succeeded',finalization_pending=false WHERE operation_id='{}'", grant.definition_owner_operation_id));
        }
        server.operator_sql(&format!("INSERT INTO hiroute.writer_claim(workspace_id,operation_id) VALUES('{workspace}','{}')", grant.definition_owner_operation_id));
        assert!(matches!(retired(&pool, &grant).await, Err(Error::RecoveryRequired)));
        assert!(matches!(managed(&grant).await, Err(Error::RecoveryRequired)));
        server.operator_sql(&format!("DELETE FROM hiroute.writer_claim WHERE workspace_id='{workspace}'; UPDATE hiroute.gateway_sync_workspaces SET control_epoch='replacement-control' WHERE workspace_id='{workspace}'"));
        assert!(matches!(retired(&pool, &grant).await, Err(Error::MissingAuthority)));
        server.operator_sql(&format!("UPDATE hiroute.gateway_sync_workspaces SET control_epoch='retired-control' WHERE workspace_id='{workspace}'; UPDATE hiroute.gateway_control_epochs SET recovery_ready=false WHERE workspace_id='{workspace}' AND control_epoch='retired-control'"));
        assert!(matches!(retired(&pool, &grant).await, Err(Error::MissingAuthority)));
        server.operator_sql(&format!("UPDATE hiroute.gateway_control_epochs SET recovery_ready=true WHERE workspace_id='{workspace}' AND control_epoch='retired-control'; DROP FUNCTION \"{schema}\".quota_retired_workspace(text,text)"));
        assert!(matches!(retired(&pool, &grant).await, Err(Error::Schema)));
        assert!(!pool.claim_quota_provision(&workspace, &active.grant_id, &active.redis_target, &active.redis_prefix).await.unwrap().first_use, "old companion still supports normal claims");
        let migration = PgPool::open(server.config("migrate")).await.unwrap();
        migration.bootstrap_quota_provision(&provisioner, &issuer).await.unwrap();
        assert!(!retired(&pool, &grant).await.unwrap().first_use);
        server.operator_sql("UPDATE hiroute.management_backup_gate SET freeze_id='resident-quota-fixture',previous_connection_limit=-1 WHERE singleton");
        assert!(matches!(managed(&grant).await, Err(Error::RecoveryRequired)));
        assert!(matches!(runtime_pool.managed_retired_quota_candidates(&workspace, &grant.redis_target, &grant.redis_prefix, None).await, Err(Error::RecoveryRequired)));
        server.operator_sql("UPDATE hiroute.management_backup_gate SET freeze_id=NULL,previous_connection_limit=NULL WHERE singleton");
        assert!(!managed(&grant).await.unwrap().first_use);
        server.operator_sql(&format!("ALTER TABLE \"{schema}\".quota_provision_grants DISABLE TRIGGER quota_provision_immutable"));
        assert!(matches!(managed(&grant).await, Err(Error::Schema)));
        assert!(matches!(runtime_pool.managed_retired_quota_candidates(&workspace, &grant.redis_target, &grant.redis_prefix, None).await, Err(Error::Schema)));
        server.operator_sql(&format!("ALTER TABLE \"{schema}\".quota_provision_grants ENABLE TRIGGER quota_provision_immutable"));
    });
}
