use crate::{PgError, PgPool};
use deadpool_postgres::GenericClient;
use hiroute_control_protocol::upstream_capture::{DEFAULT_BODY_KIB, MAX_BODY_KIB};

const TABLES: &[&str] = &[
    "gateway_sync_meta",
    "gateway_control_epochs",
    "gateway_sync_workspaces",
    "gateway_protected_materials",
    "gateway_bundle_versions",
    "gateway_bundle_materials",
    "gateway_budget_periods",
    "gateway_native_routes",
    "gateway_deletion_barriers",
    "gateway_sync_sessions",
];

pub(super) async fn require<C: GenericClient + Sync>(db: &C, schema: &str) -> Result<(), PgError> {
    let names = TABLES
        .iter()
        .map(|name| format!("{schema}.{name}"))
        .collect::<Vec<_>>();
    let count:i64=db.query_one("SELECT count(*)::bigint FROM unnest($1::text[]) AS t(name) JOIN pg_class c ON c.oid=to_regclass(name) WHERE c.relkind='r'",&[&names]).await.map_err(PgError::database)?.try_get(0).map_err(|_|PgError::Schema)?;
    if count != TABLES.len() as i64 {
        return Err(PgError::Schema);
    }
    let version: i32 = db
        .query_one(
            &format!("SELECT version FROM \"{schema}\".gateway_sync_meta WHERE singleton=true"),
            &[],
        )
        .await
        .map_err(PgError::database)?
        .try_get(0)
        .map_err(|_| PgError::Schema)?;
    if version != 1 {
        return Err(PgError::Schema);
    }
    Ok(())
}

impl PgPool {
    /// Dedicated additive T07 layout, admitted without changing the T92/T93 marker.
    /// Runtime can neither create it nor repair a partial retained snapshot store.
    pub async fn bootstrap_gateway_sync(&self, runtime_role: &str) -> Result<(), PgError> {
        self.bootstrap_control_repository(runtime_role).await?;
        let mut session = self.migration_session().await?;
        let tx = session.begin(&self.config.schema).await?;
        tx.query_one(
            "SELECT pg_advisory_xact_lock(hashtextextended($1,0))",
            &[&format!("hiroute-gateway-sync:{}", self.config.schema)],
        )
        .await
        .map_err(PgError::database)?;
        let names = TABLES
            .iter()
            .map(|name| format!("{}.{name}", self.config.schema))
            .collect::<Vec<_>>();
        let count:i64=tx.query_one("SELECT count(*)::bigint FROM unnest($1::text[]) AS t(name) WHERE to_regclass(name) IS NOT NULL",&[&names]).await.map_err(PgError::database)?.try_get(0).map_err(|_|PgError::Schema)?;
        let schema = format!("\"{}\"", self.config.schema);
        if count == 0 {
            tx.batch_execute(&include_str!("schema.sql").replace("{schema}", &schema))
                .await
                .map_err(PgError::database)?;
        } else {
            require(&tx, &self.config.schema).await?;
        }
        // An enable belongs to the epoch in which an operator authorized it.
        // Restored workspaces transition to a new epoch and start with capture off.
        tx.batch_execute(&format!(
            "ALTER TABLE {schema}.gateway_sync_workspaces
             ADD COLUMN IF NOT EXISTS content_capture_epoch text,
             ADD COLUMN IF NOT EXISTS content_capture_revision bigint NOT NULL DEFAULT 0
                 CHECK (content_capture_revision >= 0),
             ADD COLUMN IF NOT EXISTS upstream_capture_epoch text,
             ADD COLUMN IF NOT EXISTS upstream_capture_revision bigint NOT NULL DEFAULT 0
                 CHECK (upstream_capture_revision >= 0),
             ADD COLUMN IF NOT EXISTS upstream_capture_request_kib integer NOT NULL DEFAULT {DEFAULT_BODY_KIB}
                 CHECK (upstream_capture_request_kib BETWEEN {DEFAULT_BODY_KIB} AND {MAX_BODY_KIB}),
             ADD COLUMN IF NOT EXISTS upstream_capture_response_kib integer NOT NULL DEFAULT {DEFAULT_BODY_KIB}
                 CHECK (upstream_capture_response_kib BETWEEN {DEFAULT_BODY_KIB} AND {MAX_BODY_KIB})"
        ))
        .await
        .map_err(PgError::database)?;
        self.install_provider_secrets_in(&tx, runtime_role).await?;
        tx.batch_execute(&format!("CREATE INDEX IF NOT EXISTS gateway_budget_read_periods ON {schema}.gateway_budget_periods(workspace_id,budget_id,budget_epoch DESC)"))
            .await.map_err(PgError::database)?;
        crate::quota_provision::read_install::install_reader(
            &tx,
            &self.config.schema,
            runtime_role,
        )
        .await?;
        tx.batch_execute(&format!("REVOKE ALL ON {schema}.gateway_sync_meta FROM \"{runtime_role}\"; GRANT SELECT ON {schema}.gateway_sync_meta TO \"{runtime_role}\"; REVOKE UPDATE,DELETE ON {schema}.gateway_bundle_versions,{schema}.gateway_bundle_materials,{schema}.gateway_protected_materials,{schema}.gateway_native_routes,{schema}.gateway_budget_periods,{schema}.gateway_deletion_barriers FROM \"{runtime_role}\"; GRANT UPDATE(revoked) ON {schema}.gateway_protected_materials TO \"{runtime_role}\";")).await.map_err(PgError::database)?;
        tx.commit().await.map_err(PgError::database)
    }
}
