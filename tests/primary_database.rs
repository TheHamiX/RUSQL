#![cfg(unix)]

use rusql::{Database, DatabaseOptions, DatabaseResult, DiskDatabase, QueryResult, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rusql-primary-db-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn root_database_is_disk_authoritative_and_reopens_prepared_results() -> DatabaseResult<()> {
    let temp = Temp::new();
    let path = temp.0.join("db");
    let mut db: DiskDatabase = Database::open_with_options(&path, DatabaseOptions::default())?;
    db.execute_atomic(
        "CREATE TABLE t(id INT PRIMARY KEY,payload BLOB); INSERT INTO t VALUES(1,X'00FF')",
    )?;
    let before = db.snapshot()?;
    assert_eq!(before.resident_row_count(), 0);
    let statement = db.prepare("SELECT payload FROM t WHERE id=:id")?;
    let mut cursor = db.query_prepared_named(&statement, &[(":id", Value::Integer(1))])?;
    assert_eq!(cursor.columns(), ["payload"]);
    assert_eq!(
        cursor.next().transpose()?,
        Some(vec![Value::Blob(vec![0, 255])])
    );
    assert!(cursor.next().is_none());
    drop(cursor);
    db.execute_named(
        "UPDATE t SET payload=:payload WHERE id=:id",
        &[
            (":payload", Value::Blob(vec![42])),
            (":id", Value::Integer(1)),
        ],
    )?;
    assert_eq!(
        before.execute_prepared(&statement, &[Value::Integer(1)])?,
        QueryResult::Select {
            columns: vec!["payload".into()],
            rows: vec![vec![Value::Blob(vec![0, 255])]]
        }
    );
    drop(before);
    db.checkpoint()?;
    drop(db);
    let mut reopened = Database::open(&path)?;
    assert_eq!(reopened.snapshot()?.resident_row_count(), 0);
    assert_eq!(
        reopened
            .query_params("SELECT payload FROM t WHERE id=?", &[Value::Integer(1)])?
            .collect::<rusql::Result<Vec<_>>>()?,
        vec![vec![Value::Blob(vec![42])]]
    );
    assert_eq!(
        reopened.execute_prepared(&statement, &[Value::Integer(1)])?,
        QueryResult::Select {
            columns: vec!["payload".into()],
            rows: vec![vec![Value::Blob(vec![42])]]
        }
    );
    Ok(())
}

#[test]
fn memory_engine_is_explicitly_available_for_oracle_and_ephemeral_use() {
    let mut db = rusql::MemoryDatabase::new();
    assert_eq!(
        db.execute_sql("SELECT 7").unwrap(),
        vec![QueryResult::Select {
            columns: vec!["7".into()],
            rows: vec![vec![Value::Integer(7)]]
        }]
    );
}
