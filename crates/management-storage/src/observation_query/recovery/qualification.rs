//! Qualification of the same lineage and request projection used by management.
//! The shared operator owner keeps normal admission closed throughout this read.
use super::*;
use crate::{PgError, recovery_qualification::field};
use hiroute_observation::DigestAuthority;
use serde_json::Value;

mod projection;

pub(crate) async fn qualify(
    tx: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    plan: &Value,
    work: &WorkspaceId,
    epoch: &str,
    authority: &DigestAuthority,
) -> Result<(Vec<String>, Value), PgError> {
    super::super::schema::validate(tx, schema).await?;
    let pg: &tokio_postgres::Transaction<'_> = tx;
    let recovery = field(plan, "recovery_id")?;
    // Prove ordinary runtime admission is still refused in this same role.
    if !matches!(epochs(pg, work, epoch).await, Err(Error::Unavailable)) {
        return Err(PgError::Permission);
    }
    let bound = bound_epochs(pg, work, epoch, recovery)
        .await
        .map_err(|_| PgError::Schema)?;
    if serde_json::to_value(&bound).map_err(|_| PgError::Schema)? != plan["read_epochs"] {
        return Err(PgError::Schema);
    }
    let scope = ListScope::capture_epochs(pg, work, epoch, bound.clone(), true)
        .await
        .map_err(|_| PgError::Schema)?;
    let proof = projection::read(pg, &scope, work, epoch, authority).await?;
    Ok((
        bound,
        serde_json::json!({"normal_admission_refused":true,"projection":proof}),
    ))
}
