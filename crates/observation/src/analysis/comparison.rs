//! SQL reader for the shared source-matched per-attempt comparison accumulator.
pub(super) use super::comparison_projected::Comparison;
use super::{
    comparison_projected::{ApiComparisonAccumulator, ApiComparisonInputV1},
    projection::PricingIdentity,
};
use crate::{query_v2::ObservationV2Error as Error, valuation::RawUsage};
use hiroute_domain::*;
use rusqlite::{Connection, OptionalExtension, ToSql};
use std::collections::HashMap;

#[allow(clippy::too_many_arguments)]
pub(super) fn evaluate(
    db: &Connection,
    selected: &str,
    args: &[(&str, &dyn ToSql)],
    prices: &[ApiEquivalentPriceV1],
    reference: Option<&ApiEquivalentPriceV1>,
    currency: &str,
    reader: &ObservationReaderContext,
    now: i64,
) -> Result<Comparison, Error> {
    let mut identities = HashMap::<String, Option<PricingIdentity>>::new();
    let mut identity_stmt =
        db.prepare("SELECT body FROM observation_analysis_pricing_v1 WHERE key=?1")?;
    let sql = format!(
        "{selected} SELECT a.request_id,a.anchor_id,a.terminal,a.partial,a.accepted_ordinal,a.traffic,i.ordinal,i.pricing_key,i.input_tokens,i.output_tokens,i.cache_read,i.cache_write,i.reasoning FROM selected a LEFT JOIN observation_analysis_attempts_v1 i ON i.workspace_id=a.workspace_id AND i.request_id=a.request_id AND i.revision=a.revision"
    );
    let mut stmt = db.prepare(&sql)?;
    let mut rows = stmt.query(args)?;
    let mut result = ApiComparisonAccumulator::new(prices, reference, currency);
    let mut count = 0u64;
    while let Some(row) = rows.next()? {
        count += 1;
        if count.is_multiple_of(512) {
            reader.check(now, false, false)?;
        }
        let key: Option<String> = row.get(7)?;
        if let Some(key) = &key
            && !identities.contains_key(key)
        {
            let body: Option<String> = identity_stmt.query_row([key], |r| r.get(0)).optional()?;
            identities.insert(
                key.clone(),
                body.and_then(|b| serde_json::from_str(&b).ok()),
            );
        }
        let number = |column| -> rusqlite::Result<Option<u64>> {
            Ok(row
                .get::<_, Option<String>>(column)?
                .and_then(|s| s.parse().ok()))
        };
        result.add(ApiComparisonInputV1 {
            request_id: row.get(0)?,
            anchor_id: row.get(1)?,
            terminal: row.get(2)?,
            partial: row.get(3)?,
            accepted_ordinal: row.get(4)?,
            traffic: row.get(5)?,
            ordinal: row.get(6)?,
            pricing: key
                .as_ref()
                .and_then(|k| identities.get(k))
                .and_then(Clone::clone),
            usage: RawUsage {
                input: number(8)?,
                output: number(9)?,
                read: number(10)?,
                write: number(11)?,
                reasoning: number(12)?,
            },
        })?;
    }
    Ok(result.into_data())
}
