#![cfg(unix)]
use rusql::{Database, Value};
use std::{
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};
struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "rusql-final-review-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    fn db(&self) -> Database {
        Database::open(self.0.join("db")).unwrap()
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
#[test]
fn cancelled_active_metadata_change_preserves_private_state() {
    let temp = Temp::new();
    let mut db = temp.db();
    db.set_metadata("k", vec![1]).unwrap();
    db.begin().unwrap();
    db.set_metadata("k", vec![2]).unwrap();
    let before = db.snapshot().unwrap();
    db.cancellation_token().cancel();
    assert!(
        db.set_metadata("k", vec![3]).is_err(),
        "cancelled active metadata setter unexpectedly succeeded"
    );
    assert!(
        db.remove_metadata("k").is_err(),
        "cancelled active metadata deletion unexpectedly succeeded"
    );
    assert_eq!(db.metadata("k").unwrap(), Some(vec![2]));
    assert_eq!(before.metadata("k"), Some(&[2][..]));
    db.cancellation_token().reset();
    db.rollback().unwrap();
}
#[test]
fn active_writer_and_batch_snapshot_read_private_data_without_publishing_it() {
    let temp = Temp::new();
    let mut db: rusql::v2::Database = temp.db();
    let mut other = db.connect().unwrap();
    db.execute_sql("CREATE TABLE t(n INT);INSERT INTO t VALUES(1)")
        .unwrap();
    let pinned: rusql::v2::Snapshot = db.snapshot().unwrap();
    db.begin().unwrap();
    db.execute_sql("INSERT INTO t VALUES(2)").unwrap();
    let private = db.snapshot().unwrap();
    db.set_metadata("pending", vec![9]).unwrap();
    assert!(other.begin().is_err());
    assert_eq!(other.query("SELECT n FROM t").unwrap().count(), 1);
    assert!(other.metadata("pending").unwrap().is_none());
    assert_eq!(db.query("SELECT n FROM t").unwrap().count(), 2);
    let batch = private
        .query_cursor(
            "SELECT n FROM t",
            rusql::query::CursorLimits {
                batch_rows: 1,
                ..Default::default()
            },
        )
        .unwrap();
    let mut count = 0;
    for row in batch {
        count += row.unwrap().len();
    }
    assert_eq!(count, 2);
    db.rollback().unwrap();
    assert_eq!(private.query("SELECT n FROM t").unwrap().count(), 2);
    assert_eq!(pinned.query("SELECT n FROM t").unwrap().count(), 1);
    assert_eq!(db.query("SELECT n FROM t").unwrap().count(), 1);
    assert_eq!(db.snapshot().unwrap().resident_row_count(), 0);
    other.execute_sql("INSERT INTO t VALUES(3)").unwrap();
}
#[test]
fn aggregate_distinct_order_and_group_representatives_match_reference_with_tiny_runs() {
    let temp = Temp::new();
    let mut disk = temp.db();
    disk.set_spill_config(rusql::v2::spill::Config {
        run_bytes: 512,
        merge_fan_in: 2,
        ..Default::default()
    });
    let mut memory = rusql::MemoryDatabase::new();
    let schema = "CREATE TABLE t(g INT,v REAL,note TEXT)";
    disk.execute_sql(schema).unwrap();
    memory.execute_sql(schema).unwrap();
    let values = [
        Value::Real(1e16),
        Value::Real(1.0),
        Value::Real(-1e16),
        Value::Real(-0.0),
        Value::Real(0.0),
        Value::Null,
        Value::Real(f64::INFINITY),
        Value::Real(f64::NEG_INFINITY),
        Value::Real(f64::NAN),
    ];
    for i in 0..90 {
        let row = [
            Value::Integer((i % 3) as i64),
            values[i % values.len()].clone(),
            Value::Text(format!("row{i}")),
        ];
        disk.execute_params("INSERT INTO t VALUES(?,?,?)", &row)
            .unwrap();
        memory
            .execute_params("INSERT INTO t VALUES(?,?,?)", &row)
            .unwrap();
    }
    for sql in ["SELECT g,SUM(v),AVG(v),MIN(v),MAX(v),COUNT(v),COUNT(DISTINCT v) FROM t GROUP BY g ORDER BY g","SELECT SUM(DISTINCT v),AVG(DISTINCT v) FROM t","SELECT DISTINCT v,note FROM t ORDER BY note DESC LIMIT 7","WITH a AS(SELECT g,COUNT(*) AS n FROM t GROUP BY g) SELECT * FROM a ORDER BY g"] {assert_eq!(disk.execute_sql(sql).unwrap(),memory.execute_sql(sql).unwrap(),"{sql}");}
}

#[test]
fn cancelled_metadata_only_export_does_not_create_a_completed_portable_snapshot() {
    let temp = Temp::new();
    let mut db = temp.db();
    db.set_metadata("k", vec![1, 2, 3]).unwrap();
    db.cancellation_token().cancel();
    let path = temp.0.join("portable");
    assert!(
        db.export(&path).is_err(),
        "cancelled metadata-only export unexpectedly succeeded"
    );
    assert!(!path.exists(), "failed export left completed output");
}
#[test]
fn metadata_limits_apply_again_when_opening_persisted_disk_state() {
    let temp = Temp::new();
    let mut db = temp.db();
    db.set_metadata("long-key", vec![0; 64]).unwrap();
    drop(db);
    let options = rusql::DatabaseOptions {
        max_metadata_bytes: 1,
        ..Default::default()
    };
    assert!(
        Database::open_with_options(temp.0.join("db"), options).is_err(),
        "reopen bypassed configured metadata bound"
    );
}

#[test]
fn portable_export_rejects_absent_recovery_sidecar_without_poisoning_reopen() {
    let temp = Temp::new();
    let mut db = temp.db();
    db.execute_sql("CREATE TABLE t(n INT); INSERT INTO t VALUES(7)")
        .unwrap();
    let checkpoint = rusql::storage::wal::sidecar(&temp.0.join("db"), ".checkpoint");
    assert!(!checkpoint.exists());
    assert!(
        db.export(&checkpoint).is_err(),
        "portable export wrote into reserved checkpoint"
    );
    assert!(!checkpoint.exists());
    drop(db);
    let db = temp.db();
    assert_eq!(
        db.query("SELECT n FROM t")
            .unwrap()
            .next()
            .unwrap()
            .unwrap(),
        vec![Value::Integer(7)]
    );
}

#[test]
fn cli_dump_rejects_absent_recovery_sidecar_without_poisoning_reopen() {
    let temp = Temp::new();
    let path = temp.0.join("db");
    {
        let mut db = temp.db();
        db.execute_sql("CREATE TABLE t(n INT); INSERT INTO t VALUES(7)")
            .unwrap();
    }
    let checkpoint = rusql::storage::wal::sidecar(&path, ".checkpoint");
    assert!(!checkpoint.exists());
    let result = std::process::Command::new(env!("CARGO_BIN_EXE_rusql"))
        .arg(&path)
        .arg("--dump")
        .arg(&checkpoint)
        .output()
        .unwrap();
    assert!(!result.status.success(), "{result:?}");
    assert!(!checkpoint.exists());
    let db = temp.db();
    assert_eq!(
        db.query("SELECT n FROM t")
            .unwrap()
            .next()
            .unwrap()
            .unwrap(),
        vec![Value::Integer(7)]
    );
}
