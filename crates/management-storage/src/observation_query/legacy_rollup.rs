//! Mutable legacy buckets retain exact source ownership, without invented detail.
use super::{decode, encode, storage};
use hiroute_domain::{FactsCompleteness, ObservationQueryError as Error};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use tokio_postgres::Transaction;
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub(crate) struct Key {
    pub plan: String,
    pub day: i64,
    pub currency: String,
    pub billing_unit: String,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Values {
    pub tokens: [i64; 5],
    pub amounts: [Option<i64>; 6],
    pub price_versions: BTreeSet<String>,
    pub price_overrides: BTreeSet<String>,
    pub facts: FactsCompleteness,
}
impl Values {
    pub(crate) fn validate(&self) -> Result<(), Error> {
        if self.tokens.iter().any(|v| *v < 0) || self.amounts[..3].iter().flatten().any(|v| *v < 0)
        {
            return Err(Error::Corrupt);
        }
        Ok(())
    }
}
/// Wide intermediate sums preserve signed savings regardless of row order.
pub(crate) struct Accumulator {
    tokens: [i128; 5],
    amounts: [Option<i128>; 6],
    versions: BTreeSet<String>,
    overrides: BTreeSet<String>,
    facts: FactsCompleteness,
}
impl Accumulator {
    pub(crate) fn new(value: &Values) -> Result<Self, Error> {
        value.validate()?;
        Ok(Self {
            tokens: value.tokens.map(i128::from),
            amounts: value.amounts.map(|v| v.map(i128::from)),
            versions: value.price_versions.clone(),
            overrides: value.price_overrides.clone(),
            facts: value.facts,
        })
    }
    pub(crate) fn add(&mut self, value: &Values) -> Result<(), Error> {
        value.validate()?;
        for (a, b) in self.tokens.iter_mut().zip(value.tokens) {
            *a = a.checked_add(i128::from(b)).ok_or(Error::Corrupt)?;
        }
        for (a, b) in self.amounts.iter_mut().zip(value.amounts) {
            *a = match (*a, b) {
                (Some(a), Some(b)) => Some(a.checked_add(i128::from(b)).ok_or(Error::Corrupt)?),
                _ => None,
            };
        }
        self.versions.extend(value.price_versions.iter().cloned());
        self.overrides.extend(value.price_overrides.iter().cloned());
        self.facts = match (self.facts, value.facts) {
            (FactsCompleteness::Unknown, _) | (_, FactsCompleteness::Unknown) => {
                FactsCompleteness::Unknown
            }
            (FactsCompleteness::Partial, _) | (_, FactsCompleteness::Partial) => {
                FactsCompleteness::Partial
            }
            _ => FactsCompleteness::Complete,
        };
        Ok(())
    }
    pub(crate) fn finish(self) -> Result<Values, Error> {
        let mut tokens = [0; 5];
        for (a, b) in tokens.iter_mut().zip(self.tokens) {
            *a = i64::try_from(b).map_err(storage)?;
        }
        let mut amounts = [None; 6];
        for (a, b) in amounts.iter_mut().zip(self.amounts) {
            *a = b.map(i64::try_from).transpose().map_err(storage)?;
        }
        Ok(Values {
            tokens,
            amounts,
            price_versions: self.versions,
            price_overrides: self.overrides,
            facts: self.facts,
        })
    }
}
async fn installed(tx: &Transaction<'_>) -> Result<bool, Error> {
    tx.query_one(
        "SELECT to_regclass('observation_query_legacy_rollup_contribution') IS NOT NULL",
        &[],
    )
    .await
    .map_err(storage)?
    .try_get(0)
    .map_err(storage)
}
pub(crate) async fn recompute(
    tx: &Transaction<'_>,
    ws: &str,
    epoch: &str,
    key: &Key,
) -> Result<(), Error> {
    let rows=tx.query("SELECT body FROM observation_query_legacy_rollup_contribution WHERE workspace=$1 AND control_epoch=$2 AND plan_id=$3 AND day=$4 AND currency=$5 AND billing_unit=$6 ORDER BY session_id",&[&ws,&epoch,&key.plan,&key.day,&key.currency,&key.billing_unit]).await.map_err(storage)?;
    let mut total: Option<Accumulator> = None;
    for row in rows {
        let value: Values = decode(&row.try_get::<_, String>(0).map_err(storage)?)?;
        value.validate()?;
        if let Some(total) = &mut total {
            total.add(&value)?;
        } else {
            total = Some(Accumulator::new(&value)?);
        }
    }
    if let Some(total) = total {
        let total = total.finish()?;
        tx.execute("INSERT INTO observation_query_legacy_rollup_bucket(workspace,control_epoch,plan_id,day,currency,billing_unit,body) VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT(workspace,control_epoch,plan_id,day,currency,billing_unit) DO UPDATE SET body=excluded.body",&[&ws,&epoch,&key.plan,&key.day,&key.currency,&key.billing_unit,&encode(&total)?]).await.map_err(storage)?;
    } else {
        tx.execute("DELETE FROM observation_query_legacy_rollup_bucket WHERE workspace=$1 AND control_epoch=$2 AND plan_id=$3 AND day=$4 AND currency=$5 AND billing_unit=$6",&[&ws,&epoch,&key.plan,&key.day,&key.currency,&key.billing_unit]).await.map_err(storage)?;
    }
    Ok(())
}
pub(super) async fn erase_session(
    tx: &Transaction<'_>,
    ws: &str,
    epoch: &str,
    session: &str,
) -> Result<(), Error> {
    if !installed(tx).await? {
        return Ok(());
    }
    let keys=tx.query("SELECT plan_id,day,currency,billing_unit FROM observation_query_legacy_rollup_contribution WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3",&[&ws,&epoch,&session]).await.map_err(storage)?;
    tx.execute("DELETE FROM observation_query_legacy_rollup_contribution WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3",&[&ws,&epoch,&session]).await.map_err(storage)?;
    for row in keys {
        recompute(
            tx,
            ws,
            epoch,
            &Key {
                plan: row.get(0),
                day: row.get(1),
                currency: row.get(2),
                billing_unit: row.get(3),
            },
        )
        .await?;
    }
    Ok(())
}
pub(super) async fn count_session(
    tx: &Transaction<'_>,
    ws: &str,
    epoch: &str,
    session: &str,
) -> Result<i64, Error> {
    if !installed(tx).await? {
        return Ok(0);
    }
    tx.query_one("SELECT count(*) FROM observation_query_legacy_rollup_contribution WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3",&[&ws,&epoch,&session]).await.map_err(storage)?.try_get(0).map_err(storage)
}
/// The caller erases the request in this same transaction. Natural retention
/// uses the existing authority-derived opaque identity, not a reverse session map.
pub(super) async fn archive(
    tx: &Transaction<'_>,
    ws: &str,
    epoch: &str,
    rows: &[tokio_postgres::Row],
    anonymous: Option<&hiroute_observation::DigestAuthority>,
) -> Result<BTreeSet<String>, Error> {
    if !installed(tx).await? {
        return Ok(BTreeSet::new());
    }
    let mut groups: BTreeMap<(String, Key), Accumulator> = BTreeMap::new();
    let mut known = BTreeSet::new();
    for row in rows {
        let request: String = row.try_get(0).map_err(storage)?;
        let Some(value)=tx.query_opt("SELECT plan_id,day,currency,billing_unit,body FROM offline_import_legacy_value WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",&[&ws,&epoch,&request]).await.map_err(storage)?else{continue};
        let body: String = value
            .try_get::<_, Option<String>>(4)
            .map_err(storage)?
            .ok_or(Error::Corrupt)?;
        let body: Values = decode(&body)?;
        body.validate()?;
        if body.amounts[1].is_some() {
            known.insert(request.clone());
        }
        let session = match anonymous {
            Some(authority) => format!(
                "archive-{}",
                authority.content_blob_digest(
                    "retention-archive/v2",
                    format!("{ws}\0{request}").as_bytes()
                )
            ),
            None => row.try_get(1).map_err(storage)?,
        };
        let key = Key {
            plan: value.try_get(0).map_err(storage)?,
            day: value.try_get(1).map_err(storage)?,
            currency: value.try_get(2).map_err(storage)?,
            billing_unit: value.try_get(3).map_err(storage)?,
        };
        if let Some(previous) = groups.get_mut(&(session.clone(), key.clone())) {
            previous.add(&body)?;
        } else {
            groups.insert((session, key), Accumulator::new(&body)?);
        }
    }
    let mut changed = BTreeSet::new();
    for ((session, key), body) in groups {
        let body = body.finish()?;
        tx.execute("INSERT INTO observation_query_legacy_rollup_contribution(workspace,control_epoch,session_id,plan_id,day,currency,billing_unit,body) VALUES($1,$2,$3,$4,$5,$6,$7,$8) ON CONFLICT(workspace,control_epoch,session_id,plan_id,day,currency,billing_unit) DO UPDATE SET body=excluded.body",&[&ws,&epoch,&session,&key.plan,&key.day,&key.currency,&key.billing_unit,&encode(&body)?]).await.map_err(storage)?;
        changed.insert(key);
    }
    for key in changed {
        recompute(tx, ws, epoch, &key).await?;
    }
    Ok(known)
}
pub(super) async fn totals(
    tx: &Transaction<'_>,
    ws: &str,
    epoch: &str,
    q: &hiroute_domain::ObservationValueQueryV2,
    aggregate: &mut super::value::ValueAggregate,
) -> Result<bool, Error> {
    if !installed(tx).await? {
        return Ok(false);
    }
    let rows=tx.query("SELECT day,currency,body FROM observation_query_legacy_rollup_bucket WHERE workspace=$1 AND control_epoch=$2 AND ($3::text IS NULL OR plan_id=$3) AND ($4::text IS NULL OR currency=$4) AND day >= $5 AND day <= $6",&[&ws,&epoch,&q.plan_id,&q.currency,&q.from_ms.div_euclid(86_400_000),&q.to_ms.saturating_sub(1).div_euclid(86_400_000)]).await.map_err(storage)?;
    let mut boundary = false;
    for row in rows {
        let day: i64 = row.try_get(0).map_err(storage)?;
        let start = day.checked_mul(86_400_000).ok_or(Error::Corrupt)?;
        let end = start.checked_add(86_400_000).ok_or(Error::Corrupt)?;
        if start < q.from_ms || end > q.to_ms {
            boundary = true;
            continue;
        }
        let body: Values = decode(&row.try_get::<_, String>(2).map_err(storage)?)?;
        body.validate()?;
        aggregate.add_legacy_amount(
            row.try_get::<_, String>(1).map_err(storage)?,
            body.amounts[1]
                .map(u64::try_from)
                .transpose()
                .map_err(storage)?,
        )?;
    }
    Ok(boundary)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn contribution(chosen: Option<i64>, saving: i64, price: &str) -> Values {
        Values {
            tokens: [1, 2, 0, 0, 0],
            amounts: [
                Some(20),
                chosen,
                Some(3),
                Some(saving),
                Some(0),
                Some(saving),
            ],
            price_versions: BTreeSet::from([price.into()]),
            price_overrides: BTreeSet::new(),
            facts: FactsCompleteness::Complete,
        }
    }
    #[test]
    fn an_unknown_session_keeps_the_bucket_unknown_until_removed() {
        let known = contribution(Some(12), 8, "known-price");
        let mut unknown = contribution(None, 0, "unknown-price");
        unknown.facts = FactsCompleteness::Partial;
        let mut combined = Accumulator::new(&known).unwrap();
        combined.add(&unknown).unwrap();
        let combined = combined.finish().unwrap();
        assert_eq!(combined.amounts[1], None);
        assert_eq!(combined.tokens, [2, 4, 0, 0, 0]);
        assert_eq!(combined.facts, FactsCompleteness::Partial);
        assert_eq!(combined.price_versions.len(), 2);
        let remaining = Accumulator::new(&known).unwrap().finish().unwrap();
        assert_eq!(remaining, known);
    }
    #[test]
    fn signed_savings_do_not_depend_on_contribution_scan_order() {
        let mut sum = Accumulator::new(&contribution(Some(0), i64::MAX, "a")).unwrap();
        sum.add(&contribution(Some(0), i64::MAX, "b")).unwrap();
        sum.add(&contribution(Some(0), -i64::MAX, "c")).unwrap();
        assert_eq!(sum.finish().unwrap().amounts[3], Some(i64::MAX));
    }
    #[test]
    fn unrepresentable_legacy_cost_never_becomes_zero_or_a_wrapped_value() {
        let value = contribution(Some(i64::MAX), 0, "a");
        let mut sum = Accumulator::new(&value).unwrap();
        sum.add(&value).unwrap();
        assert!(sum.finish().is_err());
        assert!(contribution(Some(-1), 0, "a").validate().is_err());
    }
}
