//! Compact receipts retain the receive contract after the full v1 row is moved.
use super::{coverage::StreamKey, *};
use std::sync::atomic::Ordering;
use tokio_postgres::{Row, error::SqlState, types::ToSql};

const MATCH: &str = "workspace=$1 AND control_epoch=$2 AND channel=$3 AND producer_id=$4 AND producer_epoch=$5 AND stream_id=$6";
const COMPACTION_BATCH: i64 = 128;

pub(super) async fn find(
    tx: &Transaction<'_>,
    params: &[&(dyn ToSql + Sync)],
) -> Result<Option<Row>, Error> {
    // Both probes must share a statement snapshot. A concurrent move can
    // commit between statements, even while the receiver holds its write fence.
    tx.query_opt(
        &format!(
            "SELECT event_id,digest,bundle,feedback,NULL::text,NULL::text
             FROM observation_tier2_event WHERE {MATCH} AND sequence=$7::text::numeric
             UNION ALL
             SELECT event_id,'sha256:'||encode(digest,'hex'),bundle,NULL::text,contiguous::text,content_ack
             FROM observation_tier2_receipt WHERE sequence=$7::text::numeric AND
             receipt_stream_id=(SELECT id FROM observation_tier2_receipt_stream WHERE {MATCH})"
        ),
        params,
    )
    .await
    .map_err(storage)
}

pub(super) fn replay_ack(row: &Row, record: &Tier2Record) -> Result<ObservationAckV2, Error> {
    if let Some(legacy) = row.get::<_, Option<String>>(3) {
        return decode(&legacy);
    }
    Ok(ObservationAckV2 {
        schema_version: OBSERVATION_ACK_SCHEMA_V2.into(),
        identity: identity(record),
        highest_contiguous_sequence: numeric(&row.get::<_, String>(4))?,
        highest_accounted_sequence: record.sequence(),
        content_acknowledgement: row
            .get::<_, Option<String>>(5)
            .as_deref()
            .map(decode)
            .transpose()?,
    })
}

pub(super) async fn alias(
    tx: &Transaction<'_>,
    key: &StreamKey,
    event_id: &str,
) -> Result<Option<String>, Error> {
    let mut params = key.params().to_vec();
    params.push(&event_id);
    tx.query_opt(
        &format!(
            "SELECT digest FROM observation_tier2_event WHERE {MATCH} AND event_id=$7
             UNION ALL
             SELECT 'sha256:'||encode(digest,'hex') FROM observation_tier2_receipt WHERE event_id=$7 AND
             receipt_stream_id=(SELECT id FROM observation_tier2_receipt_stream WHERE {MATCH})"
        ),
        &params,
    )
    .await
    .map(|row| row.map(|row| row.get(0)))
    .map_err(storage)
}

pub(super) async fn has_data(
    tx: &Transaction<'_>,
    key: &StreamKey,
    first: u64,
    last: u64,
) -> Result<bool, Error> {
    let first = first.to_string();
    let last = last.to_string();
    let mut params = key.params().to_vec();
    params.extend([&first as &(dyn ToSql + Sync), &last]);
    tx.query_one(
        &format!(
            "SELECT EXISTS (
                 SELECT 1 FROM observation_tier2_receipt WHERE data_record
                 AND sequence BETWEEN $7::text::numeric AND $8::text::numeric AND
                 receipt_stream_id=(SELECT id FROM observation_tier2_receipt_stream WHERE {MATCH})
             ) OR CASE WHEN EXISTS (
                 SELECT 1 FROM observation_tier2_receipt_compaction
                 WHERE workspace=$1 AND control_epoch=$2 AND drained
             ) THEN false ELSE EXISTS (
                 SELECT 1 FROM observation_tier2_event WHERE {MATCH} AND data_record
                 AND sequence BETWEEN $7::text::numeric AND $8::text::numeric
             ) END"
        ),
        &params,
    )
    .await
    .map(|row| row.get(0))
    .map_err(storage)
}

pub(super) async fn persist(
    tx: &Transaction<'_>,
    key: &StreamKey,
    stream_id: Option<i64>,
    record: &Tier2Record,
    bundle: &[u8],
    ack: &ObservationAckV2,
    data_record: bool,
) -> Result<(), Error> {
    let stream_id = match stream_id {
        Some(id) => id,
        None => ensure_stream_id(tx, key).await.map_err(storage)?,
    };
    let content_ack = ack
        .content_acknowledgement
        .as_ref()
        .map(encode)
        .transpose()?;
    tx.execute(
        "INSERT INTO observation_tier2_receipt
             (receipt_stream_id,sequence,event_id,digest,bundle,contiguous,content_ack,data_record)
         VALUES($1,$2::text::numeric,$3,decode(substr($4::text,8),'hex'),$5,$6::text::numeric,$7,$8)",
        &[
            &stream_id,
            &ack.highest_accounted_sequence.to_string(),
            &record.event_id(),
            &record.digest.as_str(),
            &bundle,
            &ack.highest_contiguous_sequence.to_string(),
            &content_ack,
            &data_record,
        ],
    )
    .await
    .map_err(storage)?;
    Ok(())
}

async fn ensure_stream_id(
    tx: &Transaction<'_>,
    key: &StreamKey,
) -> Result<i64, tokio_postgres::Error> {
    // Call only after a keyed lookup found no mapping. The follow-up statement
    // can see a mapping concurrently allocated by receipt compaction or ingest.
    tx.execute(
        "INSERT INTO observation_tier2_receipt_stream
             (workspace,control_epoch,channel,producer_id,producer_epoch,stream_id)
         VALUES($1,$2,$3,$4,$5,$6)
         ON CONFLICT(workspace,control_epoch,channel,producer_id,producer_epoch,stream_id)
         DO NOTHING",
        &key.params(),
    )
    .await?;
    tx.query_one(
        &format!("SELECT id FROM observation_tier2_receipt_stream WHERE {MATCH}"),
        &key.params(),
    )
    .await
    .map(|row| row.get(0))
}

pub(in crate::observation_query) fn compact_receipts(
    store: &PgObservationStore,
    workspace: &WorkspaceId,
) -> Result<(), Error> {
    let workspace = workspace.clone();
    let bound = store.read_workspace.is_some();
    let current = store.epoch.clone();
    let scan = store.historical_receipt_scan.clone();
    store.bridge.run(None, move |pool| async move {
        let mut db = pool.get().await.map_err(storage)?;
        let historical = if bound {
            let mut epochs = super::super::recovery::epochs(&**db, &workspace, &current).await?;
            epochs.pop();
            if epochs.is_empty() {
                None
            } else {
                Some(epochs[scan.fetch_add(1, Ordering::Relaxed) % epochs.len()].clone())
            }
        } else {
            None
        };
        let current = compact_scope(&mut db, workspace.as_str(), &current).await;
        let historical = match historical {
            Some(epoch) => compact_scope(&mut db, workspace.as_str(), &epoch).await,
            None => Ok(()),
        };
        current.and(historical)
    })
}

async fn compact_scope(
    db: &mut crate::PgSession,
    workspace: &str,
    epoch: &str,
) -> Result<(), Error> {
    let tx = db.transaction().await.map_err(storage)?;
    match move_batch(&tx, workspace, epoch).await {
        Ok(()) => tx.commit().await.map_err(storage),
        // A writer can allocate a mapping concurrently. Yield this pass rather
        // than waiting on a foreground transaction or a database maintenance lock.
        Err(error) if error.code() == Some(&SqlState::LOCK_NOT_AVAILABLE) => {
            tx.rollback().await.map_err(storage)
        }
        Err(error) => {
            let code = error.code().map_or("none", SqlState::code);
            eprintln!("management Tier2 receipt compaction: sqlstate={code}");
            Err(storage(error))
        }
    }
}

async fn move_batch(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
) -> Result<(), tokio_postgres::Error> {
    tx.batch_execute("SET LOCAL synchronous_commit=on; SET LOCAL lock_timeout='25ms'")
        .await?;
    // Coordinate only competing compaction passes. Receive never takes this
    // lock; it reads the two receipt layouts through one MVCC snapshot.
    let acquired: bool = tx
        .query_one(
            "SELECT pg_try_advisory_xact_lock(hashtextextended(
             jsonb_build_array('hiroute/tier2-receipt-compaction/v1',$1::text,$2::text)::text,0))",
            &[&workspace, &epoch],
        )
        .await?
        .get(0);
    if !acquired {
        return Ok(());
    }

    let cursor = tx
        .query_opt(
            "SELECT channel,producer_id,producer_epoch,stream_id,sequence::text,drained
         FROM observation_tier2_receipt_compaction WHERE workspace=$1 AND control_epoch=$2",
            &[&workspace, &epoch],
        )
        .await?;
    if cursor.as_ref().is_some_and(|row| row.get::<_, bool>(5)) {
        return Ok(());
    }
    let mut params: Vec<&(dyn ToSql + Sync)> = vec![&workspace, &epoch];
    let after: [String; 5];
    let seek = if let Some(cursor) = cursor {
        after = std::array::from_fn(|index| cursor.get(index));
        params.extend(after.iter().map(|part| part as &(dyn ToSql + Sync)));
        "AND (channel,producer_id,producer_epoch,stream_id,sequence) > ($3,$4,$5,$6,$7::text::numeric)"
    } else {
        ""
    };

    // The legacy PK seeks directly beyond the last committed batch even if
    // old snapshots still pin its dead index entries.
    let Some(row) = tx
        .query_opt(
            &format!(
                "WITH first_event AS MATERIALIZED (
             SELECT workspace,control_epoch,channel,producer_id,producer_epoch,stream_id,sequence
             FROM observation_tier2_event WHERE workspace=$1 AND control_epoch=$2 {seek}
             ORDER BY channel,producer_id,producer_epoch,stream_id,sequence LIMIT 1
         )
         SELECT e.channel,e.producer_id,e.producer_epoch,e.stream_id,e.sequence::text,s.id
         FROM first_event e LEFT JOIN observation_tier2_receipt_stream s
              USING (workspace,control_epoch,channel,producer_id,producer_epoch,stream_id)
         "
            ),
            &params,
        )
        .await?
    else {
        tx.execute(
            "INSERT INTO observation_tier2_receipt_compaction(workspace,control_epoch,drained)
             VALUES($1,$2,true) ON CONFLICT(workspace,control_epoch) DO UPDATE SET drained=true",
            &[&workspace, &epoch],
        )
        .await?;
        return Ok(());
    };
    let key = StreamKey {
        workspace: workspace.into(),
        epoch: epoch.into(),
        channel: row.get(0),
        producer_id: row.get(1),
        producer_epoch: row.get(2),
        stream_id: row.get(3),
    };
    let Some(id): Option<i64> = row.get(5) else {
        // Commit the new mapping separately so a foreground first write
        // never waits on a mapping held by the legacy copy/delete batch.
        ensure_stream_id(tx, &key).await?;
        return Ok(());
    };
    let first: String = row.get(4);
    let mut params = key.params().to_vec();
    params.extend([
        &id as &(dyn ToSql + Sync),
        &COMPACTION_BATCH,
        &OBSERVATION_ACK_SCHEMA_V2,
        &first,
    ]);
    tx.execute(include_str!("receipt/compact.sql"), &params)
        .await?;
    Ok(())
}
