//! Retained day buckets keep their zero-content scope. They are never expanded
//! into made-up requests or settled again as new charges.
use super::rows::{integer, text};
use super::*;
use serde_json::{Value, json};
use std::collections::BTreeMap;
type Key = (String, i64, Option<String>);

impl OfflineImportTarget {
    pub(super) fn map_archives(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        m: &ImportManifest,
    ) -> Result<(), ImportError> {
        let mut buckets: BTreeMap<Key, Value> = BTreeMap::new();
        self.table(
            tx,
            m,
            DatabaseRole::Observation,
            "valuation_archives_v2",
            |row| {
                let kind = text(&row, "valuation_kind")?;
                if kind.starts_with("unclassified:") {
                    return Ok(());
                }
                let kind = serde_json::from_str::<String>(kind).unwrap_or(kind.into());
                let key = key(&row, "day", "plan_id")?;
                let aggregate = buckets.entry(key).or_insert_with(empty);
                let currency = text(&row, "currency")?;
                if row
                    .get("known_micros")
                    .and_then(Value::as_i64)
                    .is_some_and(|v| v < 0)
                {
                    return Err(ImportError::Mapping);
                }
                let sums = aggregate["amounts"]
                    .as_object_mut()
                    .ok_or(ImportError::Mapping)?;
                let kinds = sums.entry(currency.to_owned()).or_insert_with(|| json!({}));
                let current = kinds
                    .as_object_mut()
                    .ok_or(ImportError::Mapping)?
                    .entry(kind)
                    .or_insert_with(sum);
                add(
                    current,
                    row.get("known_micros").and_then(Value::as_u64),
                    u64::try_from(integer(&row, "partial_count")?)
                        .map_err(|_| ImportError::Mapping)?,
                    false,
                )?;
                Ok(())
            },
        )?;
        self.table(
            tx,
            m,
            DatabaseRole::Observation,
            "daily_value_rollups",
            |row| {
                let key = key(&row, "day_number", "agent_plan_id")?;
                let aggregate = buckets.entry(key).or_insert_with(empty);
                let kinds = aggregate["amounts"]
                    .as_object_mut()
                    .ok_or(ImportError::Mapping)?
                    .entry(text(&row, "currency")?.to_owned())
                    .or_insert_with(|| json!({}));
                let current = kinds
                    .as_object_mut()
                    .ok_or(ImportError::Mapping)?
                    .entry("legacy_estimate".to_owned())
                    .or_insert_with(sum);
                let known = row
                    .get("chosen_api_equivalent_cost_micros")
                    .and_then(Value::as_u64);
                add(current, known, u64::from(known.is_none()), false)?;
                Ok(())
            },
        )?;
        let mut markers = std::collections::BTreeSet::new();
        let mut cache_incomplete = std::collections::BTreeSet::new();
        self.table(
            tx,
            m,
            DatabaseRole::Observation,
            "observation_usage_archives_v2",
            |row| {
                let key = key(&row, "day", "plan_id")?;
                let name = text(&row, "metric")?;
                if name == "cache_hit_schema_v1" {
                    markers.insert(key.clone());
                }
                let aggregate = buckets.entry(key.clone()).or_insert_with(empty);
                let stored = integer(&row, "missing_count")?;
                let missing = if stored < 0 {
                    (-i128::from(stored) - 1) as u64
                } else {
                    stored as u64
                };
                // SQLite's signed INTEGER stores the complete u64 bit pattern.
                let known = row
                    .get("known_sum")
                    .and_then(Value::as_i64)
                    .map(|v| v as u64);
                if let Some(index) = ["input", "output", "cache_read", "cache_write", "reasoning"]
                    .iter()
                    .position(|metric| *metric == name)
                {
                    add(&mut aggregate["usage"][index], known, missing, stored < 0)?;
                    if name == "input" || name == "cache_read" {
                        cache_incomplete.insert(key.clone());
                    }
                }
                let field = match name {
                    "cache_hit_total_attempts" => Some("total"),
                    "cache_hit_eligible_attempts" => Some("eligible"),
                    "cache_hit_zero_input_attempts" => Some("zero"),
                    "cache_hit_missing_attempts" => Some("missing"),
                    "cache_hit_invalid_attempts" => Some("invalid"),
                    "cache_hit_read_tokens" => Some("read"),
                    "cache_hit_input_tokens" => Some("input"),
                    _ => None,
                };
                if let Some(field) = field {
                    let previous = aggregate["cache"][field]
                        .as_u64()
                        .ok_or(ImportError::Mapping)?;
                    if let Some(value) = known.and_then(|v| previous.checked_add(v)) {
                        aggregate["cache"][field] = Value::from(value)
                    } else {
                        aggregate["cache"]["overflow"] = Value::Bool(true)
                    }
                    if stored != 0 {
                        aggregate["cache"]["overflow"] = Value::Bool(true)
                    }
                }
                Ok(())
            },
        )?;
        for ((workspace, day, plan), mut aggregate) in buckets {
            let key = (workspace.clone(), day, plan.clone());
            if cache_incomplete.contains(&key) && !markers.contains(&key) {
                aggregate["cache"]["overflow"] = Value::Bool(true)
            }
            let epoch = self.epoch(tx, &workspace)?;
            let body = serde_json::to_string(&aggregate).map_err(|_| ImportError::Mapping)?;
            self.runtime.block_on(tx.execute("INSERT INTO observation_query_archive(workspace,control_epoch,session_id,day,plan_id,aggregate) VALUES($1,$2,'',$3,$4,$5)",&[&workspace,&epoch,&day,&plan,&body]))?;
        }
        Ok(())
    }
}
fn key(row: &super::rows::Row, day: &str, plan: &str) -> Result<Key, ImportError> {
    Ok((
        text(row, "workspace_id")?.into(),
        integer(row, day)?,
        row.get(plan).and_then(Value::as_str).map(str::to_owned),
    ))
}
fn sum() -> Value {
    json!({"known":null,"missing":0,"overflow":false})
}
fn empty() -> Value {
    json!({"pending":0,"provisional":0,"unknown":0,"excluded":0,"normal_pending":0,"normal_provisional":0,"unvalued":0,"amounts":{},"usage":[sum(),sum(),sum(),sum(),sum()],"cache":{"read":0,"input":0,"eligible":0,"total":0,"zero":0,"missing":0,"invalid":0,"overflow":false}})
}
fn add(
    sum: &mut Value,
    known: Option<u64>,
    missing: u64,
    overflow: bool,
) -> Result<(), ImportError> {
    let old_missing = sum["missing"].as_u64().ok_or(ImportError::Mapping)?;
    sum["missing"] = Value::from(
        old_missing
            .checked_add(missing)
            .ok_or(ImportError::Mapping)?,
    );
    if let Some(known) = known {
        let previous = sum["known"].as_u64().unwrap_or(0);
        if let Some(total) = previous.checked_add(known) {
            sum["known"] = Value::from(total)
        } else {
            sum["overflow"] = Value::Bool(true)
        }
    }
    if overflow {
        sum["overflow"] = Value::Bool(true)
    }
    if sum["overflow"].as_bool() == Some(true) {
        sum["known"] = Value::Null
    }
    Ok(())
}
