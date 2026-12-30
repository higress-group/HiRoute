//! Bulk Direct writes. The caller already holds the stream head and, when
//! projections exist, the deletion fence and request/event identity locks.
use super::*;
use std::collections::BTreeSet;

pub(super) struct Stream<'a> {
    pub workspace: &'a str,
    pub epoch: &'a str,
    pub id: i64,
    pub kind: i32,
    pub query_enabled: bool,
}

impl Stream<'_> {
    /// Look through the stream scope even for old rows predating the direct
    /// unique index, whose denormalized workspace/epoch columns may be NULL.
    async fn existing(
        &self,
        tx: &Transaction<'_>,
        ids: &[&str],
    ) -> Result<BTreeMap<String, tokio_postgres::Row>, ReportError> {
        let sql = if self.query_enabled {
            "SELECT e.event_id,e.request_id,e.record,e.retired_digest
             FROM tier1_event e JOIN tier1_stream s ON s.id=e.stream_id
             WHERE s.workspace=$1 AND s.control_epoch=$2 AND s.stream=$3
               AND e.event_id=ANY($4::text[]) FOR UPDATE OF e"
        } else {
            "SELECT e.event_id,e.request_id,e.record,NULL::bytea
             FROM tier1_event e JOIN tier1_stream s ON s.id=e.stream_id
             WHERE s.workspace=$1 AND s.control_epoch=$2 AND s.stream=$3
               AND e.event_id=ANY($4::text[]) FOR UPDATE OF e"
        };
        let mut found = BTreeMap::new();
        for row in tx
            .query(
                &tx.prepare_cached(sql).await?,
                &[&self.workspace, &self.epoch, &self.kind, &ids],
            )
            .await?
        {
            if found.insert(row.get(0), row).is_some() {
                return Err(ReportError::DataLoss);
            }
        }
        Ok(found)
    }

    pub(super) async fn insert<'a>(
        &self,
        tx: &Transaction<'_>,
        records: &[&'a UsageRecord],
    ) -> Result<Vec<(&'a UsageRecord, Option<RequestErasure>)>, ReportError> {
        let mut unique = BTreeMap::new();
        let mut pending = Vec::new();
        for &r in records {
            if let Some(old) = unique.insert(r.event_id.as_str(), r) {
                if old != r {
                    return Err(ReportError::DataLoss);
                }
            } else {
                pending.push(r);
            }
        }
        let ids: Vec<_> = unique.keys().copied().collect();
        let existing = self.existing(tx, &ids).await?;
        let mut fresh = Vec::new();
        for record in pending {
            if let Some(row) = existing.get(&record.event_id) {
                verify(row, record)?;
            } else {
                fresh.push(record);
            }
        }
        if fresh.is_empty() {
            return Ok(Vec::new());
        }
        let requests: Vec<_> = fresh.iter().map(|r| r.request_id.as_str()).collect();
        let mut erased = BTreeMap::<String, RequestErasure>::new();
        if self.query_enabled {
            let stmt = tx
                .prepare_cached(
                    "SELECT request_id,content_only FROM observation_query_tombstone
                WHERE workspace=$1 AND control_epoch=$2 AND request_id=ANY($3::text[])",
                )
                .await?;
            for row in tx
                .query(&stmt, &[&self.workspace, &self.epoch, &requests])
                .await?
            {
                erased.insert(
                    row.get(0),
                    if row.get(1) {
                        RequestErasure::ContentOnly
                    } else {
                        RequestErasure::Full
                    },
                );
            }
        }
        let sequences: Vec<_> = fresh.iter().map(|r| r.sequence.to_string()).collect();
        let events: Vec<_> = fresh.iter().map(|r| r.event_id.as_str()).collect();
        let mut bodies = Vec::new();
        let mut retired = Vec::new();
        for r in &fresh {
            let encoded = r.encode_to_vec();
            if erased.contains_key(&r.request_id) {
                retired.push(Some(Sha256::digest(encoded).to_vec()));
                bodies.push(Vec::new());
            } else {
                retired.push(None);
                bodies.push(encoded);
            }
        }
        let mut args: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![
            &self.id,
            &self.workspace,
            &self.epoch,
            &self.kind,
            &sequences,
            &events,
            &requests,
            &bodies,
        ];
        let sql = if self.query_enabled {
            args.push(&retired);
            "INSERT INTO tier1_event(stream_id,workspace,control_epoch,stream,sequence,event_id,request_id,record,retired_digest)
             SELECT $1,$2,$3,$4,seq::numeric,event,request,body,digest
             FROM unnest($5::text[],$6::text[],$7::text[],$8::bytea[],$9::bytea[]) AS i(seq,event,request,body,digest)
             ON CONFLICT DO NOTHING RETURNING event_id"
        } else {
            "INSERT INTO tier1_event(stream_id,workspace,control_epoch,stream,sequence,event_id,request_id,record)
             SELECT $1,$2,$3,$4,seq::numeric,event,request,body
             FROM unnest($5::text[],$6::text[],$7::text[],$8::bytea[]) AS i(seq,event,request,body)
             ON CONFLICT DO NOTHING RETURNING event_id"
        };
        let inserted: BTreeSet<String> = tx
            .query(&tx.prepare_cached(sql).await?, &args)
            .await?
            .into_iter()
            .map(|r| r.get(0))
            .collect();
        // The stream PK checks all sequence collisions, including two new
        // records in this batch. A skipped insert must be an exact retry.
        if inserted.len() != fresh.len() {
            let skipped: Vec<_> = events
                .iter()
                .copied()
                .filter(|id| !inserted.contains(*id))
                .collect();
            let rows = self.existing(tx, &skipped).await?;
            for r in &fresh {
                if !inserted.contains(&r.event_id) {
                    verify(rows.get(&r.event_id).ok_or(ReportError::DataLoss)?, r)?;
                }
            }
        }
        let added: Vec<_> = fresh
            .iter()
            .zip(bodies.iter())
            .filter(|(r, _)| inserted.contains(&r.event_id))
            .map(|(r, body)| (*r, erased.get(&r.request_id).copied(), body))
            .collect();
        if self.query_enabled && self.kind == UsageStream::ExecutionFact as i32 {
            let mut producer_epochs = Vec::new();
            let mut seqs = Vec::new();
            let mut event_ids = Vec::new();
            let mut digests = Vec::new();
            for (r, erasure, body) in &added {
                if erasure.is_none() && !body.is_empty() {
                    producer_epochs.push(r.producer_epoch.as_str());
                    seqs.push(r.sequence.to_string());
                    event_ids.push(r.event_id.as_str());
                    digests.push(Sha256::digest(body).to_vec());
                }
            }
            if !seqs.is_empty() {
                let stmt = tx
                    .prepare_cached(
                        "INSERT INTO observation_query_execution_delivery
                         (workspace,control_epoch,producer_epoch,sequence,stream_id,event_id,digest)
                         SELECT $1,$2,u.producer_epoch,u.seq::numeric,$3,u.event_id,u.digest
                         FROM unnest($4::text[],$5::text[],$6::text[],$7::bytea[]) WITH ORDINALITY
                              AS u(producer_epoch,seq,event_id,digest,ord)
                         ORDER BY u.ord ON CONFLICT DO NOTHING",
                    )
                    .await?;
                tx.execute(
                    &stmt,
                    &[
                        &self.workspace,
                        &self.epoch,
                        &self.id,
                        &producer_epochs,
                        &seqs,
                        &event_ids,
                        &digests,
                    ],
                )
                .await?;
            }
        }
        Ok(added
            .into_iter()
            .map(|(r, erasure, _)| (r, erasure))
            .collect())
    }
}

fn verify(row: &tokio_postgres::Row, record: &UsageRecord) -> Result<(), ReportError> {
    let bytes = record.encode_to_vec();
    if row.get::<_, &str>(1) == record.request_id
        && (row.get::<_, &[u8]>(2) == bytes
            || row
                .get::<_, Option<&[u8]>>(3)
                .is_some_and(|digest| digest == &Sha256::digest(&bytes)[..]))
    {
        Ok(())
    } else {
        Err(ReportError::DataLoss)
    }
}
