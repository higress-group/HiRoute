//! SQL source reads for the shared retained-analysis cost reducer.
use super::{
    cost_projected::{
        ProjectedAnalysisCostReport, ProjectedAnalysisCostSelection, ProjectedRecordedCostRow,
        evaluate_projected_analysis_costs, kind_name,
    },
    scope::Scope,
    selection,
};
use crate::query_v2::ObservationV2Error as Error;
use hiroute_domain::*;
use rusqlite::Connection;
pub(super) fn evaluate(
    db: &Connection,
    s: &Scope,
    q: &ObservationAnalysisQueryV1,
    prices: Option<&AnalysisPricesV1>,
    reader: &ObservationReaderContext,
    now: i64,
) -> Result<ProjectedAnalysisCostReport, Error> {
    let recorded = if s.basis.unwrap_or_default() == AnalysisCostBasisV1::Recorded {
        Some(recorded_rows(db, s, q, reader, now)?)
    } else {
        None
    };
    let selection = ProjectedAnalysisCostSelection {
        basis: s.basis,
        currency: s.currency.clone(),
        valuation_kind: s.valuation_kind,
        reference: s.reference.clone(),
        range: s.range.clone(),
    };
    evaluate_projected_analysis_costs(&selection, q, prices, recorded, |currency, reference| {
        let prices = prices.ok_or(ObservationQueryError::Unavailable)?;
        super::comparison::evaluate(
            db,
            selection::CTE,
            &selection::params(s, q),
            &prices.prices,
            reference,
            currency,
            reader,
            now,
        )
        .map_err(Error::into_domain)
    })
    .map_err(Error::from)
}

/// Resolve kinds and amounts in the same pass through the scoped source join.
/// Choice discovery must not spend the read budget evaluating that join twice.
fn recorded_rows(
    db: &Connection,
    s: &Scope,
    q: &ObservationAnalysisQueryV1,
    reader: &ObservationReaderContext,
    now: i64,
) -> Result<Vec<ProjectedRecordedCostRow>, Error> {
    let sql = format!("{} SELECT a.request_id,a.anchor_id,a.terminal,a.partial,a.recorded_pending,a.traffic,
        v.currency,v.valuation_kind,v.amount,v.coverage,
        (SELECT COUNT(*) FROM observation_analysis_attempts_v1 i WHERE i.workspace_id=a.workspace_id AND i.request_id=a.request_id AND i.revision=a.revision)
        FROM selected a LEFT JOIN observation_analysis_recorded_v1 v ON v.workspace_id=a.workspace_id AND v.request_id=a.request_id AND v.revision=a.revision
          AND (:currency IS NULL OR v.currency=:currency) AND (:kind IS NULL OR v.valuation_kind=:kind)
        ORDER BY a.request_id", selection::CTE);
    let kind = s.valuation_kind.map(kind_name);
    let mut args = selection::params(s, q);
    args.extend([
        (":currency", &s.currency as &dyn rusqlite::ToSql),
        (":kind", &kind),
    ]);
    let mut stmt = db.prepare(&sql)?;
    let mut rows = stmt.query(&args[..])?;
    let mut result = Vec::new();
    while let Some(r) = rows.next()? {
        result.push(ProjectedRecordedCostRow {
            id: r.get(0)?,
            anchor: r.get(1)?,
            terminal: r.get(2)?,
            partial: r.get(3)?,
            pending: r.get(4)?,
            traffic: r.get(5)?,
            currency: r.get(6)?,
            kind: r.get(7)?,
            amount: r.get::<_, Option<String>>(8)?.and_then(|s| s.parse().ok()),
            coverage: r.get(9)?,
            attempts: r.get(10)?,
        });
        if result.len().is_multiple_of(512) {
            reader.check(now, false, false)?;
        }
    }
    Ok(result)
}
