//! Authenticated legacy contribution mapping; the source daily total is a
//! reconciliation witness, never a license to invent missing session detail.
use super::rows::{Row, integer, text};
use super::*;
use crate::observation_query::legacy_rollup::{Accumulator, Key, Values};
use serde_json::{Value, json};
use std::collections::BTreeMap;
const UNIT: &str = "projection:legacy-rollups";
type Buckets = BTreeMap<(String, Key), Values>;
fn key(row: &Row) -> Result<Key, ImportError> {
    let day = integer(row, "day_number")?;
    day.checked_mul(86_400_000)
        .and_then(|v| v.checked_add(86_400_000))
        .ok_or(ImportError::Mapping)?;
    Ok(Key {
        plan: text(row, "agent_plan_id")?.into(),
        day,
        currency: text(row, "currency")?.into(),
        billing_unit: text(row, "billing_unit")?.into(),
    })
}
fn optional(row: &Row, name: &str) -> Result<Option<i64>, ImportError> {
    match row.get(name) {
        Some(Value::Null) => Ok(None),
        Some(value) => value.as_i64().map(Some).ok_or(ImportError::Mapping),
        None => Err(ImportError::Mapping),
    }
}
fn values(row: &Row) -> Result<Values, ImportError> {
    let mut tokens = [0; 5];
    for (to, name) in tokens.iter_mut().zip([
        "input_tokens",
        "output_tokens",
        "cache_read_tokens",
        "cache_write_tokens",
        "reasoning_tokens",
    ]) {
        *to = integer(row, name)?;
    }
    let mut amounts = [None; 6];
    for (to, name) in amounts.iter_mut().zip([
        "baseline_api_equivalent_cost_micros",
        "chosen_api_equivalent_cost_micros",
        "actual_incremental_cost_micros",
        "routing_savings_micros",
        "entitlement_savings_micros",
        "estimated_total_savings_micros",
    ]) {
        *to = optional(row, name)?;
    }
    let value = Values {
        tokens,
        amounts,
        price_versions: serde_json::from_str(text(row, "price_version_refs_json")?)
            .map_err(|_| ImportError::Mapping)?,
        price_overrides: serde_json::from_str(text(row, "price_override_revision_refs_json")?)
            .map_err(|_| ImportError::Mapping)?,
        facts: serde_json::from_value(Value::String(text(row, "facts_completeness")?.into()))
            .map_err(|_| ImportError::Mapping)?,
    };
    value.validate().map_err(|_| ImportError::Mapping)?;
    Ok(value)
}
fn body(value: &Values) -> Result<String, ImportError> {
    serde_json::to_string(value).map_err(|_| ImportError::Mapping)
}
impl OfflineImportTarget {
    fn legacy_buckets(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
    ) -> Result<Option<Buckets>, ImportError> {
        let mut sums: BTreeMap<(String, Key), Accumulator> = BTreeMap::new();
        self.table(
            tx,
            m,
            DatabaseRole::Observation,
            "session_value_rollup_contributions",
            |row| {
                hiroute_domain::SessionId::parse(text(&row, "session_id")?)
                    .map_err(|_| ImportError::Mapping)?;
                let identity = (text(&row, "workspace_id")?.into(), key(&row)?);
                let value = values(&row)?;
                if let Some(sum) = sums.get_mut(&identity) {
                    sum.add(&value).map_err(|_| ImportError::Mapping)?;
                } else {
                    sums.insert(
                        identity,
                        Accumulator::new(&value).map_err(|_| ImportError::Mapping)?,
                    );
                }
                Ok(())
            },
        )?;
        let computed = sums
            .into_iter()
            .map(|(k, v)| v.finish().map(|v| (k, v)).map_err(|_| ImportError::Mapping))
            .collect::<Result<Buckets, _>>()?;
        let mut expected = Buckets::new();
        self.table(
            tx,
            m,
            DatabaseRole::Observation,
            "daily_value_rollups",
            |row| {
                if expected
                    .insert(
                        (text(&row, "workspace_id")?.into(), key(&row)?),
                        values(&row)?,
                    )
                    .is_some()
                {
                    return Err(ImportError::Mapping);
                }
                Ok(())
            },
        )?;
        Ok((computed == expected).then_some(computed))
    }
    /// Called after control mapping, before body sealing. A complete source can
    /// also finish this owned projection on an older mapped-but-not-ready target.
    pub fn map_legacy_rollups(
        &self,
        source: &OfflineImportSource,
    ) -> Result<ImportStatus, ImportError> {
        self.begin(source.manifest())?;
        let m = source.manifest();
        if self.status()?.ok_or(ImportError::Identity)?.state != "mapped" {
            return Err(ImportError::Reconciliation);
        }
        let mut db = self.runtime.block_on(self.pool.get())?;
        let tx = self.runtime.block_on(db.transaction())?;
        self.runtime
            .block_on(tx.batch_execute("SET LOCAL synchronous_commit=on"))?;
        let Some(buckets) = self.legacy_buckets(&tx, m)? else {
            return self.status()?.ok_or(ImportError::Identity);
        };
        let exists = self
            .runtime
            .block_on(tx.query_opt(
                &format!(
                    "SELECT 1 FROM {}.offline_import_mapping WHERE source_id=$1 AND unit=$2",
                    self.quoted_schema()
                ),
                &[&m.source_id, &UNIT],
            ))?
            .is_some();
        if exists {
            if !self.reconcile_legacy_rollups(&tx, m)? {
                return Err(ImportError::Reconciliation);
            }
            return self.status()?.ok_or(ImportError::Identity);
        }
        for name in [
            "observation_query_archive",
            "offline_import_legacy_value",
            "observation_query_legacy_rollup_contribution",
            "observation_query_legacy_rollup_bucket",
        ] {
            self.legacy_projection_witness(&tx, m, name, false)?;
        }
        let occupied:bool=self.runtime.block_on(tx.query_one("SELECT EXISTS(SELECT 1 FROM observation_query_legacy_rollup_contribution) OR EXISTS(SELECT 1 FROM observation_query_legacy_rollup_bucket)",&[]))?.get(0);
        if occupied {
            return Err(ImportError::TargetOccupied);
        }
        self.table(&tx,m,DatabaseRole::Observation,"session_value_rollup_contributions",|row|{let ws=text(&row,"workspace_id")?;let epoch=self.epoch(&tx,ws)?;let key=key(&row)?;let value=body(&values(&row)?)?;self.runtime.block_on(tx.execute("INSERT INTO observation_query_legacy_rollup_contribution(workspace,control_epoch,session_id,plan_id,day,currency,billing_unit,body) VALUES($1,$2,$3,$4,$5,$6,$7,$8)",&[&ws,&epoch,&text(&row,"session_id")?,&key.plan,&key.day,&key.currency,&key.billing_unit,&value]))?;Ok(())})?;
        for ((ws, key), expected) in &buckets {
            let epoch = self.epoch(&tx, ws)?;
            self.runtime
                .block_on(crate::observation_query::legacy_rollup::recompute(
                    &tx, ws, &epoch, key,
                ))
                .map_err(|_| ImportError::Mapping)?;
            let actual:String=self.runtime.block_on(tx.query_one("SELECT body FROM observation_query_legacy_rollup_bucket WHERE workspace=$1 AND control_epoch=$2 AND plan_id=$3 AND day=$4 AND currency=$5 AND billing_unit=$6",&[&ws,&epoch,&key.plan,&key.day,&key.currency,&key.billing_unit]))?.get(0);
            if serde_json::from_str::<Values>(&actual).map_err(|_| ImportError::Mapping)?
                != *expected
            {
                return Err(ImportError::Reconciliation);
            }
        }
        self.map_legacy_ledger_metadata(&tx, m)?;
        self.remove_anonymous_legacy(&tx, m, &buckets)?;
        self.runtime.block_on(tx.execute(&format!("INSERT INTO {}.offline_import_mapping(source_id,unit,target_table,mapped_count) VALUES($1,$2,'observation_query_legacy_rollup_bucket',$3)",self.quoted_schema()),&[&m.source_id,&UNIT,&i64::try_from(buckets.len()).map_err(|_|ImportError::Mapping)?]))?;
        if !self.reconcile_legacy_rollups(&tx, m)? {
            return Err(ImportError::Reconciliation);
        }
        for name in [
            "observation_query_archive",
            "offline_import_legacy_value",
            "observation_query_legacy_rollup_contribution",
            "observation_query_legacy_rollup_bucket",
        ] {
            self.legacy_projection_witness(&tx, m, name, true)?;
        }
        self.runtime.block_on(tx.commit())?;
        self.status()?.ok_or(ImportError::Identity)
    }
    fn legacy_projection_witness(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
        table: &str,
        refresh: bool,
    ) -> Result<(), ImportError> {
        let unit = format!("projection:table:{table}");
        let Some(row)=self.runtime.block_on(tx.query_opt(&format!("SELECT projection_columns,projection_digest,mapped_count FROM {}.offline_import_mapping WHERE source_id=$1 AND unit=$2",self.quoted_schema()),&[&m.source_id,&unit]))?else{return Ok(())};
        let columns: Vec<String> = serde_json::from_str(&row.get::<_, String>(0))
            .map_err(|_| ImportError::Reconciliation)?;
        let refs = columns.iter().map(String::as_str).collect::<Vec<_>>();
        let digest = self.projection_digest(tx, table, &refs)?;
        let count: i64 = self
            .runtime
            .block_on(tx.query_one(
                &format!("SELECT count(*) FROM {}.\"{table}\"", self.quoted_schema()),
                &[],
            ))?
            .get(0);
        if refresh {
            self.runtime.block_on(tx.execute(&format!("UPDATE {}.offline_import_mapping SET projection_digest=$3,mapped_count=$4 WHERE source_id=$1 AND unit=$2",self.quoted_schema()),&[&m.source_id,&unit,&digest,&count]))?;
        } else if row.get::<_, Option<String>>(1).as_deref() != Some(digest.as_str())
            || row.get::<_, i64>(2) != count
        {
            return Err(ImportError::Reconciliation);
        }
        Ok(())
    }
    fn map_legacy_ledger_metadata(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
    ) -> Result<(), ImportError> {
        self.table(tx,m,DatabaseRole::Observation,"value_ledger_entries",|mut row|{let ws=text(&row,"workspace_id")?.to_owned();let epoch=self.epoch(tx,&ws)?;let request=text(&row,"request_id")?.to_owned();let Some(saved)=self.runtime.block_on(tx.query_opt("SELECT currency,known_micros,body FROM offline_import_legacy_value WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",&[&ws,&epoch,&request]))?else{return Ok(())};
   let current=ledger_values(&mut row)?;if saved.get::<_,String>(0)!=text(&row,"currency")?||saved.get::<_,Option<i64>>(1)!=current.amounts[1]{return Err(ImportError::Reconciliation)}let encoded=body(&current)?;if saved.get::<_,Option<String>>(2).is_some_and(|body|body!=encoded){return Err(ImportError::Reconciliation)}
   self.runtime.block_on(tx.execute("UPDATE offline_import_legacy_value SET plan_id=$4,day=$5,billing_unit=$6,body=$7 WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",&[&ws,&epoch,&request,&text(&row,"agent_plan_id")?,&integer(&row,"frozen_at_ms")?.div_euclid(86_400_000),&text(&row,"billing_unit")?,&encoded]))?;Ok(())})?;
        Ok(())
    }
    fn remove_anonymous_legacy(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
        buckets: &Buckets,
    ) -> Result<(), ImportError> {
        let mut expected: BTreeMap<(String, i64, String, String), Value> = BTreeMap::new();
        for ((ws, key), value) in buckets {
            let sum = expected
                .entry((ws.clone(), key.day, key.plan.clone(), key.currency.clone()))
                .or_insert_with(|| json!({"known":null,"missing":0,"overflow":false}));
            if let Some(known) = value.amounts[1] {
                if sum["overflow"] != true {
                    let old = sum["known"].as_u64().unwrap_or(0);
                    if let Some(total) =
                        old.checked_add(u64::try_from(known).map_err(|_| ImportError::Mapping)?)
                    {
                        sum["known"] = Value::from(total);
                    } else {
                        sum["known"] = Value::Null;
                        sum["overflow"] = Value::Bool(true);
                    }
                }
            } else {
                sum["missing"] = Value::from(
                    sum["missing"]
                        .as_u64()
                        .ok_or(ImportError::Mapping)?
                        .checked_add(1)
                        .ok_or(ImportError::Mapping)?,
                );
            }
        }
        let rows=self.runtime.block_on(tx.query("SELECT id,workspace,day,plan_id,aggregate FROM observation_query_archive WHERE session_id='' ORDER BY id",&[]))?;
        for row in rows {
            let mut aggregate: Value =
                serde_json::from_str(&row.get::<_, String>(4)).map_err(|_| ImportError::Mapping)?;
            let amounts = aggregate["amounts"]
                .as_object_mut()
                .ok_or(ImportError::Mapping)?;
            let mut changed = false;
            for (currency, kinds) in amounts {
                if let Some(legacy) = kinds
                    .as_object_mut()
                    .ok_or(ImportError::Mapping)?
                    .remove("legacy_estimate")
                {
                    let identity = (
                        row.get::<_, String>(1),
                        row.get::<_, i64>(2),
                        row.get::<_, Option<String>>(3)
                            .ok_or(ImportError::Reconciliation)?,
                        currency.clone(),
                    );
                    if expected.remove(&identity) != Some(legacy) {
                        return Err(ImportError::Reconciliation);
                    }
                    changed = true;
                }
            }
            if changed {
                self.runtime.block_on(tx.execute(
                    "UPDATE observation_query_archive SET aggregate=$2 WHERE id=$1",
                    &[&row.get::<_, i64>(0), &aggregate.to_string()],
                ))?;
            }
        }
        if !expected.is_empty() {
            return Err(ImportError::Reconciliation);
        }
        let _ = m;
        Ok(())
    }
    pub(super) fn reconcile_legacy_rollups(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
    ) -> Result<bool, ImportError> {
        let Some(buckets) = self.legacy_buckets(tx, m)? else {
            return Ok(false);
        };
        let source_count = m
            .databases
            .iter()
            .find(|db| db.role == DatabaseRole::Observation)
            .and_then(|db| {
                db.tables
                    .iter()
                    .find(|table| table.name == "session_value_rollup_contributions")
            })
            .map_or(0, |table| table.row_count);
        let actual: i64 = self
            .runtime
            .block_on(tx.query_one(
                "SELECT count(*) FROM observation_query_legacy_rollup_contribution",
                &[],
            ))?
            .get(0);
        if u64::try_from(actual).ok() != Some(source_count) {
            return Ok(false);
        }
        let mut valid = true;
        self.table(tx,m,DatabaseRole::Observation,"session_value_rollup_contributions",|row|{let ws=text(&row,"workspace_id")?;let epoch=self.epoch(tx,ws)?;let key=key(&row)?;let saved=self.runtime.block_on(tx.query_opt("SELECT body FROM observation_query_legacy_rollup_contribution WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3 AND plan_id=$4 AND day=$5 AND currency=$6 AND billing_unit=$7",&[&ws,&epoch,&text(&row,"session_id")?,&key.plan,&key.day,&key.currency,&key.billing_unit]))?;valid&=saved.map(|row|serde_json::from_str::<Values>(&row.get::<_,String>(0))).transpose().map_err(|_|ImportError::Reconciliation)?==Some(values(&row)?);Ok(())})?;
        let actual: i64 = self
            .runtime
            .block_on(tx.query_one(
                "SELECT count(*) FROM observation_query_legacy_rollup_bucket",
                &[],
            ))?
            .get(0);
        if usize::try_from(actual).ok() != Some(buckets.len()) {
            return Ok(false);
        }
        for ((ws, key), expected) in &buckets {
            let epoch = self.epoch(tx, ws)?;
            let saved=self.runtime.block_on(tx.query_opt("SELECT body FROM observation_query_legacy_rollup_bucket WHERE workspace=$1 AND control_epoch=$2 AND plan_id=$3 AND day=$4 AND currency=$5 AND billing_unit=$6",&[&ws,&epoch,&key.plan,&key.day,&key.currency,&key.billing_unit]))?;
            valid &= saved
                .map(|row| serde_json::from_str::<Values>(&row.get::<_, String>(0)))
                .transpose()
                .map_err(|_| ImportError::Reconciliation)?
                .as_ref()
                == Some(expected);
        }
        let mut live_count = 0_i64;
        self.table(tx,m,DatabaseRole::Observation,"value_ledger_entries",|mut row|{let ws=text(&row,"workspace_id")?.to_owned();let epoch=self.epoch(tx,&ws)?;let request=text(&row,"request_id")?.to_owned();let Some(saved)=self.runtime.block_on(tx.query_opt("SELECT v.currency,v.known_micros,v.plan_id,v.day,v.billing_unit,v.body,r.session_id FROM offline_import_legacy_value v JOIN observation_query_request r USING(workspace,control_epoch,request_id) WHERE v.workspace=$1 AND v.control_epoch=$2 AND v.request_id=$3",&[&ws,&epoch,&request]))?else{return Ok(())};live_count=live_count.checked_add(1).ok_or(ImportError::Reconciliation)?;
   let mut priced=false;self.table(tx,m,DatabaseRole::Observation,"valuation_attempt_inputs_v2",|input|{if text(&input,"workspace_id")?==ws&&text(&input,"request_id")?==request&&input.get("pricing_json").is_some_and(|v|!v.is_null()){priced=true}Ok(())})?;
   let value=ledger_values(&mut row)?;let stored=saved.get::<_,Option<String>>(5).map(|body|serde_json::from_str::<Values>(&body)).transpose().map_err(|_|ImportError::Reconciliation)?;
   valid&=!priced&&saved.get::<_,String>(0)==text(&row,"currency")?&&saved.get::<_,Option<i64>>(1)==value.amounts[1]&&saved.get::<_,Option<String>>(2).as_deref()==Some(text(&row,"agent_plan_id")?)&&saved.get::<_,Option<i64>>(3)==Some(integer(&row,"frozen_at_ms")?.div_euclid(86_400_000))&&saved.get::<_,Option<String>>(4).as_deref()==Some(text(&row,"billing_unit")?)&&saved.get::<_,String>(6)==text(&row,"session_id")?&&stored==Some(value);Ok(())})?;
        let actual: i64 = self
            .runtime
            .block_on(tx.query_one("SELECT count(*) FROM offline_import_legacy_value", &[]))?
            .get(0);
        valid &= actual == live_count;
        let duplicate:bool=self.runtime.block_on(tx.query_one("SELECT EXISTS(SELECT 1 FROM observation_query_archive a CROSS JOIN LATERAL jsonb_each(a.aggregate::jsonb->'amounts') amount WHERE a.session_id='' AND amount.value ? 'legacy_estimate')",&[]))?.get(0);
        valid &= !duplicate;
        let marker=self.runtime.block_on(tx.query_opt(&format!("SELECT target_table,mapped_count FROM {}.offline_import_mapping WHERE source_id=$1 AND unit=$2",self.quoted_schema()),&[&m.source_id,&UNIT]))?;
        if let Some(marker) = marker {
            valid &= marker.get::<_, String>(0) == "observation_query_legacy_rollup_bucket"
                && usize::try_from(marker.get::<_, i64>(1)).ok() == Some(buckets.len());
        } else {
            valid &= source_count == 0 && buckets.is_empty() && live_count == 0;
        }
        Ok(valid)
    }
}
fn ledger_values(row: &mut Row) -> Result<Values, ImportError> {
    row.insert(
        "price_version_refs_json".into(),
        Value::String(
            serde_json::to_string(&vec![text(row, "price_version")?])
                .map_err(|_| ImportError::Mapping)?,
        ),
    );
    let overrides = match row.get("price_override_revision") {
        Some(Value::Null) => Vec::new(),
        Some(Value::String(value)) => vec![value.clone()],
        _ => return Err(ImportError::Mapping),
    };
    row.insert(
        "price_override_revision_refs_json".into(),
        Value::String(serde_json::to_string(&overrides).map_err(|_| ImportError::Mapping)?),
    );
    values(row)
}
