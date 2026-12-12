use rusql::{MemoryDatabase as Database, QueryResult, Value};

fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    match db.execute_sql(sql).unwrap().pop().unwrap() {
        QueryResult::Select { rows, .. } => rows,
        other => panic!("expected SELECT: {other:?}"),
    }
}

#[test]
fn export_replays_custom_constraint_backing_indexes_without_adding_extras() {
    let mut original = Database::new();
    original.execute_sql("CREATE TABLE t (id INTEGER PRIMARY KEY, code TEXT UNIQUE); CREATE UNIQUE INDEX custom_id ON t (id); CREATE UNIQUE INDEX custom_code ON t (code); DROP INDEX t_id_uniq; DROP INDEX t_code_uniq;").unwrap();
    let schema = original.schema_text();
    let mut restored = Database::new();
    restored.execute_sql(&schema).unwrap();
    assert_eq!(restored.schema_text(), schema);
    restored
        .execute_sql("INSERT INTO t VALUES (1, 'a')")
        .unwrap();
    assert!(restored
        .execute_sql("INSERT INTO t VALUES (1, 'b')")
        .is_err());
    assert!(restored
        .execute_sql("INSERT INTO t VALUES (2, 'a')")
        .is_err());
    assert!(restored.execute_sql("DROP INDEX custom_id").is_err());
}

#[test]
fn export_handles_reused_canonical_names_and_temporary_name_collisions() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (id INTEGER PRIMARY KEY, code TEXT UNIQUE, n INTEGER); CREATE UNIQUE INDEX custom_id ON t (id); CREATE UNIQUE INDEX custom_code ON t (code); DROP INDEX t_id_uniq; DROP INDEX t_code_uniq; CREATE INDEX t_id_uniq ON t (n); CREATE UNIQUE INDEX t_code_uniq ON t (id); CREATE INDEX __rusql_schema_0 ON t (n); CREATE INDEX __rusql_schema_1 ON t (n)").unwrap();
    let schema = db.schema_text();
    let mut restored = Database::new();
    restored.execute_sql(&schema).unwrap();
    assert_eq!(restored.schema_text(), schema);
    restored
        .execute_sql("INSERT INTO t VALUES (1, 'a', 8), (2, 'b', 8)")
        .unwrap();
    assert_eq!(
        rows(&mut restored, "SELECT id FROM t WHERE n = 8 ORDER BY id"),
        vec![vec![Value::Integer(1)], vec![Value::Integer(2)]]
    );
    assert!(restored
        .execute_sql("INSERT INTO t VALUES (3, 'a', 9)")
        .is_err());
}

#[test]
fn renames_leave_custom_indexes_with_reused_canonical_names_intact() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER); CREATE UNIQUE INDEX backup ON t (id); DROP INDEX t_id_uniq; CREATE INDEX t_id_uniq ON t (n); INSERT INTO t VALUES (1, 7); ALTER TABLE t RENAME COLUMN id TO key_id; ALTER TABLE t RENAME TO renamed").unwrap();
    let schema = db.schema_text();
    assert!(schema.contains("INDEX IF NOT EXISTS \"t_id_uniq\" ON \"renamed\" (\"n\")"));
    assert!(!schema.contains("CREATE UNIQUE INDEX IF NOT EXISTS \"renamed_key_id_uniq\""));
    let mut restored = Database::new();
    restored.execute_sql(&schema).unwrap();
    assert_eq!(restored.schema_text(), schema);
    assert_eq!(
        rows(&mut db, "SELECT key_id FROM renamed WHERE n = 7"),
        vec![vec![Value::Integer(1)]]
    );
}
