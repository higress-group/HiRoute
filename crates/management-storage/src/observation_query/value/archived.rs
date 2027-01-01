//! Preserve retained monetary rollups without restoring deleted session detail.
use super::*;
use tokio_postgres::Transaction;

fn whole_day(day: i64, q: &ObservationValueQueryV2) -> Result<bool, Error> {
    let start = day.checked_mul(DAY).ok_or(Error::Corrupt)?;
    let end = start.checked_add(DAY).ok_or(Error::Corrupt)?;
    Ok(start >= q.from_ms && end <= q.to_ms)
}

pub(super) async fn totals(
    tx: &Transaction<'_>,
    reader: &ObservationReaderContext,
    epoch: &str,
    q: &ObservationValueQueryV2,
    now: i64,
    aggregate: &mut ValueAggregate,
) -> Result<bool, Error> {
    let mut boundary = false;
    let rows = tx.query("SELECT a.day,a.aggregate FROM observation_query_archive a WHERE a.workspace=$1 AND a.control_epoch=$2 AND ($3::text IS NULL OR a.plan_id=$3) AND a.day*86400000<$5 AND (a.day+1)*86400000>$4",
        &[&reader.workspace().as_str(), &epoch, &q.plan_id, &q.from_ms, &q.to_ms]).await.map_err(storage)?;
    for row in rows {
        reader.check(now, false, false)?;
        if whole_day(row.try_get(0).map_err(storage)?, q)? {
            aggregate.merge(&decode::<ValueAggregate>(
                &row.try_get::<_, String>(1).map_err(storage)?,
            )?)?;
        } else {
            boundary = true;
        }
    }
    Ok(boundary)
}
