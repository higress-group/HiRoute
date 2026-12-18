//! Indexed request-to-stage evidence. A route decision never fabricates a stage.
use crate::observation_query::{decode, encode, quality, storage};
use crate::tier1::ReportError;
use hiroute_domain::{ObservationQueryError as Error, *};
use std::collections::{BTreeMap, BTreeSet};
use tokio_postgres::Transaction;

const CARRIER_BYTES: usize = 1024 * 1024;
const MEMBER_BATCH: usize = 512;
fn corrupt(_: impl std::fmt::Debug) -> ReportError {
    ReportError::DataLoss
}
fn integer(value: u64) -> Result<i64, ReportError> {
    i64::try_from(value).map_err(corrupt)
}
fn number(row: &tokio_postgres::Row, column: usize) -> Result<u64, ReportError> {
    row.try_get::<_, String>(column)
        .map_err(corrupt)?
        .parse()
        .map_err(corrupt)
}
fn key(fact: &ExecutionFactEnvelopeV1) -> Result<String, ReportError> {
    CanonicalDigest::of(&(&fact.producer.stream, &fact.event_id))
        .map(|v| v.to_string())
        .map_err(corrupt)
}

struct Header {
    session: String,
    plan: String,
    first_at: i64,
    last_at: i64,
    first_turn: String,
    last_turn: String,
    first_ordinal: u64,
    last_ordinal: u64,
    last_sequence: u64,
    first_request: Option<String>,
    last_request: Option<String>,
    history: Option<HistoryMembershipV1>,
}
fn member_ids(header: &Header) -> Vec<String> {
    header
        .history
        .as_ref()
        .map(|history| history.request_ids.clone())
        .unwrap_or_else(|| {
            [header.first_request.clone(), header.last_request.clone()]
                .into_iter()
                .flatten()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect()
        })
}
async fn project_stage(
    tx: &Transaction<'_>,
    ws: &str,
    epoch: &str,
    fact: &ExecutionFactEnvelopeV1,
) -> Result<(), ReportError> {
    let ExecutionFactV1::AgentTurnFinished {
        history_membership,
        segment_id,
        plan_id,
        agent_turn_id,
        ordinal,
        started_at_ms,
        finished_at_ms,
        first_request_id,
        last_request_id,
        ..
    } = &fact.fact
    else {
        return Ok(());
    };
    let event_key = key(fact)?;
    let digest = CanonicalDigest::of(fact).map_err(corrupt)?.to_string();
    if let Some(row)=tx.query_opt("SELECT digest FROM observation_analysis_reason_event WHERE workspace=$1 AND control_epoch=$2 AND event_key=$3",&[&ws,&epoch,&event_key]).await?{return if row.try_get::<_,String>(0).map_err(corrupt)?==digest{Ok(())}else{Err(ReportError::DataLoss)}}
    let session = fact.correlation.conversation_id.as_str();
    let row=tx.query_opt("SELECT session_id,plan_id,first_at_ms,last_at_ms,first_turn_id,last_turn_id,first_ordinal::text,last_ordinal::text,last_sequence::text,first_request_id,last_request_id,history FROM observation_analysis_reason_stage WHERE workspace=$1 AND control_epoch=$2 AND segment_id=$3 FOR UPDATE",&[&ws,&epoch,&segment_id]).await?;
    let existing = row.is_some();
    let mut header = if let Some(row) = row {
        Header {
            session: row.try_get(0).map_err(corrupt)?,
            plan: row.try_get(1).map_err(corrupt)?,
            first_at: row.try_get(2).map_err(corrupt)?,
            last_at: row.try_get(3).map_err(corrupt)?,
            first_turn: row.try_get(4).map_err(corrupt)?,
            last_turn: row.try_get(5).map_err(corrupt)?,
            first_ordinal: number(&row, 6)?,
            last_ordinal: number(&row, 7)?,
            last_sequence: number(&row, 8)?,
            first_request: row.try_get(9).map_err(corrupt)?,
            last_request: row.try_get(10).map_err(corrupt)?,
            history: row
                .try_get::<_, Option<String>>(11)
                .map_err(corrupt)?
                .map(|v| decode(&v).map_err(corrupt))
                .transpose()?,
        }
    } else {
        Header {
            session: session.into(),
            plan: plan_id.as_str().into(),
            first_at: integer(*started_at_ms)?,
            last_at: integer(*finished_at_ms)?,
            first_turn: agent_turn_id.clone(),
            last_turn: agent_turn_id.clone(),
            first_ordinal: *ordinal,
            last_ordinal: *ordinal,
            last_sequence: fact.sequence,
            first_request: first_request_id.as_ref().map(ToString::to_string),
            last_request: last_request_id.as_ref().map(ToString::to_string),
            history: None,
        }
    };
    if header.session != session
        || header.plan != plan_id.as_str()
        || header.first_ordinal == *ordinal && header.first_turn != *agent_turn_id
        || header.last_ordinal == *ordinal && header.last_turn != *agent_turn_id
    {
        return Err(ReportError::DataLoss);
    }
    if let Some(history) = &header.history {
        history.validate().map_err(corrupt)?;
    }
    let previous_first_at = header.first_at;
    let previous_members = if existing {
        member_ids(&header)
    } else {
        Vec::new()
    };
    if *ordinal < header.first_ordinal {
        header.first_ordinal = *ordinal;
        header.first_turn = agent_turn_id.clone();
        header.first_request = first_request_id.as_ref().map(ToString::to_string);
    }
    if (*ordinal, fact.sequence) > (header.last_ordinal, header.last_sequence) {
        header.last_ordinal = *ordinal;
        header.last_sequence = fact.sequence;
        header.last_turn = agent_turn_id.clone();
        header.last_request = last_request_id.as_ref().map(ToString::to_string);
    }
    header.first_at = header.first_at.min(integer(*started_at_ms)?);
    header.last_at = header.last_at.max(integer(*finished_at_ms)?);
    if let Some(history) = history_membership {
        quality::merge_history(&mut header.history, history).map_err(corrupt)?;
    }
    let history = header
        .history
        .as_ref()
        .map(encode)
        .transpose()
        .map_err(corrupt)?;
    tx.execute("INSERT INTO observation_analysis_reason_stage(workspace,control_epoch,segment_id,session_id,plan_id,first_at_ms,last_at_ms,first_turn_id,last_turn_id,first_ordinal,last_ordinal,last_sequence,first_request_id,last_request_id,history) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10::text::numeric,$11::text::numeric,$12::text::numeric,$13,$14,$15) ON CONFLICT(workspace,control_epoch,segment_id) DO UPDATE SET first_at_ms=excluded.first_at_ms,last_at_ms=excluded.last_at_ms,first_turn_id=excluded.first_turn_id,last_turn_id=excluded.last_turn_id,first_ordinal=excluded.first_ordinal,last_ordinal=excluded.last_ordinal,last_sequence=excluded.last_sequence,first_request_id=excluded.first_request_id,last_request_id=excluded.last_request_id,history=excluded.history",&[&ws,&epoch,&segment_id,&header.session,&header.plan,&header.first_at,&header.last_at,&header.first_turn,&header.last_turn,&header.first_ordinal.to_string(),&header.last_ordinal.to_string(),&header.last_sequence.to_string(),&header.first_request,&header.last_request,&history]).await?;
    let ids = member_ids(&header);
    // Exact old/new membership delta avoids a per-row scan of a 5 MB ANY array.
    let (removed, changed) = {
        let previous = previous_members.into_iter().collect::<BTreeSet<_>>();
        let removed = {
            let retained = ids.iter().map(String::as_str).collect::<BTreeSet<_>>();
            previous
                .iter()
                .filter(|id| !retained.contains(id.as_str()))
                .cloned()
                .collect::<Vec<_>>()
        };
        let changed = if header.first_at == previous_first_at {
            ids.into_iter()
                .filter(|id| !previous.contains(id))
                .collect::<Vec<_>>()
        } else {
            ids
        };
        (removed, changed)
    };
    for batch in removed.chunks(MEMBER_BATCH) {
        let batch = batch.to_vec();
        tx.execute("DELETE FROM observation_analysis_reason_member WHERE workspace=$1 AND control_epoch=$2 AND segment_id=$3 AND request_id=ANY($4::text[])", &[&ws, &epoch, &segment_id, &batch]).await?;
    }
    // PostgreSQL checks the stage FK for each inserted member. Bound each SQL
    // statement without limiting valid history size or changing its timeout.
    for batch in changed.chunks(MEMBER_BATCH) {
        let batch = batch.to_vec();
        tx.execute("INSERT INTO observation_analysis_reason_member(workspace,control_epoch,request_id,segment_id,session_id,first_at_ms) SELECT $1,$2,unnest($3::text[]),$4,$5,$6 ON CONFLICT(workspace,control_epoch,request_id,segment_id) DO UPDATE SET first_at_ms=excluded.first_at_ms WHERE observation_analysis_reason_member.first_at_ms IS DISTINCT FROM excluded.first_at_ms", &[&ws, &epoch, &batch, &segment_id, &header.session, &header.first_at]).await?;
    }
    tx.execute("INSERT INTO observation_analysis_reason_event(workspace,control_epoch,event_key,digest,segment_id) VALUES($1,$2,$3,$4,$5)",&[&ws,&epoch,&event_key,&digest,&segment_id]).await?;
    Ok(())
}
/// Called under the ingestion namespace lock after request/quality owner admission.
pub(crate) async fn project(
    tx: &Transaction<'_>,
    ws: &str,
    epoch: &str,
    facts: &[ExecutionFactEnvelopeV1],
) -> Result<(), ReportError> {
    let ids = facts
        .iter()
        .map(|f| f.correlation.request_id.to_string())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let retired=tx.query("SELECT request_id,content_only FROM observation_query_tombstone WHERE workspace=$1 AND control_epoch=$2 AND request_id=ANY($3::text[])",&[&ws,&epoch,&ids]).await?.into_iter().map(|r|(r.get::<_,String>(0),r.get::<_,bool>(1))).collect::<BTreeMap<_,_>>();
    for (id, content_only) in &retired {
        erase_request(tx, ws, epoch, id, *content_only)
            .await
            .map_err(corrupt)?;
    }
    for fact in facts {
        if fact.correlation.workspace_id.as_str() != ws {
            return Err(ReportError::WrongScope);
        }
        if retired.contains_key(fact.correlation.request_id.as_str()) {
            continue;
        }
        project_stage(tx, ws, epoch, fact).await?;
        if let ExecutionFactV1::RouteDecision(route) = &fact.fact {
            let event_key = key(fact)?;
            let body = encode(fact).map_err(corrupt)?;
            let digest = CanonicalDigest::of_bytes(body.as_bytes()).to_string();
            let detail = (body.len() <= CARRIER_BYTES)
                .then(|| route.decision_failure.as_ref().map(encode))
                .flatten()
                .transpose()
                .map_err(corrupt)?;
            if let Some(row)=tx.query_opt("SELECT digest FROM observation_analysis_reason_decision WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND event_key=$4",&[&ws,&epoch,&fact.correlation.request_id.as_str(),&event_key]).await?{if row.try_get::<_,String>(0).map_err(corrupt)?!=digest{return Err(ReportError::DataLoss)}continue}
            tx.execute("INSERT INTO observation_analysis_reason_decision(workspace,control_epoch,request_id,event_key,session_id,digest,carrier_bytes,detail) VALUES($1,$2,$3,$4,$5,$6,$7,$8)",&[&ws,&epoch,&fact.correlation.request_id.as_str(),&event_key,&fact.correlation.conversation_id.as_str(),&digest,&i64::try_from(body.len()).map_err(corrupt)?,&detail]).await?;
        }
    }
    Ok(())
}
/// Content-only erasure hides and purges failure carriers but keeps safe stage metadata.
pub(crate) async fn erase_request(
    tx: &Transaction<'_>,
    ws: &str,
    epoch: &str,
    id: &str,
    content_only: bool,
) -> Result<(), Error> {
    tx.execute("DELETE FROM observation_analysis_reason_decision WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",&[&ws,&epoch,&id]).await.map_err(storage)?;
    if !content_only {
        tx.execute("DELETE FROM observation_analysis_reason_member WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",&[&ws,&epoch,&id]).await.map_err(storage)?;
    }
    Ok(())
}

struct Candidate {
    segment: String,
}
async fn candidate(
    tx: &deadpool_postgres::Transaction<'_>,
    ws: &str,
    epoch: &str,
    session: &str,
    request: &str,
) -> Result<Option<Candidate>, Error> {
    let row=tx.query_opt("WITH candidates AS (SELECT m.segment_id,m.first_at_ms FROM observation_analysis_reason_member m WHERE m.workspace=$1 AND m.control_epoch=$2 AND m.request_id=$3 AND m.session_id=$4 UNION SELECT s.segment_id,s.first_at_ms FROM observation_query_turn_member t JOIN observation_analysis_reason_stage s ON s.workspace=t.workspace AND s.control_epoch=t.control_epoch AND s.segment_id=t.state::jsonb->>'segment_id' WHERE t.workspace=$1 AND t.control_epoch=$2 AND t.request_id=$3 AND NOT (t.state::jsonb->>'partial')::boolean AND s.session_id=$4 AND s.history IS NULL) SELECT s.segment_id,s.first_at_ms,c.first_at_ms FROM candidates c JOIN observation_analysis_reason_stage s ON s.workspace=$1 AND s.control_epoch=$2 AND s.segment_id=c.segment_id WHERE s.session_id=$4 AND s.last_at_ms>=0 AND s.last_at_ms<9223372036854775807 AND EXISTS(SELECT 1 FROM observation_query_request r WHERE r.workspace=$1 AND r.control_epoch=$2 AND r.request_id=$3 AND r.session_id=$4) AND NOT EXISTS(SELECT 1 FROM observation_query_tombstone t WHERE t.workspace=s.workspace AND t.control_epoch=s.control_epoch AND t.request_id=s.last_request_id AND NOT EXISTS(SELECT 1 FROM observation_query_request kept WHERE kept.workspace=t.workspace AND kept.control_epoch=t.control_epoch AND kept.request_id=t.request_id)) ORDER BY c.first_at_ms DESC,c.segment_id LIMIT 1",&[&ws,&epoch,&request,&session]).await.map_err(storage)?;
    row.map(|row| {
        if row.try_get::<_, i64>(1).map_err(storage)?
            != row.try_get::<_, i64>(2).map_err(storage)?
        {
            return Err(Error::Corrupt);
        }
        Ok(Candidate {
            segment: row.try_get(0).map_err(storage)?,
        })
    })
    .transpose()
}
/// Hydrate only the selected transition page's exact request/stage candidates.
pub(crate) async fn hydrate(
    tx: &deadpool_postgres::Transaction<'_>,
    reader: &ObservationReaderContext,
    epoch: &str,
    values: &mut [AnalysisTransitionV1],
    include_decision_failure: bool,
    now: i64,
) -> Result<(), Error> {
    reader.check(now, false, false)?;
    if reader.allowed_runs().is_some() {
        return Err(Error::Unauthorized);
    }
    let ws = reader.workspace().as_str();
    let identities = values
        .iter()
        .map(|value| (value.session_id.clone(), value.request_id.clone()))
        .collect::<BTreeSet<_>>();
    let mut selected = BTreeMap::<String, Vec<(String, String)>>::new();
    let mut cache = BTreeMap::new();
    for (session, request) in identities {
        reader.check(now, false, false)?;
        if let Some(candidate) = candidate(tx, ws, epoch, &session, &request).await? {
            selected
                .entry(candidate.segment)
                .or_default()
                .push((session.clone(), request.clone()));
        }
        cache.insert((session, request), (None, None));
    }
    // Keep at most one selected stage's potentially multi-megabyte histories alive.
    for (segment, identities) in selected {
        reader.check(now, false, false)?;
        let session = &identities.first().ok_or(Error::Corrupt)?.0;
        let query: PlanQualitySamplesQuery = serde_json::from_value(serde_json::json!({
            "session_id":session,"segment_id":segment,"limit":1,"include_routing_observations":true
        }))
        .map_err(storage)?;
        let (mut stages, _) = quality::load(tx, reader, epoch, &query, now).await?;
        let Some(mut stage) = stages.remove(&segment) else {
            continue;
        };
        let history = tx.query_one("SELECT history FROM observation_analysis_reason_stage WHERE workspace=$1 AND control_epoch=$2 AND segment_id=$3", &[&ws, &epoch, &segment]).await.map_err(storage)?
            .try_get::<_, Option<String>>(0).map_err(storage)?
            .map(|value| decode::<HistoryMembershipV1>(&value)).transpose()?;
        if let Some(history) = &history {
            history.validate().map_err(|_| Error::Corrupt)?;
        }
        let assessed = stage
            .assessed_history
            .as_ref()
            .map(|history| history.request_ids.iter().collect::<BTreeSet<_>>());
        if let Some(assessment) = &mut stage.sample.assessment {
            let covered = history.as_ref().is_none_or(|history| {
                !history.clipped
                    && !history.capture_partial
                    && assessed.as_ref().is_none_or(|assessed| {
                        history.request_ids.iter().all(|id| assessed.contains(id))
                    })
            });
            assessment.partial = stage.original_assessment_partial || !covered;
        }
        if let Some(first) = &stage.sample.first_request_id {
            let deleted: bool = tx.query_one("SELECT EXISTS(SELECT 1 FROM observation_query_tombstone WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3)", &[&ws, &epoch, first]).await.map_err(storage)?.get(0);
            if deleted {
                stage.sample.selection = None;
            }
        }
        for identity in identities {
            let mut sample = stage.sample.clone();
            if assessed
                .as_ref()
                .is_some_and(|members| !members.contains(&identity.1))
            {
                sample.assessment = None;
            }
            cache.get_mut(&identity).ok_or(Error::Corrupt)?.0 = Some(sample);
        }
    }
    if include_decision_failure {
        for ((session, request), (_, failure)) in &mut cache {
            reader.check(now, false, false)?;
            let rows=tx.query("SELECT d.detail,d.carrier_bytes FROM observation_analysis_reason_decision d JOIN observation_query_request r USING(workspace,control_epoch,request_id) WHERE d.workspace=$1 AND d.control_epoch=$2 AND d.request_id=$3 AND d.session_id=$4 AND r.session_id=$4 AND NOT EXISTS(SELECT 1 FROM observation_query_tombstone t WHERE t.workspace=d.workspace AND t.control_epoch=d.control_epoch AND t.request_id=d.request_id) LIMIT 2",&[&ws,&epoch,request,session]).await.map_err(storage)?;
            if rows.len() == 1 {
                let size: i64 = rows[0].try_get(1).map_err(storage)?;
                if size < 0 {
                    return Err(Error::Corrupt);
                }
                if size <= CARRIER_BYTES as i64 {
                    *failure = rows[0]
                        .try_get::<_, Option<String>>(0)
                        .map_err(storage)?
                        .map(|value| decode::<DecisionFallbackEvidenceV1>(&value))
                        .transpose()?;
                }
            }
        }
    }
    for value in values {
        let identity = (value.session_id.clone(), value.request_id.clone());
        let (reason, failure) = cache.get(&identity).ok_or(Error::Corrupt)?;
        value.reason = reason.clone();
        value.decision_failure = failure.clone();
    }
    Ok(())
}

#[cfg(test)]
#[path = "reasons_tests.rs"]
mod tests;
