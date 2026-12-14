//! Exact request-pinned value reads across the operator-admitted epoch lineage.
use super::*;
use hiroute_domain::*;
mod aggregate;
mod archived;
pub(super) use aggregate::ValueAggregate;
use recovery::{ListParameters, ListScope};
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
    scope: &ListScope,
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
    let population = scope
        .population(
            tx,
            from,
            q.to_ms,
            watermark,
            runs.as_ref(),
            ListParameters {
                epochs: "$2",
                from: "$3",
                to: "$4",
                watermark: "$5",
            },
        )
        .await?;
    let selected = format!(
        "{} value_requests AS (SELECT r.* FROM {} r LEFT JOIN observation_query_relation l USING(workspace,control_epoch,request_id) WHERE r.workspace=$1 AND {} AND r.started_at_ms>=$3 AND r.started_at_ms<$4 AND r.id<=$5 AND ($6::text IS NULL OR r.session_id=$6) AND ($7::text IS NULL OR r.plan_id=$7) AND ($8::text[] IS NULL OR (NOT l.conflicted AND l.run_id=ANY($8)))) ",
        population.prefix, population.requests, population.scope
    );
    let rows = tx
        .query(
            &(selected.clone()
                + "SELECT valuation,billing,traffic_kind,request_id FROM value_requests"),
            &[
                &reader.workspace().as_str(),
                &scope.epochs,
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
    let imported: bool = tx
        .query_one(
            "SELECT to_regclass('offline_import_legacy_value') IS NOT NULL",
            &[],
        )
        .await
        .map_err(storage)?
        .get(0);
    if imported {
        let rows = tx.query(&(selected+"SELECT v.currency,v.known_micros FROM offline_import_legacy_value v JOIN value_requests r USING(workspace,control_epoch,request_id) WHERE r.traffic_kind='normal'"),
            &[&reader.workspace().as_str(), &scope.epochs, &from, &q.to_ms, &watermark, &q.session_id, &q.plan_id, &runs]).await.map_err(storage)?;
        for row in rows {
            reader.check(now, false, false)?;
            let known = row
                .get::<_, Option<i64>>(1)
                .map(u64::try_from)
                .transpose()
                .map_err(storage)?;
            if known.is_some() {
                aggregate.legacy_valued();
            }
            aggregate.add_legacy_amount(row.get(0), known)?;
        }
    }
    let archive = if scoped {
        false
    } else {
        archived::totals(tx, reader, scope, watermark, q, now, &mut aggregate).await?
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
        let bound = self.read_workspace.clone();
        self.bridge
            .run(read_deadline(&reader), move |pool| async move {
                let mut db = pool.get().await.map_err(storage)?;
                let tx = db
                    .build_transaction()
                    .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
                    .read_only(true)
                    .start()
                    .await
                    .map_err(storage)?;
                let scope = ListScope::capture(&*tx, bound.as_ref(), &reader, &epoch).await?;
                let watermark = scope.watermark(&*tx).await?;
                let summary = totals(&tx, &reader, &scope, watermark, &q, now).await?;
                let mut days = Vec::new();
                if group == ValueGroupByV1::Day {
                    let mut from = q.from_ms;
                    while from < q.to_ms {
                        let to = (from / DAY + 1).saturating_mul(DAY).min(q.to_ms);
                        days.push(
                            totals(
                                &tx,
                                &reader,
                                &scope,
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
                scope.check(&**db).await?;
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
