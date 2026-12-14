use super::*;
use serde::Deserialize;
use serde_json::{Map, Value};

#[derive(Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
enum Cell {
    Null,
    Integer(i64),
    RealBits(u64),
    Text(Vec<u8>),
    Blob(Vec<u8>),
}

pub(super) type Row = Map<String, Value>;
pub(super) fn decode(columns: &[String], bytes: &[u8]) -> Result<Row, ImportError> {
    let cells: Vec<Cell> = serde_json::from_slice(bytes).map_err(|_| ImportError::Mapping)?;
    if cells.len() != columns.len() {
        return Err(ImportError::Mapping);
    }
    columns
        .iter()
        .cloned()
        .zip(cells)
        .map(|(name, cell)| {
            let value = match cell {
                Cell::Null => Value::Null,
                Cell::Integer(i) => Value::from(i),
                Cell::RealBits(bits) => serde_json::Number::from_f64(f64::from_bits(bits))
                    .map(Value::Number)
                    .ok_or(ImportError::Mapping)?,
                Cell::Text(bytes) => {
                    Value::String(String::from_utf8(bytes).map_err(|_| ImportError::Mapping)?)
                }
                Cell::Blob(bytes) => Value::String(format!(
                    "\\x{}",
                    bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
                )),
            };
            Ok((name, value))
        })
        .collect()
}
pub(super) fn text<'a>(row: &'a Row, key: &str) -> Result<&'a str, ImportError> {
    row.get(key)
        .and_then(Value::as_str)
        .ok_or(ImportError::Mapping)
}
pub(super) fn integer(row: &Row, key: &str) -> Result<i64, ImportError> {
    row.get(key)
        .and_then(Value::as_i64)
        .ok_or(ImportError::Mapping)
}
pub(super) fn json(row: &Row, key: &str) -> Result<Value, ImportError> {
    serde_json::from_str(text(row, key)?).map_err(|_| ImportError::Mapping)
}
pub(super) fn boolean(row: &mut Row, key: &str) -> Result<(), ImportError> {
    let value = integer(row, key)?;
    if value != 0 && value != 1 {
        return Err(ImportError::Mapping);
    }
    row.insert(key.to_owned(), Value::Bool(value == 1));
    Ok(())
}

impl OfflineImportTarget {
    pub(super) fn read_item(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        source: &str,
        unit: &str,
        ordinal: i64,
    ) -> Result<hiroute_domain::ProtectedSecret, ImportError> {
        let row=self.runtime.block_on(tx.query_one(&format!("SELECT digest,nonce,ciphertext FROM {}.offline_import_item WHERE source_id=$1 AND unit=$2 AND ordinal=$3",self.quoted_schema()),&[&source,&unit,&ordinal]))?;
        let digest: String = row.get(0);
        let aad = serde_json::to_vec(&(
            "hiroute.offline-import-item/v1",
            source,
            unit,
            ordinal,
            &digest,
        ))
        .map_err(|_| ImportError::Protection)?;
        let bytes = self
            .key
            .open(&aad, &row.get::<_, Vec<u8>>(1), &row.get::<_, Vec<u8>>(2))
            .map_err(|_| ImportError::Protection)?;
        if CanonicalDigest::of_bytes(bytes.expose()).as_str() != digest {
            return Err(ImportError::Protection);
        }
        Ok(bytes)
    }

    pub(super) fn table(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        manifest: &ImportManifest,
        role: DatabaseRole,
        name: &str,
        mut visit: impl FnMut(Row) -> Result<(), ImportError>,
    ) -> Result<u64, ImportError> {
        let Some(table) = manifest
            .databases
            .iter()
            .find(|db| db.role == role)
            .and_then(|db| db.tables.iter().find(|t| t.name == name))
        else {
            return Err(ImportError::Mapping);
        };
        let unit = table_unit(role, name);
        let checkpoint=self.runtime.block_on(tx.query_one(&format!("SELECT item_count,digest FROM {}.offline_import_unit WHERE source_id=$1 AND unit=$2",self.quoted_schema()),&[&manifest.source_id,&unit]))?;
        if checkpoint.get::<_, i64>(0)
            != i64::try_from(table.row_count).map_err(|_| ImportError::Mapping)?
            || checkpoint.get::<_, String>(1) != table.digest
        {
            return Err(ImportError::Reconciliation);
        }
        for ordinal in 0..table.row_count {
            let bytes = self.read_item(
                tx,
                &manifest.source_id,
                &unit,
                i64::try_from(ordinal).map_err(|_| ImportError::Mapping)?,
            )?;
            visit(decode(&table.columns, bytes.expose())?)?;
        }
        Ok(table.row_count)
    }

    /// All identifiers originate in fixed mapping code; source values are bound JSON.
    pub(super) fn insert(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        table: &str,
        columns: &[&str],
        row: &Row,
    ) -> Result<(), ImportError> {
        let s = self.quoted_schema();
        let columns = columns.join(",");
        let bytes = Zeroizing::new(serde_json::to_string(row).map_err(|_| ImportError::Mapping)?);
        self.runtime.block_on(tx.execute(&format!("INSERT INTO {s}.{table}({columns}) SELECT {columns} FROM json_populate_record(NULL::{s}.{table},$1::text::json)"),&[&bytes.as_str()]))?;
        Ok(())
    }
}
