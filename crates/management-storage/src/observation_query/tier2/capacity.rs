use super::{coverage::StreamKey, *};
use tokio_postgres::types::ToSql;

pub(super) fn detail() -> ObservationNackDetailV1 {
    ObservationNackDetailV1::InvalidEnvelope {
        violation: ObservationEnvelopeViolationV1::InvalidFieldValue,
        field: Some("retained_capacity".into()),
    }
}

pub(super) async fn record_rejection(
    tx: &Transaction<'_>,
    key: &StreamKey,
    sequence: &str,
    bytes: i64,
) -> Result<(), Error> {
    // The observation fence and stream row are already locked. Keep the
    // refusal and byte count durable with the prefix, after the savepoint
    // rollback has removed the failed chunk and all its side effects.
    let mut params = key.params().to_vec();
    params.extend([&sequence as &(dyn ToSql + Sync), &bytes]);
    tx.execute(
        "WITH rejection AS (
             INSERT INTO observation_tier2_capacity_rejection
                    (workspace,control_epoch,channel,producer_id,producer_epoch,stream_id,sequence)
             VALUES ($1,$2,$3,$4,$5,$6,$7::text::numeric)
             ON CONFLICT DO NOTHING RETURNING 1
         )
         INSERT INTO observation_tier2_usage
                (workspace,control_epoch,rejected_captures,last_rejected_at_ms,last_rejected_bytes)
         SELECT $1,$2,1,floor(extract(epoch FROM clock_timestamp())*1000)::bigint,$8::bigint FROM rejection
         ON CONFLICT (workspace,control_epoch) DO UPDATE
         SET rejected_captures=observation_tier2_usage.rejected_captures+1,
             last_rejected_at_ms=EXCLUDED.last_rejected_at_ms,
             last_rejected_bytes=EXCLUDED.last_rejected_bytes",
        &params,
    )
    .await
    .map_err(storage)?;
    Ok(())
}

pub(super) async fn clear_accounted(
    tx: &Transaction<'_>,
    key: &StreamKey,
    sequence: &str,
) -> Result<(), Error> {
    let mut params = key.params().to_vec();
    params.push(&sequence);
    tx.execute(
        "DELETE FROM observation_tier2_capacity_rejection
         WHERE workspace=$1 AND control_epoch=$2 AND channel=$3 AND producer_id=$4
           AND producer_epoch=$5 AND stream_id=$6 AND sequence<=$7::text::numeric",
        &params,
    )
    .await
    .map_err(storage)?;
    Ok(())
}
