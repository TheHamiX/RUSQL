//! One test per process so file I/O counters cannot include another test.
use rusql::storage::io::{io_counters, reset_io_counters};
use rusql::{Database, Value};

#[test]
fn non_key_updates_skip_unchanged_index_entries_and_preserve_partial_membership() {
    let dir = std::env::temp_dir().join(format!("rusql-write-cost-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("db");
    let mut db = Database::open(&path).unwrap();
    db.execute_atomic("CREATE TABLE t(k INT PRIMARY KEY, n INT, s TEXT COLLATE NOCASE, v INT); CREATE INDEX tn ON t(n); CREATE INDEX ts ON t(s); CREATE UNIQUE INDEX tp ON t(lower(s)) WHERE n>0; INSERT INTO t VALUES(1, 5, 'X', 0)").unwrap();
    db.begin().unwrap();
    reset_io_counters();
    db.execute_sql("UPDATE t SET v=42, s='x' WHERE k=1")
        .unwrap();
    let writes = io_counters().write_ops;
    db.execute_sql("UPDATE t SET n=0 WHERE k=1; INSERT INTO t VALUES(2, 9, 'X', 2)")
        .unwrap();
    assert!(db.execute_sql("UPDATE t SET n=1 WHERE k=1").is_err());
    db.commit().unwrap();
    drop(db);
    let db = Database::open(&path).unwrap();
    let rows = |sql| {
        db.query(sql)
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    assert_eq!(
        rows("SELECT k FROM t WHERE n=0"),
        vec![vec![Value::Integer(1)]]
    );
    assert_eq!(
        rows("SELECT k FROM t WHERE lower(s)='x' AND n>0"),
        vec![vec![Value::Integer(2)]]
    );
    assert_eq!(
        rows("SELECT s, v FROM t WHERE k=1"),
        vec![vec![Value::Text("x".into()), Value::Integer(42)]]
    );
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
    assert!(
        writes <= 2,
        "single leaf and optional overflow need at most two writes, got {writes}"
    );
}
