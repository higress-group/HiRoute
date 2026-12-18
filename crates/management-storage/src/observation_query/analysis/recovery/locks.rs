//! One trusted old-to-current lock plan, issued before any serving meta lock.
use super::Error;
use crate::observation_query::{analysis::scope, recovery::ListScope, storage};
use deadpool_postgres::Transaction;

/// Not deserializable or constructible outside this module. A first E pin must
/// use the plan issued on this same retained backend and database transaction.
pub(crate) struct MetaLocks {
    workspace: String,
    epochs: Vec<String>,
    backend: i32,
    transaction: String,
}

pub(crate) async fn lock_lineage(
    tx: &Transaction<'_>,
    workspace: &str,
    admitted: &ListScope,
) -> Result<MetaLocks, Error> {
    // epochs() already validated this persisted lineage: historical first,
    // serving current last. Lexical sorting is not an authority for lock order.
    for epoch in &admitted.epochs {
        scope::lock(tx, workspace, epoch).await?;
    }
    let row = tx
        .query_one("SELECT pg_backend_pid(),txid_current()::text", &[])
        .await
        .map_err(storage)?;
    Ok(MetaLocks {
        workspace: workspace.into(),
        epochs: admitted.epochs.clone(),
        backend: row.get(0),
        transaction: row.get(1),
    })
}

impl MetaLocks {
    pub(crate) async fn covers(
        &self,
        tx: &Transaction<'_>,
        workspace: &str,
        epochs: &[String],
    ) -> Result<bool, Error> {
        if self.workspace != workspace || self.epochs.as_slice() != epochs {
            return Ok(false);
        }
        let row = tx
            .query_one("SELECT pg_backend_pid(),txid_current()::text", &[])
            .await
            .map_err(storage)?;
        Ok(self.backend == row.get::<_, i32>(0) && self.transaction == row.get::<_, String>(1))
    }
}

#[cfg(test)]
#[path = "locks/pg_tests.rs"]
mod pg_tests;
