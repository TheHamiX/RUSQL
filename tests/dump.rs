use rusql::{MemoryDatabase as Database, QueryResult, Value};

fn encoded_rows(db: &mut Database, table: &str) -> Vec<Vec<String>> {
    let QueryResult::Select { rows, .. } = db
        .execute_sql(&format!("SELECT * FROM {table}"))
        .unwrap()
        .pop()
        .unwrap()
    else {
        panic!("expected rows")
    };
    rows.iter()
        .map(|row| row.iter().map(Value::encode).collect())
        .collect()
}

#[test]
fn dump_restore_preserves_rows_defaults_and_custom_indexes() {
    let mut source = Database::new();
    source.execute_sql("CREATE TABLE \"strange;table\" (id INT PRIMARY KEY, \"q\"\"uote\" TEXT DEFAULT 'it''s default', b BLOB DEFAULT X'00FF', r REAL, flag BOOL); CREATE UNIQUE INDEX custom_id ON \"strange;table\" (id); DROP INDEX \"strange;table_id_uniq\"; CREATE INDEX idx ON \"strange;table\" (b, flag); CREATE TABLE empty (n INT); INSERT INTO \"strange;table\" VALUES (-9223372036854775808, 'a''b;--\nسلام\r\n', X'00FF80', -0.0, TRUE), (2, NULL, X'', 'NaN', FALSE), (3, '\\N', NULL, 'inf', NULL), (4, '', X'AB', '-inf', TRUE), (5, 'precise', X'10', 1.0000000000000002, FALSE)").unwrap();
    let schema = source.schema_text();
    let before = encoded_rows(&mut source, "\"strange;table\"");
    let dump = source.dump_sql().unwrap();
    assert!(dump.contains("INSERT INTO \"strange;table\""));
    let mut restored = Database::new();
    restored.restore_sql(&dump).unwrap();
    assert_eq!(restored.schema_text(), schema);
    assert_eq!(encoded_rows(&mut restored, "\"strange;table\""), before);
    assert!(encoded_rows(&mut restored, "empty").is_empty());
    restored
        .execute_sql("INSERT INTO \"strange;table\" (id) VALUES (6)")
        .unwrap();
    let default_row = encoded_rows(&mut restored, "\"strange;table\"")
        .pop()
        .unwrap();
    assert_eq!(default_row[1], Value::Text("it's default".into()).encode());
    assert_eq!(default_row[2], Value::Blob(vec![0, 255]).encode());
    assert!(restored
        .execute_sql("INSERT INTO \"strange;table\" (id) VALUES (6)")
        .is_err());
    assert!(restored.execute_sql("DROP INDEX custom_id").is_err());
}

#[test]
fn restore_errors_preserve_prior_rows_schema_and_transaction() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1)")
        .unwrap();
    let before = db.dump_sql().unwrap();
    for sql in [
        "CREATE TABLE new (n INT); INSERT INTO t VALUES (2); INSERT INTO t VALUES (1)",
        "INSERT INTO t VALUES (2); SELECT 'unfinished",
        "INSERT INTO t VALUES (2); BEGIN",
    ] {
        assert!(db.restore_sql(sql).is_err(), "{sql}");
        assert_eq!(db.dump_sql().unwrap(), before);
    }
    db.begin().unwrap();
    db.execute_sql("INSERT INTO t VALUES (2)").unwrap();
    let pending = db.dump_sql().unwrap();
    assert!(db
        .restore_sql("INSERT INTO t VALUES (3); INSERT INTO t VALUES (1)")
        .is_err());
    assert_eq!(db.dump_sql().unwrap(), pending);
    assert!(db.in_transaction());
    db.restore_sql("INSERT INTO t VALUES (3)").unwrap();
    db.rollback().unwrap();
    assert_eq!(db.dump_sql().unwrap(), before);
}

#[test]
fn restored_data_reopens_and_failed_save_publishes_nothing() {
    let root = std::env::temp_dir().join(format!("rusql_dump_{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("data.db");
    let dump = "CREATE TABLE t (id INT PRIMARY KEY, b BLOB DEFAULT X'00'); INSERT INTO t VALUES (1, X'00FF')";
    let expected;
    {
        let mut db = Database::open(&path).unwrap();
        db.restore_sql(dump).unwrap();
        expected = db.dump_sql().unwrap();
    }
    let mut db = Database::open(&path).unwrap();
    assert_eq!(db.dump_sql().unwrap(), expected);
    let before = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(db
        .restore_sql("CREATE TABLE failed (n INT); INSERT INTO t VALUES (2, X'')")
        .is_err());
    assert_eq!(db.dump_sql().unwrap(), expected);
    drop(db);
    std::fs::remove_dir(&path).unwrap();
    std::fs::write(&path, before).unwrap();
    assert_eq!(Database::open(&path).unwrap().dump_sql().unwrap(), expected);
    std::fs::remove_dir_all(root).unwrap();
}
