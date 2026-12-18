//! Workspace repository queries and the projections staged by effect transactions.
use super::{PgControlRepository, sql::*};
use deadpool_postgres::Transaction;
use hiroute_domain::*;
mod instance_registry;
mod plans;
mod prices;
mod reads;
mod retention;
mod runtime;
pub(super) use reads::heads_in;

pub(super) async fn stage_in(
    db: &Transaction<'_>,
    schema: &str,
    operation: &OperationV1,
) -> PortResult<()> {
    super::decisions::stage(db, schema, operation).await?;
    plans::stage(db, schema, operation).await?;
    prices::stage(db, schema, operation).await
}
pub(super) async fn activate_in(
    db: &Transaction<'_>,
    schema: &str,
    operation: &OperationV1,
) -> PortResult<()> {
    super::decisions::activate(db, schema, operation).await?;
    prices::activate(db, schema, operation).await
}
pub(super) async fn current_matches_in(
    db: &Transaction<'_>,
    schema: &str,
    operation: &OperationV1,
) -> PortResult<bool> {
    Ok(super::decisions::matches(db, schema, operation).await?
        && prices::matches(db, schema, operation).await?)
}
pub(super) async fn compensate_in(
    db: &Transaction<'_>,
    schema: &str,
    operation: &OperationV1,
) -> PortResult<bool> {
    if !super::decisions::compensate(db, schema, operation).await? {
        return Ok(false);
    }
    prices::compensate(db, schema, operation).await
}
pub(super) async fn finish_operation_in(
    db: &Transaction<'_>,
    schema: &str,
    operation: &OperationV1,
) -> PortResult<()> {
    super::decisions::finish(db, schema, operation).await?;
    plans::finish(db, schema, operation).await
}
pub(super) use plans::binding_references_in;
#[cfg(feature = "offline-import")]
pub(super) async fn validate_unfinished_draft(
    db: &Transaction<'_>,
    schema: &str,
    operation: &OperationV1,
) -> PortResult<()> {
    plans::validate_unfinished_draft(db, schema, operation).await
}

#[cfg(feature = "offline-import")]
pub(super) async fn validate_finished_control_in(
    db: &Transaction<'_>,
    schema: &str,
    operation: &OperationV1,
) -> PortResult<()> {
    plans::validate_finished_draft(db, schema, operation).await
}
