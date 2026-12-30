//! Receipts retain the original receive decision for each accepted sequence.
use super::{coverage::StreamKey, *};
use deadpool_postgres::Transaction as DeadpoolTransaction;
use tokio_postgres::Row;

const MATCH: &str = "workspace=$1 AND control_epoch=$2 AND channel=$3 AND producer_id=$4 AND producer_epoch=$5 AND stream_id=$6";

pub(super) async fn find(
    tx: &DeadpoolTransaction<'_>,
    stream_id: Option<i64>,
    sequence: &str,
) -> Result<Option<Row>, Error> {
    let Some(stream_id) = stream_id else {
        return Ok(None);
    };
    let stmt = tx
        .prepare_cached(
            "SELECT event_id,'sha256:'||encode(digest,'hex'),bundle,contiguous::text,content_ack
             FROM observation_tier2_receipt
             WHERE receipt_stream_id=$1 AND sequence=$2::text::numeric",
        )
        .await
        .map_err(storage)?;
    tx.query_opt(&stmt, &[&stream_id, &sequence])
        .await
        .map_err(storage)
}

pub(super) fn replay_ack(row: &Row, record: &Tier2Record) -> Result<ObservationAckV2, Error> {
    Ok(ObservationAckV2 {
        schema_version: OBSERVATION_ACK_SCHEMA_V2.into(),
        identity: identity(record),
        highest_contiguous_sequence: numeric(&row.get::<_, String>(3))?,
        highest_accounted_sequence: record.sequence(),
        content_acknowledgement: row
            .get::<_, Option<String>>(4)
            .as_deref()
            .map(decode)
            .transpose()?,
    })
}

pub(super) async fn alias(
    tx: &DeadpoolTransaction<'_>,
    stream_id: Option<i64>,
    event_id: &str,
) -> Result<Option<String>, Error> {
    let Some(stream_id) = stream_id else {
        return Ok(None);
    };
    let stmt = tx
        .prepare_cached(
            "SELECT 'sha256:'||encode(digest,'hex') FROM observation_tier2_receipt
             WHERE receipt_stream_id=$1 AND event_id=$2",
        )
        .await
        .map_err(storage)?;
    tx.query_opt(&stmt, &[&stream_id, &event_id])
        .await
        .map(|row| row.map(|row| row.get(0)))
        .map_err(storage)
}

pub(super) async fn has_data(
    tx: &DeadpoolTransaction<'_>,
    stream_id: Option<i64>,
    first: u64,
    last: u64,
) -> Result<bool, Error> {
    let Some(stream_id) = stream_id else {
        return Ok(false);
    };
    let first = first.to_string();
    let last = last.to_string();
    let stmt = tx
        .prepare_cached(
            "SELECT EXISTS (
                 SELECT 1 FROM observation_tier2_receipt WHERE data_record
                 AND receipt_stream_id=$1
                 AND sequence BETWEEN $2::text::numeric AND $3::text::numeric
             )",
        )
        .await
        .map_err(storage)?;
    tx.query_one(&stmt, &[&stream_id, &first, &last])
        .await
        .map(|row| row.get(0))
        .map_err(storage)
}

pub(super) async fn persist(
    tx: &DeadpoolTransaction<'_>,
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
    let stmt = tx
        .prepare_cached(
            "INSERT INTO observation_tier2_receipt
                 (receipt_stream_id,sequence,event_id,digest,bundle,contiguous,content_ack,data_record)
             VALUES($1,$2::text::numeric,$3,decode(substr($4::text,8),'hex'),$5,$6::text::numeric,$7,$8)",
        )
        .await
        .map_err(storage)?;
    tx.execute(
        &stmt,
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
    tx: &DeadpoolTransaction<'_>,
    key: &StreamKey,
) -> Result<i64, tokio_postgres::Error> {
    // Call only after a keyed lookup found no mapping. The follow-up statement
    // can see a mapping concurrently allocated by another ingest transaction.
    let insert = tx
        .prepare_cached(
            "INSERT INTO observation_tier2_receipt_stream
                 (workspace,control_epoch,channel,producer_id,producer_epoch,stream_id)
             VALUES($1,$2,$3,$4,$5,$6)
             ON CONFLICT(workspace,control_epoch,channel,producer_id,producer_epoch,stream_id)
             DO NOTHING",
        )
        .await?;
    tx.execute(&insert, &key.params()).await?;
    let select = tx
        .prepare_cached(&format!(
            "SELECT id FROM observation_tier2_receipt_stream WHERE {MATCH}"
        ))
        .await?;
    tx.query_one(&select, &key.params())
        .await
        .map(|row| row.get(0))
}
