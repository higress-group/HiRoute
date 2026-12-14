//! Read-only logical export from a private copy of a stopped SQLite source.
//!
//! SQLite may update shared-memory sidecars even for a read-only connection. The
//! caller must copy the source database and its existing WAL into an isolated
//! scratch directory before opening it here. The source directory stays owned
//! by the stopped-source coordinator.

use std::path::Path;

use rusqlite::{Connection, OpenFlags, types::ValueRef};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::LocalStorageError;

/// The contentless lookup contains derived grams. Its ordinary source/index
/// tables are exported, and the destination must rebuild the lookup from them.
pub const EXCLUDED_DERIVED_TABLES: &[&str] = &["observation_text_lookup_v1"];

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TableManifest {
    pub name: String,
    pub columns: Vec<String>,
    /// An exported hidden rowid is the first column. Preserve it when mapping
    /// source identities and ordering into the destination schema.
    pub rowid_column: Option<String>,
    pub row_count: u64,
    pub digest: String,
}

/// Raw SQLite values retain storage classes, non-UTF-8 text and exact float
/// bits. Consumers perform their own schema-aware conversion into PG values.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum SqliteValue {
    Null,
    Integer(i64),
    RealBits(u64),
    Text(Vec<u8>),
    Blob(Vec<u8>),
}

pub(super) struct SqliteSource {
    connection: Connection,
}

impl SqliteSource {
    /// Open only an isolated database/WAL copy. Opening never migrates, creates
    /// a database, checkpoints a WAL, or initializes an absent source.
    pub(super) fn open(path: &Path) -> Result<Self, LocalStorageError> {
        crate::migrations::validate_owner_file(path)?;
        let connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        connection.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; BEGIN;")?;
        let integrity: String =
            connection.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
        if integrity != "ok" {
            return Err(LocalStorageError::InvalidData);
        }
        {
            let mut statement = connection.prepare("PRAGMA foreign_key_check")?;
            if statement.query([])?.next()?.is_some() {
                return Err(LocalStorageError::InvalidData);
            }
        }
        let source = Self { connection };
        // Reject unknown virtual/shadow tables before any table is streamed.
        source.table_names()?;
        Ok(source)
    }

    pub(super) fn connection(&self) -> &Connection {
        &self.connection
    }

    pub(super) fn table_names(&self) -> Result<Vec<String>, LocalStorageError> {
        let mut statement = self.connection.prepare(
            "SELECT name,type FROM pragma_table_list
             WHERE schema='main' AND (name NOT GLOB 'sqlite_*' OR name='sqlite_sequence')
             ORDER BY name COLLATE BINARY",
        )?;
        let mut rows = statement.query([])?;
        let mut names = Vec::new();
        while let Some(row) = rows.next()? {
            let name: String = row.get(0)?;
            let kind: String = row.get(1)?;
            match kind.as_str() {
                "table" => names.push(name),
                "view" => {}
                "virtual" if EXCLUDED_DERIVED_TABLES.contains(&name.as_str()) => {}
                "shadow" if is_derived_shadow(&name) => {}
                _ => return Err(LocalStorageError::InvalidData),
            }
        }
        Ok(names)
    }

    /// Include table, index, trigger and view definitions, including excluded
    /// derived objects. Root pages and planner statistics are not schema identity.
    pub(super) fn schema_digest(&self) -> Result<String, LocalStorageError> {
        let mut hash = Sha256::new();
        frame(&mut hash, b"hiroute.offline-import.sqlite-schema/v1");
        for pragma in ["PRAGMA user_version", "PRAGMA application_id"] {
            let value: i64 = self.connection.query_row(pragma, [], |row| row.get(0))?;
            frame(&mut hash, &value.to_le_bytes());
        }
        let mut statement = self.connection.prepare(
            "SELECT type,name,tbl_name,coalesce(sql,'') FROM sqlite_schema
             ORDER BY type COLLATE BINARY,name COLLATE BINARY",
        )?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            for index in 0..4 {
                let value: String = row.get(index)?;
                frame(&mut hash, value.as_bytes());
            }
        }
        Ok(finish(hash))
    }

    /// Ordinals are zero-based and stable for this stopped source. A visitor
    /// error aborts the export without returning a completed table manifest.
    pub(super) fn stream_table(
        &self,
        name: &str,
        mut visitor: impl FnMut(&[String], u64, &[SqliteValue]) -> Result<(), LocalStorageError>,
    ) -> Result<TableManifest, LocalStorageError> {
        if !self.table_names()?.iter().any(|table| table == name) {
            return Err(LocalStorageError::InvalidData);
        }
        let source_columns = {
            let mut statement = self
                .connection
                .prepare("SELECT name,hidden FROM pragma_table_xinfo(?1) ORDER BY cid")?;
            statement
                .query_map([name], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, u32>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?
        };
        // Generated columns remain represented by the schema digest. Export
        // stored inputs while accounting for every name that can shadow rowid.
        let mut columns = source_columns
            .iter()
            .filter(|(_, hidden)| *hidden == 0)
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>();
        if columns.is_empty() {
            return Err(LocalStorageError::InvalidData);
        }
        let without_rowid: bool = self.connection.query_row(
            "SELECT wr FROM pragma_table_list WHERE schema='main' AND name=?1",
            [name],
            |row| row.get(0),
        )?;
        let rowid_column = if without_rowid {
            None
        } else {
            let alias = ["_rowid_", "rowid", "oid"]
                .into_iter()
                .find(|alias| {
                    !source_columns
                        .iter()
                        .any(|(column, _)| column.eq_ignore_ascii_case(alias))
                })
                .ok_or(LocalStorageError::InvalidData)?;
            columns.insert(0, alias.to_owned());
            Some(alias.to_owned())
        };
        let projection = columns
            .iter()
            .map(|column| quote_identifier(column))
            .collect::<Vec<_>>()
            .join(",");
        let ordering = if let Some(rowid_column) = &rowid_column {
            // The hidden rowid is a unique integer. Scan its native order so
            // large body values never become full-table sort keys on replay.
            quote_identifier(rowid_column)
        } else {
            // Binary comparison avoids inherited NOCASE/custom collations.
            columns
                .iter()
                .map(|column| {
                    let column = quote_identifier(column);
                    format!("typeof({column}) COLLATE BINARY,{column} COLLATE BINARY")
                })
                .collect::<Vec<_>>()
                .join(",")
        };
        let query = format!(
            "SELECT {projection} FROM {} ORDER BY {ordering}",
            quote_identifier(name),
        );
        let mut hash = Sha256::new();
        frame(&mut hash, b"hiroute.offline-import.sqlite-table/v1");
        frame(&mut hash, name.as_bytes());
        frame(&mut hash, &(columns.len() as u64).to_le_bytes());
        for column in &columns {
            frame(&mut hash, column.as_bytes());
        }
        let mut statement = self.connection.prepare(&query)?;
        let mut rows = statement.query([])?;
        let mut row_count = 0_u64;
        while let Some(row) = rows.next()? {
            let values = (0..columns.len())
                .map(|index| row.get_ref(index).map(SqliteValue::from))
                .collect::<Result<Vec<_>, _>>()?;
            frame(&mut hash, b"row");
            for value in &values {
                hash_value(&mut hash, value);
            }
            visitor(&columns, row_count, &values)?;
            row_count = row_count
                .checked_add(1)
                .ok_or(LocalStorageError::InvalidData)?;
        }
        Ok(TableManifest {
            name: name.to_owned(),
            columns,
            rowid_column,
            row_count,
            digest: finish(hash),
        })
    }
}

impl From<ValueRef<'_>> for SqliteValue {
    fn from(value: ValueRef<'_>) -> Self {
        match value {
            ValueRef::Null => Self::Null,
            ValueRef::Integer(value) => Self::Integer(value),
            ValueRef::Real(value) => Self::RealBits(value.to_bits()),
            ValueRef::Text(value) => Self::Text(value.to_owned()),
            ValueRef::Blob(value) => Self::Blob(value.to_owned()),
        }
    }
}

fn is_derived_shadow(name: &str) -> bool {
    EXCLUDED_DERIVED_TABLES.iter().any(|table| {
        name.strip_prefix(table).is_some_and(|suffix| {
            matches!(
                suffix,
                "_data" | "_idx" | "_content" | "_docsize" | "_config"
            )
        })
    })
}

fn hash_value(hash: &mut Sha256, value: &SqliteValue) {
    match value {
        SqliteValue::Null => frame(hash, b"null"),
        SqliteValue::Integer(value) => {
            frame(hash, b"integer");
            frame(hash, &value.to_le_bytes());
        }
        SqliteValue::RealBits(value) => {
            frame(hash, b"real");
            frame(hash, &value.to_le_bytes());
        }
        SqliteValue::Text(value) => {
            frame(hash, b"text");
            frame(hash, value);
        }
        SqliteValue::Blob(value) => {
            frame(hash, b"blob");
            frame(hash, value);
        }
    }
}

fn quote_identifier(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

fn frame(hash: &mut Sha256, value: &[u8]) {
    hash.update((value.len() as u64).to_le_bytes());
    hash.update(value);
}

fn finish(hash: Sha256) -> String {
    format!("sha256:{:x}", hash.finalize())
}

#[cfg(test)]
#[path = "sqlite_tests.rs"]
mod tests;
