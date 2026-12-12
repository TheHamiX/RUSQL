use rusql::{MemoryDatabase as Database, QueryResult, Value};
#[cfg(unix)]
use std::path::PathBuf;
#[cfg(unix)]
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(unix)]
struct Temp(PathBuf);
#[cfg(unix)]
impl Temp {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "rusql_tx_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&p).unwrap();
        Self(p)
    }
    fn file(&self) -> PathBuf {
        self.0.join("test.db")
    }
    fn disconnect(&self) {
        std::fs::rename(&self.0, self.0.with_extension("offline")).unwrap();
    }
    fn reconnect(&self) {
        std::fs::rename(self.0.with_extension("offline"), &self.0).unwrap();
    }
}
#[cfg(unix)]
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
        let _ = std::fs::remove_dir_all(self.0.with_extension("offline"));
    }
}
fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    match db.execute_sql(sql).unwrap().pop().unwrap() {
        QueryResult::Select { rows, .. } => rows,
        other => panic!("expected rows: {other:?}"),
    }
}

#[cfg(unix)]
#[test]
fn select_and_read_only_commit_do_not_write() {
    let tmp = Temp::new();
    let mut db = Database::open(tmp.file()).unwrap();
    db.execute_sql("CREATE TABLE t (n INTEGER); INSERT INTO t VALUES (1);")
        .unwrap();
    let original = std::fs::read(tmp.file()).unwrap();
    tmp.disconnect();
    assert_eq!(
        rows(&mut db, "SELECT n FROM t"),
        vec![vec![Value::Integer(1)]]
    );
    db.begin().unwrap();
    assert_eq!(
        rows(&mut db, "SELECT COUNT(*) FROM t"),
        vec![vec![Value::Integer(1)]]
    );
    db.commit().unwrap();
    assert!(!db.in_transaction());
    tmp.reconnect();
    assert_eq!(std::fs::read(tmp.file()).unwrap(), original);
}

#[cfg(unix)]
#[test]
fn failed_commit_can_be_retried_without_losing_changes() {
    let tmp = Temp::new();
    let mut db = Database::open(tmp.file()).unwrap();
    db.execute_sql("CREATE TABLE t (n INTEGER);").unwrap();
    db.begin().unwrap();
    db.execute_sql("INSERT INTO t VALUES (7)").unwrap();
    tmp.disconnect();
    assert!(db.commit().is_err());
    assert!(db.in_transaction());
    assert_eq!(
        rows(&mut db, "SELECT n FROM t"),
        vec![vec![Value::Integer(7)]]
    );
    tmp.reconnect();
    assert!(disk_rows(&tmp.file()).is_empty());
    db.commit().unwrap();
    assert_eq!(disk_rows(&tmp.file()), vec![vec![Value::Integer(7)]]);
}

#[cfg(unix)]
#[test]
fn failed_commit_can_be_rolled_back() {
    let tmp = Temp::new();
    let mut db = Database::open(tmp.file()).unwrap();
    db.execute_sql("CREATE TABLE t (n INTEGER)").unwrap();
    db.begin().unwrap();
    db.execute_sql("INSERT INTO t VALUES (1)").unwrap();
    tmp.disconnect();
    assert!(db.commit().is_err());
    db.rollback().unwrap();
    assert!(rows(&mut db, "SELECT n FROM t").is_empty());
    tmp.reconnect();
}

#[cfg(unix)]
#[test]
fn failed_autocommit_preserves_memory_and_disk() {
    let tmp = Temp::new();
    let mut db = Database::open(tmp.file()).unwrap();
    db.execute_sql("CREATE TABLE t (n INTEGER PRIMARY KEY); INSERT INTO t VALUES (1)")
        .unwrap();
    tmp.disconnect();
    for sql in [
        "INSERT INTO t VALUES (2)",
        "UPDATE t SET n = 3",
        "DELETE FROM t",
        "DROP TABLE t",
        "CREATE TABLE x (n INTEGER)",
    ] {
        assert!(db.execute_sql(sql).is_err(), "{sql}");
        assert_eq!(db.table_names(), vec!["t"]);
        assert_eq!(
            rows(&mut db, "SELECT n FROM t"),
            vec![vec![Value::Integer(1)]]
        );
    }
    tmp.reconnect();
    assert_eq!(disk_rows(&tmp.file()), vec![vec![Value::Integer(1)]]);
}

#[test]
fn atomic_batches_roll_back_all_statements() {
    let mut db = Database::new();
    assert!(db
        .execute_atomic("CREATE TABLE t (n INTEGER PRIMARY KEY); INSERT INTO t VALUES (1), (1)")
        .is_err());
    assert!(db.table_names().is_empty());
    db.execute_atomic("CREATE TABLE t (n INTEGER PRIMARY KEY); INSERT INTO t VALUES (1), (2)")
        .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT COUNT(*) FROM t"),
        vec![vec![Value::Integer(2)]]
    );
    for sql in [
        "BEGIN",
        "COMMIT",
        "ROLLBACK",
        "INSERT INTO t VALUES (3); BEGIN",
    ] {
        assert!(db.execute_atomic(sql).is_err());
        assert!(!db.in_transaction());
    }
    assert_eq!(
        rows(&mut db, "SELECT COUNT(*) FROM t"),
        vec![vec![Value::Integer(2)]]
    );
}

#[test]
fn atomic_batch_inside_transaction_preserves_prior_work_on_failure() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (n INTEGER PRIMARY KEY); BEGIN; INSERT INTO t VALUES (1)")
        .unwrap();
    assert!(db
        .execute_atomic("INSERT INTO t VALUES (2); INSERT INTO t VALUES (1)")
        .is_err());
    assert!(db.in_transaction());
    assert_eq!(
        rows(&mut db, "SELECT n FROM t"),
        vec![vec![Value::Integer(1)]]
    );
    db.execute_atomic("INSERT INTO t VALUES (2)").unwrap();
    db.rollback().unwrap();
    assert!(rows(&mut db, "SELECT n FROM t").is_empty());
}

#[cfg(unix)]
#[test]
fn failed_atomic_batch_save_does_not_publish_memory() {
    let tmp = Temp::new();
    let mut db = Database::open(tmp.file()).unwrap();
    tmp.disconnect();
    assert!(db
        .execute_atomic("CREATE TABLE t (n INTEGER); INSERT INTO t VALUES (1)")
        .is_err());
    assert!(db.table_names().is_empty());
    tmp.reconnect();
    db.execute_atomic("CREATE TABLE t (n INTEGER); INSERT INTO t VALUES (1)")
        .unwrap();
    assert_eq!(disk_rows(&tmp.file()), vec![vec![Value::Integer(1)]]);
}

#[test]
fn schema_export_roundtrips_quoted_names_defaults_and_indexes() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE \"odd table\" (\"key\" INTEGER PRIMARY KEY, \"quote\" TEXT DEFAULT 'it''s ok', n INTEGER DEFAULT '42', r REAL DEFAULT 2); CREATE INDEX \"odd index\" ON \"odd table\" (n, r)").unwrap();
    let schema = db.schema_text();
    let mut restored = Database::new();
    restored.execute_sql(&schema).unwrap();
    assert_eq!(restored.schema_text(), schema);
    restored
        .execute_sql("INSERT INTO \"odd table\" (\"key\") VALUES (1)")
        .unwrap();
    assert_eq!(
        rows(&mut restored, "SELECT \"quote\", n, r FROM \"odd table\""),
        vec![vec![
            Value::Text("it's ok".into()),
            Value::Integer(42),
            Value::Real(2.0)
        ]]
    );
}

#[cfg(unix)]
fn disk_rows(path: &std::path::Path) -> Vec<Vec<Value>> {
    let mut catalog = rusql::catalog::Catalog::load_from(path).unwrap();
    let stmt = rusql::parser::parse_statements("SELECT n FROM t")
        .unwrap()
        .remove(0);
    match rusql::exec::execute_stmt(&mut catalog, stmt).unwrap() {
        rusql::QueryResult::Select { rows, .. } => rows,
        _ => panic!("expected rows"),
    }
}
