//! PostgreSQL accounting receipts and historical request-pinned records.
mod billing;
mod direct;
pub(crate) mod shadow;
pub use billing::BilledAttempt;
pub(crate) use billing::{bill_projected_facts, rebill_retained_attempts};
pub use direct::content_addressed_batch_id;
pub use shadow::{BillingShadowAttempt, BillingShadowDisposition};

use crate::{PgError, PgPool};
use hiroute_control_protocol::v1::{UsageRecord, UsageStream};
use prost::Message;

#[derive(Debug, thiserror::Error)]
pub enum ReportError {
    #[error("invalid usage batch")]
    InvalidRecord,
    #[error("usage record belongs to a different accounting scope")]
    WrongScope,
    #[error("a durable event conflicts with replayed input")]
    DataLoss,
    #[error(transparent)]
    Storage(#[from] PgError),
}

impl From<tokio_postgres::Error> for ReportError {
    fn from(error: tokio_postgres::Error) -> Self {
        Self::Storage(PgError::database(error))
    }
}

impl PgPool {
    /// Provision through the migration pool after management bootstrap. Default
    /// privileges installed by bootstrap grant table/sequence access to runtime.
    pub async fn install_tier1_schema(&self) -> Result<(), PgError> {
        let mut db = self.migration_session().await?;
        let tx = db.begin(&self.config.schema).await?;
        self.check_migration_prerequisites(&tx).await?;
        tx.batch_execute(&format!(
            "SET LOCAL search_path = \"{}\", pg_catalog",
            self.config.schema
        ))
        .await
        .map_err(PgError::database)?;
        tx.batch_execute(include_str!("schema.sql"))
            .await
            .map_err(PgError::database)?;
        tx.batch_execute(include_str!("shadow.sql"))
            .await
            .map_err(PgError::database)?;
        tx.commit().await.map_err(PgError::database)
    }

    /// Original request-pinned records for the management valuation path.
    pub async fn tier1_request_records(
        &self,
        workspace: &str,
        control_epoch: &str,
        request_id: &str,
    ) -> Result<Vec<UsageRecord>, ReportError> {
        let db = self.get().await?;
        let rows = db.query("SELECT e.record FROM tier1_event e JOIN tier1_stream s ON s.id=e.stream_id WHERE s.workspace=$1 AND s.control_epoch=$2 AND e.request_id=$3 AND octet_length(e.record)>0 ORDER BY s.producer_epoch,s.stream,e.sequence",&[&workspace,&control_epoch,&request_id]).await?;
        rows.into_iter()
            .map(|row| {
                UsageRecord::decode(row.get::<_, &[u8]>(0)).map_err(|_| ReportError::DataLoss)
            })
            .collect()
    }
}
