//! Read the full accounting history without repeating persisted safe-fact writes.
use super::*;
use crate::tier1::bill_projected_facts;
use prost::Message;

pub(super) struct Record {
    stream_id: i64,
    pub record: UsageRecord,
    pub fact: Option<ExecutionFactEnvelopeV1>,
    persisted: bool,
}

pub(super) async fn load(
    tx: &deadpool_postgres::Transaction<'_>,
    ws: &str,
    epoch: &str,
    request: &str,
) -> Result<Option<Vec<Record>>, ReportError> {
    let rows = tx
        .query(
            &tx.prepare_cached(
                "SELECT e.stream_id,e.record,EXISTS(
             SELECT 1 FROM observation_query_fact f
             WHERE f.workspace=$1 AND f.control_epoch=$2
               AND f.request_id=e.request_id
               AND f.stream_id=e.stream_id AND f.sequence=e.sequence)
         FROM tier1_event e JOIN tier1_stream s ON s.id=e.stream_id
         WHERE s.workspace=$1 AND s.control_epoch=$2 AND e.request_id=$3
           AND e.sequence<=s.through_sequence AND octet_length(e.record)>0
         ORDER BY s.producer_epoch,s.stream,e.sequence",
            )
            .await?,
            &[&ws, &epoch, &request],
        )
        .await?;
    let committed = rows
        .into_iter()
        .map(|row| {
            let record =
                UsageRecord::decode(row.get::<_, &[u8]>(1)).map_err(|_| ReportError::DataLoss)?;
            let fact = if record.stream == UsageStream::ExecutionFact as i32 {
                Some(
                    project_execution_payload(&record.envelope)
                        .map_err(|_| ReportError::InvalidRecord)?,
                )
            } else {
                None
            };
            // Admission binds the envelope sequence to the wire sequence.
            // Also require that identity here for historical rows before
            // treating a stored projection as the current decoded fact.
            let persisted = row.get::<_, bool>(2)
                && fact
                    .as_ref()
                    .is_some_and(|fact| fact.sequence == record.sequence);
            Ok(Record {
                stream_id: row.get(0),
                record,
                fact,
                persisted,
            })
        })
        .collect::<Result<Vec<_>, ReportError>>()?;
    let sessions = committed
        .iter()
        .filter_map(|record| record.fact.as_ref())
        .map(|fact| fact.correlation.conversation_id.as_str())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    if sessions.is_empty() {
        return Ok(Some(committed));
    }
    // Older raw events can predate installation of the query schema. They must
    // still pass every session erasure fence before any history is projected.
    // One lookup covers all their sessions under the existing deletion fence.
    let tombstones = session_tombstones(tx, ws, epoch, &sessions).await?;
    for record in &committed {
        if let Some(fact) = &record.fact
            && let Some(through) = tombstones.get(fact.correlation.conversation_id.as_str())
            && fact.occurred_at_ms().map_err(|_| ReportError::DataLoss)? <= *through
            && retire_deleted_session(tx, ws, epoch, &record.record).await?
        {
            return Ok(None);
        }
    }
    Ok(Some(committed))
}

pub(super) fn bill(rows: &[Record]) -> Result<Vec<BilledAttempt>, ReportError> {
    bill_projected_facts(rows.iter().filter_map(|row| {
        let fact = row.fact.as_ref()?;
        let bundle_revision = row
            .record
            .bundle_version
            .as_ref()
            .map(|b| b.bundle_revision);
        Some(Ok((fact, bundle_revision)))
    }))
}

/// One deletion-fenced lookup for all sessions in an incoming or retained batch.
pub(crate) async fn session_tombstones(
    tx: &deadpool_postgres::Transaction<'_>,
    ws: &str,
    epoch: &str,
    sessions: &[&str],
) -> Result<BTreeMap<String, i64>, tokio_postgres::Error> {
    if sessions.is_empty() {
        return Ok(BTreeMap::new());
    }
    Ok(tx
        .query(
            &tx.prepare_cached(
                "SELECT session_id,through_ms FROM observation_query_session_tombstone
         WHERE workspace=$1 AND control_epoch=$2 AND session_id=ANY($3::text[])",
            )
            .await?,
            &[&ws, &epoch, &sessions],
        )
        .await?
        .into_iter()
        .map(|row| (row.get::<_, String>(0), row.get::<_, i64>(1)))
        .collect())
}

/// Preserve original projection order, including during backfill of raw events
/// that predate the query schema. Bound each bind independently of history size.
pub(super) async fn persist_missing(
    tx: &deadpool_postgres::Transaction<'_>,
    ws: &str,
    epoch: &str,
    rows: &[Record],
) -> Result<(), ReportError> {
    for chunk in rows.chunks(32) {
        let mut requests = Vec::new();
        let mut streams = Vec::new();
        let mut sequences = Vec::new();
        let mut bodies = Vec::new();
        for row in chunk.iter().filter(|row| !row.persisted) {
            let Some(fact) = &row.fact else { continue };
            requests.push(fact.correlation.request_id.as_str());
            streams.push(row.stream_id);
            sequences.push(fact.sequence.to_string());
            bodies.push(safe_fact_json(fact, &row.record.envelope, false)?);
        }
        if bodies.is_empty() {
            continue;
        }
        let write = tx.prepare_cached(
            "INSERT INTO observation_query_fact(workspace,control_epoch,request_id,stream_id,sequence,safe_fact)
             SELECT $1,$2,request,stream,seq::numeric,body
             FROM unnest($3::text[],$4::bigint[],$5::text[],$6::text[]) WITH ORDINALITY AS f(request,stream,seq,body,ord)
             ORDER BY ord ON CONFLICT DO NOTHING"
        ).await?;
        tx.execute(
            &write,
            &[&ws, &epoch, &requests, &streams, &sequences, &bodies],
        )
        .await?;
    }
    Ok(())
}
