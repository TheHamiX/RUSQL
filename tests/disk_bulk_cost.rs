//! Physical costs for the SQL bulk path. Keep these counters process-local.
use rusql::storage::io::{io_counters, reset_io_counters};
use rusql::{Database, Value};

#[test]
fn bulk_changes_share_pages_preserve_indexes_and_roll_back_across_flushes() {
    let dir = std::env::temp_dir().join(format!("rusql-bulk-cost-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("db");
    let mut db = Database::open(&path).unwrap();
    db.execute_atomic("CREATE TABLE t(k INT PRIMARY KEY, n INT, s TEXT); CREATE INDEX tn ON t(n); CREATE UNIQUE INDEX ts ON t(lower(s)) WHERE n>0").unwrap();
    let item = |i: i64| {
        Ok(vec![
            Value::Integer(i),
            Value::Integer(i % 17),
            Value::Text(format!("Value-{i}")),
        ])
    };
    let original = db.snapshot().unwrap();
    db.begin().unwrap();
    reset_io_counters();
    db.bulk_insert("t", &[], (0..4096).map(|i| item(i * 577 % 4096)))
        .unwrap();
    let writes = io_counters().write_bytes;
    eprintln!("bulk page writes = {writes} bytes");
    let snapshot = db.snapshot().unwrap();
    db.savepoint("p").unwrap();
    assert!(db
        .bulk_insert("t", &[], (4096..8192).chain([7]).map(item))
        .is_err());
    db.bulk_insert("t", &[], (4096..4130).map(item)).unwrap();
    db.rollback_to_savepoint("p").unwrap();
    db.execute_sql("UPDATE t SET s='changed' WHERE k=1; DELETE FROM t WHERE k=2")
        .unwrap();
    db.commit().unwrap();
    assert_eq!(original.query("SELECT k FROM t").unwrap().count(), 0);
    assert_eq!(snapshot.query("SELECT k FROM t").unwrap().count(), 4096);
    drop((snapshot, original, db));
    let db = Database::open(&path).unwrap();
    for (sql, expected) in [
        ("SELECT COUNT(*) FROM t", 4095),
        ("SELECT COUNT(*) FROM t WHERE k>=4096", 0),
        ("SELECT COUNT(*) FROM t WHERE n=2", 240),
        ("SELECT k FROM t WHERE n>0 AND lower(s)='changed'", 1),
        ("SELECT k FROM t WHERE n>0 AND lower(s)='value-4095'", 4095),
    ] {
        assert_eq!(
            db.query(sql)
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap(),
            vec![vec![Value::Integer(expected)]],
            "{sql}"
        );
    }
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
    assert!(
        writes < 8 * 1024 * 1024,
        "4096 small rows with three indexes wrote {writes} bytes"
    );
}
