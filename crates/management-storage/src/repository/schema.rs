use crate::{PgError, PgPool, migration::RollbackRange};
use deadpool_postgres::Transaction;

const REQUIRED_TABLES: &[&str] = &[
    "workspace_revision_heads",
    "dependency_revisions",
    "operations",
    "writer_claim",
    "apply_capabilities",
    "workspace_state",
    "control_effects",
    "agent_surface_checks",
    "compute_management_sources",
    "compute_management_effects",
    "key_budget_definitions",
    "key_budget_bindings",
    "control_repository_meta",
    "compute_sources",
    "source_bindings",
    "source_inventory_snapshots",
    "credential_pools",
    "typed_compute_effects",
    "plan_versions",
    "plan_heads",
    "plan_drafts",
    "plan_version_holds",
    "plan_version_recovery",
    "source_price_overrides",
    "source_price_effects",
];
const DECISION_TABLES: &[&str] = &[
    "decision_services",
    "decision_service_heads",
    "decision_source_effects",
];
const PUBLICATION_TABLES: &[&str] = &["gateway_publications", "publication_heads"];

/// Empty is an installable repository. Any subset (including marker alone),
/// or an object of the wrong kind under a reserved name, is incompatible.
pub(crate) async fn installed(
    tx: &Transaction<'_>,
    schema: &str,
) -> Result<Option<RollbackRange>, PgError> {
    let row = tx
        .query_one(
            "SELECT count(*), count(*) FILTER (WHERE c.relkind = 'r') FROM pg_class c
         JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE n.nspname = $1 AND c.relname = ANY($2::text[]::name[])",
            &[&schema, &REQUIRED_TABLES],
        )
        .await
        .map_err(PgError::database)?;
    let names: i64 = row.get(0);
    let tables: i64 = row.get(1);
    let decisions = tx.query_one(
        "SELECT count(*), count(*) FILTER (WHERE c.relkind='r') FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname=$1 AND c.relname=ANY($2::text[]::name[])",
        &[&schema, &DECISION_TABLES],
    ).await.map_err(PgError::database)?;
    if names == 0 {
        return if decisions.get::<_, i64>(0) == 0 {
            Ok(None)
        } else {
            Err(PgError::Schema)
        };
    }
    if names != REQUIRED_TABLES.len() as i64 || names != tables {
        return Err(PgError::Schema);
    }
    let version = crate::migration::marker_version(tx, schema, "control_repository_meta").await?;
    let publication = tx
        .query_one(
            "SELECT count(*), count(*) FILTER (WHERE c.relkind = 'r') FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname=$1 AND c.relname = ANY($2::text[]::name[])",
            &[&schema, &PUBLICATION_TABLES],
        )
        .await
        .map_err(PgError::database)?;
    if version == 1 && publication.get::<_, i64>(0) == 0 && decisions.get::<_, i64>(0) == 0 {
        return RollbackRange::for_control_version(1).map(Some);
    }
    if version == 2
        && decisions.get::<_, i64>(0) == 0
        && publication.get::<_, i64>(0) == PUBLICATION_TABLES.len() as i64
        && publication.get::<_, i64>(1) == PUBLICATION_TABLES.len() as i64
    {
        return RollbackRange::for_control_version(2).map(Some);
    }
    if decisions.get::<_, i64>(0) != DECISION_TABLES.len() as i64
        || decisions.get::<_, i64>(1) != DECISION_TABLES.len() as i64
    {
        return Err(PgError::Schema);
    }
    if version != crate::migration::CURRENT_CONTROL_VERSION
        || publication.get::<_, i64>(0) != PUBLICATION_TABLES.len() as i64
        || publication.get::<_, i64>(1) != PUBLICATION_TABLES.len() as i64
    {
        return Err(PgError::Schema);
    }
    RollbackRange::for_control_version(version).map(Some)
}

impl PgPool {
    pub(crate) async fn install_control(
        &self,
        tx: &Transaction<'_>,
        runtime_role: &str,
    ) -> Result<(), PgError> {
        let prior = installed(tx, &self.config.schema).await?;
        let schema = format!("\"{}\"", self.config.schema);
        tx.batch_execute(&include_str!("schema.sql").replace("{schema}", &schema))
            .await
            .map_err(PgError::database)?;
        tx.batch_execute(&include_str!("plans-schema.sql").replace("{schema}", &schema))
            .await
            .map_err(PgError::database)?;
        tx.batch_execute(&include_str!("publication-schema.sql").replace("{schema}", &schema))
            .await
            .map_err(PgError::database)?;
        tx.batch_execute(&include_str!("decisions-schema.sql").replace("{schema}", &schema))
            .await
            .map_err(PgError::database)?;
        if prior.as_ref().is_some_and(|p| p.installed_version < 3) {
            super::decisions::seed_legacy(tx, &self.config.schema)
                .await
                .map_err(|_| PgError::Schema)?;
        }
        tx.batch_execute(&format!("REVOKE ALL ON {schema}.control_repository_meta FROM \"{runtime_role}\"; GRANT SELECT ON {schema}.control_repository_meta TO \"{runtime_role}\"")).await.map_err(PgError::database)?;
        tx.batch_execute(&format!("REVOKE ALL ON {schema}.gateway_publications FROM \"{runtime_role}\"; GRANT SELECT,INSERT ON {schema}.gateway_publications TO \"{runtime_role}\"; UPDATE {schema}.control_repository_meta SET version=3 WHERE singleton=true")).await.map_err(PgError::database)?;
        Ok(())
    }
}
