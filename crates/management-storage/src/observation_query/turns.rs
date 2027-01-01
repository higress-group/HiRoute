//! Persist membership independently of the retained fact carrier. Both database
//! adapters use the same revision/conflict reducer.
use hiroute_domain::*;
use hiroute_observation::query_v2::ProjectedTurnMember;
use tokio_postgres::Transaction;
type ReportError = crate::tier1::ReportError;
fn corrupt(_: impl std::fmt::Debug) -> ReportError {
    ReportError::DataLoss
}
async fn persist(
    tx: &Transaction<'_>,
    ws: &str,
    epoch: &str,
    id: &str,
    incoming: ProjectedTurnMember,
    explicit: bool,
) -> Result<(), ReportError> {
    let previous=tx.query_opt("SELECT state FROM observation_query_turn_member WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",&[&ws,&epoch,&id]).await?;
    let state = if let Some(previous) = previous {
        let mut old: ProjectedTurnMember =
            serde_json::from_str(&previous.get::<_, String>(0)).map_err(corrupt)?;
        old.merge(incoming, explicit);
        old
    } else {
        incoming
    };
    let body = serde_json::to_string(&state).map_err(corrupt)?;
    tx.execute("INSERT INTO observation_query_turn_member(workspace,control_epoch,request_id,state) VALUES($1,$2,$3,$4) ON CONFLICT(workspace,control_epoch,request_id) DO UPDATE SET state=excluded.state",&[&ws,&epoch,&id,&body]).await?;
    Ok(())
}
pub(super) async fn project(
    tx: &Transaction<'_>,
    ws: &str,
    epoch: &str,
    fact: &ExecutionFactEnvelopeV1,
) -> Result<(), ReportError> {
    if let Some(admission) = ProjectedTurnMember::admission(fact).map_err(corrupt)? {
        return persist(
            tx,
            ws,
            epoch,
            fact.correlation.request_id.as_str(),
            admission,
            false,
        )
        .await;
    }
    let ExecutionFactV1::AgentTurnFinished {
        history_membership,
        first_request_id: Some(first),
        last_request_id: Some(last),
        ..
    } = &fact.fact
    else {
        return Ok(());
    };
    let session = fact.correlation.conversation_id.as_str();
    let rows = if let Some(history) = history_membership {
        let members = history
            .request_ids
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        tx.query("SELECT request_id FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3 AND request_id=ANY($4::text[])",&[&ws,&epoch,&session,&members]).await?
    } else {
        tx.query("SELECT request_id FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3 AND(request_id IN($4,$5) OR started_at_ms>(SELECT started_at_ms FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND request_id=$4 AND session_id=$3) AND started_at_ms<(SELECT started_at_ms FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND request_id=$5 AND session_id=$3))",&[&ws,&epoch,&session,&first.as_str(),&last.as_str()]).await?
    };
    let incoming = ProjectedTurnMember::finished(fact, rows.len()).ok_or(ReportError::DataLoss)?;
    for row in rows {
        persist(
            tx,
            ws,
            epoch,
            &row.get::<_, String>(0),
            incoming.clone(),
            history_membership.is_some(),
        )
        .await?;
    }
    Ok(())
}
