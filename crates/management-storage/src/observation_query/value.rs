//! Exact request-pinned value reads from the serving epoch.
use super::*;
use hiroute_domain::*;
mod aggregate;
mod archived;
pub(super) use aggregate::ValueAggregate;
const DAY: i64 = 86_400_000;

fn identifier(s: &str) -> bool {
    !s.is_empty() && s.len() <= 256 && !s.chars().any(char::is_control)
}

fn add_row(aggregate: &mut ValueAggregate, row: &tokio_postgres::Row) -> Result<(), Error> {
    let value: ObservationValuationSummaryV2 =
        decode(&row.try_get::<_, String>(0).map_err(storage)?)?;
    if value.request_id.as_str() != row.try_get::<_, String>(3).map_err(storage)?
        || value.schema != "hiroute.observation.valuation-summary/v2"
    {
        return Err(Error::Corrupt);
    }
    let billing: Vec<crate::tier1::BilledAttempt> =
        decode(&row.try_get::<_, String>(1).map_err(storage)?)?;
    aggregate.add_request(
        &value,
        &billing,
        &row.try_get::<_, String>(2).map_err(storage)?,
    )
}

async fn totals(
    tx: &tokio_postgres::Transaction<'_>,
    reader: &ObservationReaderContext,
    epoch: &str,
    watermark: i64,
    q: &ObservationValueQueryV2,
    now: i64,
) -> Result<ObservationValueSummaryV2, Error> {
    let scoped = reader.allowed_runs().is_some() || q.session_id.is_some();
    let from = if scoped {
        q.from_ms.max(
            now.saturating_sub(hiroute_observation::managed_text::RETENTION_MS)
                .saturating_add(1),
        )
    } else {
        q.from_ms
    };
    let runs = reader
        .allowed_runs()
        .map(|v| v.iter().cloned().collect::<Vec<_>>());
    let rows = tx
        .query(
            "SELECT r.valuation,r.billing,r.traffic_kind,r.request_id
             FROM observation_query_request r
             LEFT JOIN observation_query_relation l USING(workspace,control_epoch,request_id)
             WHERE r.workspace=$1 AND r.control_epoch=$2
               AND r.started_at_ms>=$3 AND r.started_at_ms<$4 AND r.id<=$5
               AND ($6::text IS NULL OR r.session_id=$6)
               AND ($7::text IS NULL OR r.plan_id=$7)
               AND ($8::text[] IS NULL OR (NOT l.conflicted AND l.run_id=ANY($8)))",
            &[
                &reader.workspace().as_str(),
                &epoch,
                &from,
                &q.to_ms,
                &watermark,
                &q.session_id,
                &q.plan_id,
                &runs,
            ],
        )
        .await
        .map_err(storage)?;
    let mut aggregate = ValueAggregate::default();
    for row in rows {
        reader.check(now, false, false)?;
        add_row(&mut aggregate, &row)?;
    }
    let archive = if scoped {
        false
    } else {
        archived::totals(tx, reader, epoch, q, now, &mut aggregate).await?
    };
    aggregate.summary(q, scoped && from > q.from_ms, archive)
}

impl PgObservationStore {
    pub(super) fn value_report(
        &self,
        reader: &ObservationReaderContext,
        q: &ObservationValueQueryV2,
        group: ValueGroupByV1,
        now: i64,
    ) -> Result<ObservationValueReportV2, Error> {
        reader.check(now, false, false)?;
        self.check_workspace(reader.workspace())?;
        if q.from_ms < 0
            || q.from_ms > q.to_ms
            || [&q.session_id, &q.plan_id, &q.currency]
                .into_iter()
                .flatten()
                .any(|s| !identifier(s))
            || (group == ValueGroupByV1::Day
                && q.to_ms.saturating_sub(1) / DAY - q.from_ms / DAY >= 200)
        {
            return Err(Error::InvalidQuery);
        }
        let reader = reader
            .clone()
            .with_query_deadline(read_deadline(reader).ok_or(Error::ReadTimeout)?);
        let q = q.clone();
        let epoch = self.epoch.clone();
        self.bridge
            .run(read_deadline(&reader), move |pool| async move {
                let mut db = pool.get_fast().await.map_err(storage)?;
                let tx = db
                    .build_transaction()
                    .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
                    .read_only(true)
                    .start()
                    .await
                    .map_err(storage)?;
                let visibility = visibility(&tx, reader.workspace().as_str(), &epoch).await?;
                let watermark = request_watermark(&tx, reader.workspace().as_str(), &epoch).await?;
                let summary = totals(&tx, &reader, &epoch, watermark, &q, now).await?;
                let mut days = Vec::new();
                if group == ValueGroupByV1::Day {
                    let mut from = q.from_ms;
                    while from < q.to_ms {
                        let to = (from / DAY + 1).saturating_mul(DAY).min(q.to_ms);
                        days.push(
                            totals(
                                &tx,
                                &reader,
                                &epoch,
                                watermark,
                                &ObservationValueQueryV2 {
                                    from_ms: from,
                                    to_ms: to,
                                    ..q.clone()
                                },
                                now,
                            )
                            .await?,
                        );
                        from = to;
                    }
                }
                tx.commit().await.map_err(storage)?;
                check_visibility(&db, reader.workspace().as_str(), &epoch, visibility).await?;
                reader.check(now, false, false)?;
                Ok(ObservationValueReportV2 {
                    summary,
                    group_by: group,
                    day_timezone: (group == ValueGroupByV1::Day).then(|| "UTC".into()),
                    days,
                })
            })
    }
}
