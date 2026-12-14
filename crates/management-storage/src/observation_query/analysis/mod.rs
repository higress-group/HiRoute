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
pub(crate) mod recovery;
pub(crate) mod scope;
mod views;
use crate::{
    observation_query::{decode, storage},
    tier1::ReportError,
};
pub(super) use admission::TABLES;
use hiroute_domain::{CanonicalDigest, NativeContinuationEvidenceV1, ObservationQueryError};

pub(crate) async fn project_native_record(
    tx: &tokio_postgres::Transaction<'_>,
    workspace: &str,
    epoch: &str,
    stream_id: i64,
    record: &hiroute_control_protocol::v1::UsageRecord,
) -> Result<(), ReportError> {
    tx.execute("INSERT INTO observation_query_native_ready(workspace,control_epoch,ready) VALUES($1,$2,true) ON CONFLICT DO NOTHING",&[&workspace,&epoch]).await?;
    let ready:bool=tx.query_one("SELECT ready FROM observation_query_native_ready WHERE workspace=$1 AND control_epoch=$2",&[&workspace,&epoch]).await?.get(0);
    if !ready {
        return Ok(());
    }
    let event: NativeContinuationEvidenceV1 =
        decode(std::str::from_utf8(&record.envelope).map_err(|_| ReportError::DataLoss)?)
            .map_err(|_| ReportError::DataLoss)?;
    let digest = CanonicalDigest::of(&event)
        .map_err(|_| ReportError::DataLoss)?
        .to_string();
    if let Some(row)=tx.query_opt("SELECT digest FROM observation_query_native_applied WHERE workspace=$1 AND control_epoch=$2 AND event_id=$3",&[&workspace,&epoch,&record.event_id]).await?{
        return if row.get::<_,String>(0)==digest{Ok(())}else{Err(ReportError::DataLoss)};
    }
    native::project(tx, workspace, epoch, &event).await?;
    tx.execute("INSERT INTO observation_query_native_applied(workspace,control_epoch,event_id,digest,stream_id,sequence) VALUES($1,$2,$3,$4,$5,$6::text::numeric)",&[&workspace,&epoch,&record.event_id,&digest,&stream_id,&record.sequence.to_string()]).await?;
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

/// Derived leases from a retired epoch still expire. Use a separate transaction
/// per bounded namespace so maintenance never holds epoch locks in a cycle.
pub(crate) async fn expire_old_leases(
    db: &mut crate::PgSession,
    workspace: &str,
    active_epoch: &str,
    now: i64,
) -> Result<(), ObservationQueryError> {
    let epochs=db.query("SELECT control_epoch FROM((SELECT control_epoch,expires_ms FROM observation_analysis_scope WHERE workspace=$1 AND control_epoch<>$2 AND expires_ms<=$3 ORDER BY expires_ms,control_epoch LIMIT 8) UNION ALL(SELECT p.control_epoch,p.expires_ms FROM observation_analysis_price p WHERE p.workspace=$1 AND p.control_epoch<>$2 AND p.expires_ms<=$3 AND NOT EXISTS(SELECT 1 FROM observation_analysis_scope s WHERE s.workspace=p.workspace AND s.control_epoch=p.control_epoch AND s.price_id=p.id AND s.expires_ms>$3) ORDER BY p.expires_ms,p.control_epoch LIMIT 8)) candidates GROUP BY control_epoch ORDER BY min(expires_ms),control_epoch LIMIT 8",&[&workspace,&active_epoch,&now]).await.map_err(storage)?;
    for row in epochs {
        let epoch: String = row.get(0);
        let tx = db.transaction().await.map_err(storage)?;
        tx.batch_execute("SET LOCAL synchronous_commit=on")
            .await
            .map_err(storage)?;
        let leases = lifecycle::expire(&tx, workspace, &epoch, now).await?;
        numeric::release(&tx, workspace, &epoch, leases.minimum_live_numeric).await?;
        tx.commit().await.map_err(storage)?;
    }
    Ok(())
}
