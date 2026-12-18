//! Add the management reader to an existing financial companion without issuer
//! or provisioner capabilities. Run Gateway bootstrap after companion setup.
use super::*;
use crate::PgError;
use deadpool_postgres::Transaction;

pub(crate) async fn install_reader(
    tx: &Transaction<'_>,
    control: &str,
    runtime_role: &str,
) -> Result<(), PgError> {
    let companion = companion_schema(control);
    let exists: bool = tx
        .query_one("SELECT to_regnamespace($1) IS NOT NULL", &[&companion])
        .await
        .map_err(PgError::database)?
        .try_get(0)
        .map_err(|_| PgError::Schema)?;
    if !exists {
        return Ok(());
    }
    install::require_schema(tx, control, &companion)
        .await
        .map_err(|_| PgError::Schema)?;
    let safe: bool = tx.query_one(&format!("SELECT provisioner_role<>$1 AND authorizer_role<>$1 FROM \"{companion}\".quota_provision_meta WHERE singleton"), &[&runtime_role])
        .await.map_err(PgError::database)?.try_get(0).map_err(|_| PgError::Schema)?;
    if !safe {
        return Err(PgError::Permission);
    }
    // Every identifier is admitted by the enclosing bootstrap entry. No
    // EXECUTE, claim UPDATE, INSERT or financial role membership is granted.
    tx.batch_execute(&format!(r#"
        GRANT USAGE ON SCHEMA "{companion}" TO "{runtime_role}";
        GRANT SELECT(grant_json,grant_digest,claimed,workspace_id,redis_target,redis_prefix,ledger_address,grant_id)
            ON "{companion}".quota_provision_grants TO "{runtime_role}";
    "#)).await.map_err(PgError::database)
}
