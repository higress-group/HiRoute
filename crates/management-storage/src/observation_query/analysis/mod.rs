//! Retained, epoch-bound analysis. R/native, E/numeric and P/price leases remain
//! independent authorities; view assembly never infers missing source evidence.
mod admission;
mod cost;
pub(crate) mod lifecycle;
pub(crate) mod native;
pub(crate) mod numeric;
pub(crate) mod prices;
mod read;
pub(crate) mod reasons;
pub(crate) mod scope;
#[cfg(test)]
#[path = "../../../tests/support/usage_records.rs"]
mod usage_records;
mod views;
use crate::{
    observation_query::{decode, storage},
    tier1::ReportError,
};
pub(super) use admission::TABLES;
use hiroute_domain::{CanonicalDigest, NativeContinuationEvidenceV1, ObservationQueryError};

pub(crate) async fn project_native_records(
    tx: &deadpool_postgres::Transaction<'_>,
    workspace: &str,
    epoch: &str,
    records: &[(i64, &hiroute_control_protocol::v1::UsageRecord)],
) -> Result<(), ReportError> {
    if records.is_empty() {
        return Ok(());
    }
    let ready_stmt = tx
        .prepare_cached(
            "SELECT ready FROM observation_query_native_ready WHERE workspace=$1 AND control_epoch=$2",
        )
        .await?;
    let ready = match tx.query_opt(&ready_stmt, &[&workspace, &epoch]).await? {
        Some(row) => row.get::<_, bool>(0),
        None => {
            let init_stmt = tx
                .prepare_cached(
                    "INSERT INTO observation_query_native_ready(workspace,control_epoch,ready) VALUES($1,$2,true) ON CONFLICT DO NOTHING",
                )
                .await?;
            tx.execute(&init_stmt, &[&workspace, &epoch]).await?;
            tx.query_one(&ready_stmt, &[&workspace, &epoch])
                .await?
                .get(0)
        }
    };
    if !ready {
        return Ok(());
    }
    let check_stmt = tx
        .prepare_cached(
            "SELECT digest FROM observation_query_native_applied WHERE workspace=$1 AND control_epoch=$2 AND event_id=$3",
        )
        .await?;
    let insert_stmt = tx
        .prepare_cached(
            "INSERT INTO observation_query_native_applied(workspace,control_epoch,event_id,digest,stream_id,sequence) VALUES($1,$2,$3,$4,$5,$6::text::numeric)",
        )
        .await?;
    for &(stream_id, record) in records {
        let event: NativeContinuationEvidenceV1 =
            decode(std::str::from_utf8(&record.envelope).map_err(|_| ReportError::DataLoss)?)
                .map_err(|_| ReportError::DataLoss)?;
        let digest = CanonicalDigest::of(&event)
            .map_err(|_| ReportError::DataLoss)?
            .to_string();
        if let Some(row) = tx
            .query_opt(&check_stmt, &[&workspace, &epoch, &record.event_id])
            .await?
        {
            if row.get::<_, String>(0) != digest {
                return Err(ReportError::DataLoss);
            }
            continue;
        }
        native::project(tx, workspace, epoch, &event).await?;
        tx.execute(
            &insert_stmt,
            &[
                &workspace,
                &epoch,
                &record.event_id,
                &digest,
                &stream_id,
                &record.sequence.to_string(),
            ],
        )
        .await?;
    }
    Ok(())
}
pub(crate) async fn check_native_ready(
    tx: &deadpool_postgres::Transaction<'_>,
    workspace: &str,
    epoch: &str,
) -> Result<(), ObservationQueryError> {
    if tx.query_opt("SELECT ready FROM observation_query_native_ready WHERE workspace=$1 AND control_epoch=$2",&[&workspace,&epoch]).await.map_err(storage)?.is_some_and(|r|!r.get::<_,bool>(0)){return Err(ObservationQueryError::Unavailable)}
    Ok(())
}
