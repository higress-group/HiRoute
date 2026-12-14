use crate::{PgError, PgPool};
use deadpool_postgres::Transaction;

#[derive(Debug, serde::Serialize)]
pub struct BootstrapReceipt {
    pub schema: String,
    pub version: i32,
    pub runtime_role: String,
}

impl PgPool {
    pub(crate) async fn install_foundation(
        &self,
        transaction: &Transaction<'_>,
        runtime_role: &str,
    ) -> Result<(), PgError> {
        let row = transaction.query_opt("SELECT n.nspowner=(SELECT oid FROM pg_roles WHERE rolname=current_user) FROM pg_namespace n WHERE n.nspname=$1", &[&self.config.schema])
            .await.map_err(PgError::database)?.ok_or(PgError::Schema)?;
        if !row.get::<_, bool>(0) {
            return Err(PgError::Permission);
        }
        let runtime = transaction.query_opt("SELECT rolsuper OR rolcreatedb OR rolcreaterole OR rolreplication OR rolbypassrls OR EXISTS(SELECT 1 FROM pg_auth_members WHERE member=pg_roles.oid) FROM pg_roles WHERE rolname=$1", &[&runtime_role])
            .await.map_err(PgError::database)?.ok_or(PgError::Configuration)?;
        if runtime.get::<_, bool>(0) {
            return Err(PgError::Permission);
        }
        let schema = &self.config.schema;
        // Both identifiers passed strict identifier admission, and are quoted
        // anyway so PostgreSQL keywords cannot change these statements.
        let sql = format!(
            r#"
            REVOKE ALL ON SCHEMA "{schema}" FROM PUBLIC;
            GRANT USAGE ON SCHEMA "{schema}" TO "{runtime_role}";
            REVOKE CREATE ON SCHEMA "{schema}" FROM "{runtime_role}";
            CREATE TABLE IF NOT EXISTS "{schema}".management_bootstrap (
                singleton boolean PRIMARY KEY DEFAULT true CHECK(singleton),
                version integer NOT NULL CHECK(version > 0)
            );
            INSERT INTO "{schema}".management_bootstrap(singleton,version) VALUES(true,1)
                ON CONFLICT(singleton) DO NOTHING;
            ALTER DEFAULT PRIVILEGES IN SCHEMA "{schema}" REVOKE ALL ON TABLES FROM PUBLIC;
            ALTER DEFAULT PRIVILEGES IN SCHEMA "{schema}" GRANT SELECT,INSERT,UPDATE,DELETE ON TABLES TO "{runtime_role}";
            ALTER DEFAULT PRIVILEGES IN SCHEMA "{schema}" REVOKE ALL ON SEQUENCES FROM PUBLIC;
            ALTER DEFAULT PRIVILEGES IN SCHEMA "{schema}" GRANT USAGE,SELECT ON SEQUENCES TO "{runtime_role}";
            REVOKE ALL ON "{schema}".management_bootstrap FROM "{runtime_role}";
            GRANT SELECT ON "{schema}".management_bootstrap TO "{runtime_role}";
        "#
        );
        crate::backup_gate::admit_schema(transaction, schema).await?;
        transaction
            .batch_execute(
                &include_str!("backup_gate/schema.sql")
                    .replace("{schema}", schema)
                    .replace("{runtime_role}", runtime_role),
            )
            .await
            .map_err(PgError::database)?;
        transaction
            .batch_execute(&sql)
            .await
            .map_err(PgError::database)?;
        crate::backup_gate::admit_schema(transaction, schema).await
    }
}
