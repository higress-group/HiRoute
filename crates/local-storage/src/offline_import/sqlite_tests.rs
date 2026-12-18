use super::*;

fn database(sql: &str) -> (tempfile::TempDir, std::path::PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("private-copy.db");
    let connection = Connection::open(&path).unwrap();
    connection.execute_batch(sql).unwrap();
    drop(connection);
    (directory, path)
}

#[test]
fn values_rowids_and_quoted_identifiers_survive_streaming() {
    let (_directory, path) = database(
        "CREATE TABLE \"a\"\"quoted\"(i,r REAL,t TEXT,b BLOB,n);
         INSERT INTO \"a\"\"quoted\"(rowid,i,r,t,b,n)
           VALUES(42,7,1.5,CAST(X'80ff' AS TEXT),X'00ff',NULL);",
    );
    let before = std::fs::read(&path).unwrap();
    let source = SqliteSource::open(&path).unwrap();
    let mut exported = Vec::new();
    let manifest = source
        .stream_table("a\"quoted", |columns, ordinal, values| {
            assert_eq!(ordinal, 0);
            assert_eq!(columns, &["_rowid_", "i", "r", "t", "b", "n"]);
            exported.extend_from_slice(values);
            Ok(())
        })
        .unwrap();
    assert_eq!(manifest.rowid_column.as_deref(), Some("_rowid_"));
    assert_eq!(manifest.row_count, 1);
    assert_eq!(
        exported,
        vec![
            SqliteValue::Integer(42),
            SqliteValue::Integer(7),
            SqliteValue::RealBits(1.5_f64.to_bits()),
            SqliteValue::Text(vec![0x80, 0xff]),
            SqliteValue::Blob(vec![0, 0xff]),
            SqliteValue::Null,
        ],
    );
    assert!(
        source
            .connection()
            .execute("DELETE FROM \"a\"\"quoted\"", [])
            .is_err()
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(
        manifest,
        source.stream_table("a\"quoted", |_, _, _| Ok(())).unwrap(),
    );
}

#[test]
fn without_rowid_tables_use_binary_order_and_keep_sqlite_types() {
    let (_directory, path) = database(
        "CREATE TABLE facts(value TEXT COLLATE NOCASE,identity INTEGER PRIMARY KEY) WITHOUT ROWID;
         INSERT INTO facts VALUES('a',2),('A',1);",
    );
    let source = SqliteSource::open(&path).unwrap();
    let mut values = Vec::new();
    let manifest = source
        .stream_table("facts", |_, ordinal, row| {
            assert_eq!(ordinal, values.len() as u64);
            values.push(row.to_vec());
            Ok(())
        })
        .unwrap();
    assert_eq!(manifest.rowid_column, None);
    assert_eq!(manifest.columns, ["value", "identity"]);
    assert_eq!(values[0][0], SqliteValue::Text(b"A".to_vec()));
    assert_eq!(values[1][0], SqliteValue::Text(b"a".to_vec()));
}

#[test]
fn shadowed_rowid_aliases_are_preserved_without_name_collision() {
    let (_directory, path) = database(
        "CREATE TABLE facts(_rowid_ TEXT,rowid TEXT);
         INSERT INTO facts(oid,_rowid_,rowid) VALUES(37,'named underscore','named rowid');",
    );
    let source = SqliteSource::open(&path).unwrap();
    let manifest = source
        .stream_table("facts", |columns, _, values| {
            assert_eq!(columns[0], "oid");
            assert_eq!(values[0], SqliteValue::Integer(37));
            Ok(())
        })
        .unwrap();
    assert_eq!(manifest.rowid_column.as_deref(), Some("oid"));
}

#[test]
fn generated_names_cannot_hide_the_exported_rowid() {
    let (_directory, path) = database(
        "CREATE TABLE facts(value TEXT,_rowid_ TEXT GENERATED ALWAYS AS (value || '!'));
         INSERT INTO facts(rowid,value) VALUES(37,'retained');",
    );
    let source = SqliteSource::open(&path).unwrap();
    let manifest = source
        .stream_table("facts", |columns, _, values| {
            assert_eq!(columns, &["rowid", "value"]);
            assert_eq!(values[0], SqliteValue::Integer(37));
            Ok(())
        })
        .unwrap();
    assert_eq!(manifest.rowid_column.as_deref(), Some("rowid"));
}

#[test]
fn schema_semantics_and_autoincrement_high_water_are_manifest_inputs() {
    let (_first_directory, first_path) = database(
        "PRAGMA user_version=5;
         CREATE TABLE facts(id INTEGER PRIMARY KEY AUTOINCREMENT,value TEXT);
         INSERT INTO facts(id,value) VALUES(90,'deleted'); DELETE FROM facts;",
    );
    let (_second_directory, second_path) = database(
        "PRAGMA user_version=5;
         CREATE TABLE facts(id INTEGER PRIMARY KEY AUTOINCREMENT,value TEXT);
         CREATE INDEX facts_value ON facts(value);",
    );
    let first = SqliteSource::open(&first_path).unwrap();
    let second = SqliteSource::open(&second_path).unwrap();
    assert_ne!(
        first.schema_digest().unwrap(),
        second.schema_digest().unwrap()
    );
    assert!(
        first
            .table_names()
            .unwrap()
            .iter()
            .any(|table| table == "sqlite_sequence")
    );
    let mut sequence = Vec::new();
    first
        .stream_table("sqlite_sequence", |_, _, row| {
            sequence.extend_from_slice(row);
            Ok(())
        })
        .unwrap();
    assert!(sequence.contains(&SqliteValue::Integer(90)));
}

#[test]
fn known_derived_lookup_is_excluded_and_unknown_virtual_tables_fail_closed() {
    let (_directory, path) = database(
        "CREATE TABLE retained(value TEXT);
         CREATE VIRTUAL TABLE observation_text_lookup_v1 USING
           fts5(grams,content='',contentless_delete=1,detail=none,tokenize='ascii');
         INSERT INTO observation_text_lookup_v1(rowid,grams) VALUES(1,'g6162');",
    );
    assert_eq!(
        SqliteSource::open(&path).unwrap().table_names().unwrap(),
        ["retained"],
    );
    let (_unknown_directory, unknown_path) =
        database("CREATE VIRTUAL TABLE unknown_lookup USING fts5(value);");
    assert!(matches!(
        SqliteSource::open(&unknown_path),
        Err(LocalStorageError::InvalidData),
    ));
}

#[test]
fn foreign_key_damage_and_partial_visitors_never_produce_complete_manifests() {
    // The bundled SQLite build may enforce foreign keys by default. Only the
    // fixture writer may create the orphan that the read-only importer must reject.
    let (_bad_directory, bad_path) = database(
        "PRAGMA foreign_keys=OFF;
         CREATE TABLE parent(id INTEGER PRIMARY KEY);
         CREATE TABLE child(parent_id INTEGER REFERENCES parent(id));
         INSERT INTO child VALUES(99);",
    );
    assert!(matches!(
        SqliteSource::open(&bad_path),
        Err(LocalStorageError::InvalidData)
    ));
    let (_directory, path) =
        database("CREATE TABLE facts(value); INSERT INTO facts VALUES(2),(1);");
    let source = SqliteSource::open(&path).unwrap();
    assert!(
        source
            .stream_table("facts", |_, _, _| Err(LocalStorageError::InvalidData))
            .is_err()
    );
    let mut replayed = Vec::new();
    let manifest = source
        .stream_table("facts", |_, _, row| {
            replayed.push(row[1].clone());
            Ok(())
        })
        .unwrap();
    assert_eq!(manifest.row_count, 2);
    assert_eq!(replayed, [SqliteValue::Integer(2), SqliteValue::Integer(1)]);
    assert!(source.stream_table("missing", |_, _, _| Ok(())).is_err());
}

#[test]
fn absent_or_corrupt_sources_are_preserved() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("absent.db");
    assert!(SqliteSource::open(&path).is_err());
    assert!(!path.exists());
    std::fs::write(&path, b"retained corrupt source").unwrap();
    assert!(SqliteSource::open(&path).is_err());
    assert_eq!(std::fs::read(path).unwrap(), b"retained corrupt source");
}
