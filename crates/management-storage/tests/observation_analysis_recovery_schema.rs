//! Additive retained-analysis source coordinates; explicit seeded PG schema component.
#[allow(dead_code)]
#[path = "repository/common.rs"]
mod common;
use hiroute_management_storage::{PgError, PgPool};

#[test]
#[ignore = "requires fresh exclusive owned PostgreSQL16 fixture"]
fn analysis_epoch_coordinates_upgrade_only_complete_prior_shape_and_preserve_rows() {
    let fixture = common::Fixture::load_native();
    fixture.bootstrap();
    fixture.runtime().block_on(async {
        let pool = PgPool::open(fixture.config("migrate")).await.unwrap();
        pool.bootstrap_gateway_sync("hiroute_runtime")
            .await
            .unwrap();
        pool.install_tier1_schema().await.unwrap();
        pool.install_observation_query_schema().await.unwrap();
    });
    fixture.operator_sql("INSERT INTO hiroute.observation_analysis_scope(workspace,control_epoch,id,body,generation,created_ms,expires_ms) VALUES('schema-component','checkpoint','kept-scope','opaque-kept-capture',0,1,2); INSERT INTO hiroute.observation_analysis_source(workspace,control_epoch,scope_id,request_id,session_id,started_at_ms,source_epoch) VALUES('schema-component','checkpoint','kept-scope','kept-request','kept-session',1,NULL); ALTER TABLE hiroute.observation_analysis_source DROP COLUMN source_epoch; DROP TABLE hiroute.observation_analysis_epoch_member;");
    fixture.runtime().block_on(async {
        let pool = PgPool::open(fixture.config("migrate")).await.unwrap();
        pool.install_observation_query_schema().await.unwrap();
        pool.install_observation_query_schema().await.unwrap();
    });
    fixture.operator_sql("DO $$ BEGIN IF (SELECT count(*) FROM hiroute.observation_analysis_scope WHERE workspace='schema-component' AND control_epoch='checkpoint' AND id='kept-scope' AND body='opaque-kept-capture' AND generation=0)<>1 OR (SELECT count(*) FROM hiroute.observation_analysis_source WHERE workspace='schema-component' AND control_epoch='checkpoint' AND request_id='kept-request' AND session_id='kept-session' AND started_at_ms=1 AND source_epoch IS NULL)<>1 THEN RAISE EXCEPTION 'additive analysis migration rewrote original source coordinates'; END IF; END $$;");
    fixture.runtime().block_on(async {
        let pool = PgPool::open(fixture.config("runtime")).await.unwrap();
        let db = pool.get().await.unwrap();
        assert!(db.query_one("SELECT has_table_privilege(current_user,'observation_analysis_epoch_member','INSERT')", &[]).await.unwrap().get::<_, bool>(0));
    });
    // A one-sided partial addition is not silently filled in or normalized away.
    fixture.operator_sql("DROP TABLE hiroute.observation_analysis_epoch_member");
    fixture.runtime().block_on(async {
        let pool = PgPool::open(fixture.config("migrate")).await.unwrap();
        assert!(matches!(
            pool.install_observation_query_schema().await,
            Err(PgError::Schema)
        ));
    });
    fixture.operator_sql("DO $$ BEGIN IF to_regclass('hiroute.observation_analysis_epoch_member') IS NOT NULL OR NOT EXISTS(SELECT 1 FROM information_schema.columns WHERE table_schema='hiroute' AND table_name='observation_analysis_source' AND column_name='source_epoch' AND data_type='text' AND is_nullable='YES') THEN RAISE EXCEPTION 'partial addition was rewritten'; END IF; END $$");
    fixture.evidence("analysis-recovery-schema-component.json", &serde_json::json!({
        "scope":"explicitly seeded additive PostgreSQL schema component",
        "complete_prior_upgrade_and_repeat":true,"original_scope_and_source_epoch_unchanged":true,
        "partial_addition_refused_without_repair":true,"runtime_current_lease_permissions":true,
        "not_full_recovery_or_six_view_acceptance":true,
    }));
}
