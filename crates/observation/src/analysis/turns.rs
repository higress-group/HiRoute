use super::ProjectedTurnMember;
use super::schema;
use hiroute_domain::{ExecutionFactEnvelopeV1, ExecutionFactV1};
use rusqlite::{Connection, OptionalExtension, params};

pub(crate) fn project(db: &Connection, e: &ExecutionFactEnvelopeV1) -> rusqlite::Result<()> {
    if !schema::available(db) {
        return Ok(());
    }
    if let Some(member) =
        ProjectedTurnMember::admission(e).map_err(|_| rusqlite::Error::InvalidQuery)?
    {
        persist(
            db,
            e.correlation.workspace_id.as_str(),
            e.correlation.request_id.as_str(),
            member,
            false,
        )?;
        return Ok(());
    }
    let ExecutionFactV1::AgentTurnFinished {
        history_membership,
        first_request_id: Some(first),
        last_request_id: Some(last),
        ..
    } = &e.fact
    else {
        return Ok(());
    };
    let w = e.correlation.workspace_id.as_str();
    let session = e.correlation.conversation_id.as_str();
    let rows = if let Some(membership) = history_membership {
        let encoded = serde_json::to_string(&membership.request_ids)
            .map_err(|_| rusqlite::Error::InvalidQuery)?;
        let mut stmt = db.prepare("SELECT r.request_id FROM logical_requests r JOIN json_each(?3) member ON member.value=r.request_id WHERE r.workspace_id=?1 AND r.session_id=?2")?;
        stmt.query_map(params![w, session, encoded], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?
    } else {
        let mut stmt=db.prepare("SELECT r.request_id FROM logical_requests r WHERE r.workspace_id=?1 AND r.session_id=?2
      AND (r.request_id IN (?3,?4) OR
        r.started_at_ms > (SELECT started_at_ms FROM logical_requests WHERE workspace_id=?1 AND request_id=?3 AND session_id=?2)
        AND r.started_at_ms < (SELECT started_at_ms FROM logical_requests WHERE workspace_id=?1 AND request_id=?4 AND session_id=?2))")?;
        stmt.query_map(params![w, session, first.as_str(), last.as_str()], |r| {
            r.get::<_, String>(0)
        })?
        .collect::<Result<Vec<_>, _>>()?
    };
    let incoming =
        ProjectedTurnMember::finished(e, rows.len()).ok_or(rusqlite::Error::InvalidQuery)?;
    for request in rows {
        persist(
            db,
            w,
            &request,
            incoming.clone(),
            history_membership.is_some(),
        )?;
    }
    Ok(())
}
fn persist(
    db: &Connection,
    workspace: &str,
    request: &str,
    incoming: ProjectedTurnMember,
    explicit: bool,
) -> rusqlite::Result<()> {
    let current=db.query_row("SELECT agent_turn_id,ordinal,producer_epoch,partial,membership_conflict,branch_id,segment_id,first_request_id,last_request_id,membership_revision,admission_digest FROM observation_analysis_turns_v1 WHERE workspace_id=?1 AND request_id=?2",params![workspace,request],|r|Ok(ProjectedTurnMember{agent_turn_id:r.get(0)?,ordinal:r.get(1)?,producer_epoch:r.get(2)?,partial:r.get(3)?,membership_conflict:r.get(4)?,branch_id:r.get(5)?,segment_id:r.get(6)?,first_request_id:r.get(7)?,last_request_id:r.get(8)?,membership_revision:r.get(9)?,admission_digest:r.get(10)?})).optional()?;
    let member = if let Some(mut current) = current {
        current.merge(incoming, explicit);
        current
    } else {
        incoming
    };
    db.execute("INSERT INTO observation_analysis_turns_v1(workspace_id,request_id,agent_turn_id,ordinal,producer_epoch,partial,membership_conflict,branch_id,segment_id,first_request_id,last_request_id,membership_revision,admission_digest) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13) ON CONFLICT(workspace_id,request_id) DO UPDATE SET agent_turn_id=excluded.agent_turn_id,ordinal=excluded.ordinal,producer_epoch=excluded.producer_epoch,partial=excluded.partial,membership_conflict=excluded.membership_conflict,branch_id=excluded.branch_id,segment_id=excluded.segment_id,first_request_id=excluded.first_request_id,last_request_id=excluded.last_request_id,membership_revision=excluded.membership_revision,admission_digest=excluded.admission_digest",params![workspace,request,member.agent_turn_id,member.ordinal,member.producer_epoch,member.partial,member.membership_conflict,member.branch_id,member.segment_id,member.first_request_id,member.last_request_id,member.membership_revision,member.admission_digest])?;
    Ok(())
}
