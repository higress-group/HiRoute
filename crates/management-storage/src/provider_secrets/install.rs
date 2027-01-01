use crate::{PgError, PgPool};
use deadpool_postgres::GenericClient;
const TABLES: [&str; 3] = [
    "provider_secret_meta",
    "provider_secret_heads",
    "provider_secret_effects",
];

pub(crate) async fn require<C: GenericClient + Sync>(db: &C, schema: &str) -> Result<(), PgError> {
    let names = TABLES.map(|table| format!("{schema}.{table}")).to_vec();
    let count:i64=db.query_one("SELECT count(*) FROM unnest($1::text[]) n(name) JOIN pg_class c ON c.oid=to_regclass(n.name) WHERE c.relkind='r'",&[&names]).await.map_err(PgError::database)?.get(0);
    if count != 3 {
        return Err(PgError::Schema);
    }
    let version: i32 = db
        .query_one(
            &format!("SELECT version FROM \"{schema}\".provider_secret_meta WHERE singleton=true"),
            &[],
        )
        .await
        .map_err(PgError::database)?
        .get(0);
    if version != 1 {
        return Err(PgError::Schema);
    }
    for (table, columns) in [
        (
            "provider_secret_heads",
            &[
                "workspace_id",
                "credential_id",
                "generation",
                "reference_json",
                "active",
                "owner_operation_id",
            ][..],
        ),
        (
            "provider_secret_effects",
            &[
                "workspace_id",
                "operation_id",
                "credential_id",
                "mutation_json",
                "reference_json",
                "fingerprint",
                "nonce",
                "ciphertext",
                "activated",
                "compensated",
            ][..],
        ),
    ] {
        let found:Vec<String>=db.query("SELECT column_name::text FROM information_schema.columns WHERE table_schema=$1 AND table_name=$2",&[&schema,&table]).await.map_err(PgError::database)?.iter().map(|r|r.get(0)).collect();
        if columns
            .iter()
            .any(|c| !found.iter().any(|f| f.as_str() == *c))
        {
            return Err(PgError::Schema);
        }
    }
    Ok(())
}

impl PgPool {
    /// Called only by the current snapshot schema migration owner.
    pub(crate) async fn install_provider_secrets_in(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        runtime_role: &str,
    ) -> Result<(), PgError> {
        let names = TABLES
            .map(|table| format!("{}.{table}", self.config.schema))
            .to_vec();
        let count:i64=tx.query_one("SELECT count(*) FROM unnest($1::text[]) n(name) WHERE to_regclass(n.name) IS NOT NULL",&[&names]).await.map_err(PgError::database)?.get(0);
        if count == 0 {
            tx.batch_execute(
                &include_str!("schema.sql")
                    .replace("{schema}", &format!("\"{}\"", self.config.schema)),
            )
            .await
            .map_err(PgError::database)?;
        }
        require(tx, &self.config.schema).await?;
        let schema = &self.config.schema;
        tx.batch_execute(&format!("REVOKE ALL ON \"{schema}\".provider_secret_meta FROM \"{runtime_role}\"; GRANT SELECT ON \"{schema}\".provider_secret_meta TO \"{runtime_role}\"; REVOKE DELETE ON \"{schema}\".provider_secret_heads FROM \"{runtime_role}\"; REVOKE UPDATE,DELETE ON \"{schema}\".provider_secret_effects FROM \"{runtime_role}\"; GRANT UPDATE(activated,compensated) ON \"{schema}\".provider_secret_effects TO \"{runtime_role}\";")).await.map_err(PgError::database)?;
        Ok(())
    }
}
