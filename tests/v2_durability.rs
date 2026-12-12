// Durable storage currently requires directory sync support on Unix.
#![cfg(unix)]

use rusql::{
    v2::{ErrorKind, MemoryDatabase as Database, Options},
    QueryResult, Value,
};
use std::{
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};
static SEQ: AtomicU64 = AtomicU64::new(0);
struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "rusql-v2-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn file(&self) -> PathBuf {
        self.0.join("db")
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn count(db: &mut Database) -> i64 {
    match db
        .execute_sql("SELECT COUNT(*) FROM renamed")
        .unwrap()
        .pop()
        .unwrap()
    {
        QueryResult::Select { rows, .. } => rows[0][0].as_i64().unwrap(),
        _ => panic!(),
    }
}

#[test]
fn wal_recovery_checkpoint_and_stable_identities_roundtrip() {
    let temp = Temp::new();
    let path = temp.file();
    let mut db = Database::open(&path).unwrap();
    db.execute_atomic("CREATE TABLE t (id INTEGER PRIMARY KEY, value BLOB, extra TEXT DEFAULT 'x'); INSERT INTO t (id, value) VALUES (1, X'00FF'), (2, X'AB'); ALTER TABLE t RENAME TO renamed; ALTER TABLE renamed RENAME COLUMN extra TO text").unwrap();
    let original = db.snapshot().unwrap();
    let table = original.table_id("renamed").unwrap();
    let column = original.column_id("renamed", "text").unwrap();
    let ids = original.row_ids("renamed").unwrap();
    let receipt = {
        db.begin().unwrap();
        db.execute_sql("UPDATE renamed SET id = id + 10; DELETE FROM renamed WHERE id = 11")
            .unwrap();
        db.set_metadata("outbox", vec![0, 1, 255]).unwrap();
        db.commit().unwrap()
    };
    assert!(receipt.durable_lsn > 0);
    assert!(receipt.commit_seq > original.commit_seq());
    db.checkpoint().unwrap();
    db.execute_sql("INSERT INTO renamed VALUES (20, X'10', 'y')")
        .unwrap();
    // Reader pins do not hold the on-disk writer lock alive after all database
    // connections close; immutable bytes already belong to the snapshot.
    drop(db);
    let mut db = Database::open(&path).unwrap();
    let recovered = db.snapshot().unwrap();
    assert_eq!(recovered.table_id("renamed").unwrap(), table);
    assert_eq!(recovered.column_id("renamed", "text").unwrap(), column);
    assert_eq!(recovered.row_ids("renamed").unwrap()[0], ids[1]);
    assert!(recovered.row_ids("renamed").unwrap()[1] > ids[1]);
    assert_eq!(db.metadata("outbox").unwrap(), Some(vec![0, 1, 255]));
    assert_eq!(count(&mut db), 2);
    db.checkpoint().unwrap();
    drop(db);
    assert_eq!(count(&mut Database::open(&path).unwrap()), 2);
}

#[test]
fn metadata_and_sql_are_private_atomic_and_bounded() {
    let temp = Temp::new();
    let path = temp.file();
    let mut db = Database::open_with_options(
        &path,
        Options {
            max_metadata_bytes: 8,
            ..Options::default()
        },
    )
    .unwrap();
    db.execute_sql("CREATE TABLE renamed (id INTEGER)").unwrap();
    let reader = db.connect();
    db.begin().unwrap();
    db.execute_sql("INSERT INTO renamed VALUES (1)").unwrap();
    db.set_metadata("k", vec![1, 2]).unwrap();
    assert_eq!(reader.metadata("k").unwrap(), None);
    assert_eq!(db.metadata("k").unwrap(), Some(vec![1, 2]));
    assert_eq!(
        db.set_metadata("k", vec![0; 8]).unwrap_err().kind,
        ErrorKind::ResourceLimit
    );
    assert_eq!(db.metadata("k").unwrap(), Some(vec![1, 2]));
    db.rollback().unwrap();
    assert_eq!(count(&mut db), 0);
    db.begin().unwrap();
    db.set_metadata("k", vec![7]).unwrap();
    db.execute_sql("INSERT INTO renamed VALUES (2)").unwrap();
    db.commit().unwrap();
    drop(reader);
    drop(db);
    let mut db = Database::open(&path).unwrap();
    assert_eq!(db.metadata("k").unwrap(), Some(vec![7]));
    assert_eq!(count(&mut db), 1);
    db.remove_metadata("k").unwrap();
    drop(db);
    assert_eq!(Database::open(&path).unwrap().metadata("k").unwrap(), None);
}

#[test]
fn file_is_exclusively_owned_and_wrong_formats_are_preserved() {
    let temp = Temp::new();
    let path = temp.file();
    let db = Database::open(&path).unwrap();
    assert!(Database::open(&path).is_err());
    let conn = db.connect();
    drop(db);
    assert!(Database::open(&path).is_err());
    drop(conn);
    assert!(Database::open(&path).is_ok());
    let legacy = temp.0.join("legacy");
    let bytes = b"RUSQL\n";
    std::fs::write(&legacy, bytes).unwrap();
    assert!(Database::open(&legacy).is_err());
    assert_eq!(std::fs::read(&legacy).unwrap(), bytes);
}

#[test]
fn row_update_wal_size_does_not_scale_with_untouched_payload() {
    let temp = Temp::new();
    let path = temp.file();
    let mut db = Database::open(&path).unwrap();
    db.execute_sql("CREATE TABLE renamed (id INTEGER PRIMARY KEY, payload TEXT)")
        .unwrap();
    for i in 0..8 {
        db.execute_params(
            "INSERT INTO renamed VALUES (?, ?)",
            &[Value::Integer(i), Value::Text("x".repeat(16_384))],
        )
        .unwrap();
    }
    let before = std::fs::metadata(&path).unwrap().len();
    db.execute_sql("UPDATE renamed SET payload = 'small' WHERE id = 0")
        .unwrap();
    let growth = std::fs::metadata(&path).unwrap().len() - before;
    assert!(growth < 2048, "small update wrote {growth} bytes");
    drop(db);
    let mut db = Database::open(&path).unwrap();
    assert_eq!(count(&mut db), 8);
}

#[test]
fn payload_limit_failure_remains_retryable_and_unpublished() {
    let temp = Temp::new();
    let path = temp.file();
    let mut db = Database::open_with_options(
        &path,
        Options {
            max_wal_payload_bytes: 1024,
            ..Options::default()
        },
    )
    .unwrap();
    db.execute_sql("CREATE TABLE renamed (id INTEGER, payload TEXT)")
        .unwrap();
    db.begin().unwrap();
    db.execute_params(
        "INSERT INTO renamed VALUES (?, ?)",
        &[Value::Integer(1), Value::Text("x".repeat(2048))],
    )
    .unwrap();
    let err = db.commit().unwrap_err();
    assert_eq!(err.kind, ErrorKind::ResourceLimit);
    assert!(err.tx_id.is_some());
    assert!(db.in_transaction());
    let mut reader = db.connect();
    assert_eq!(count(&mut reader), 0);
    db.execute_sql("UPDATE renamed SET payload = 'small'")
        .unwrap();
    db.commit().unwrap();
    assert_eq!(count(&mut reader), 1);
}

#[test]
fn prewrite_failure_is_retryable_and_unknown_commit_fences_until_reopen() {
    use rusql::storage::wal::WalBarrier;
    use std::sync::Arc;
    let temp = Temp::new();
    let path = temp.file();
    let mut db = Database::open(&path).unwrap();
    db.execute_sql("CREATE TABLE renamed (id INTEGER)").unwrap();
    db.set_storage_observer(Some(Arc::new(|barrier| {
        if barrier == WalBarrier::BeforeWrite {
            Err(std::io::Error::other("prewrite failure"))
        } else {
            Ok(())
        }
    })))
    .unwrap();
    db.begin().unwrap();
    db.execute_sql("INSERT INTO renamed VALUES (1)").unwrap();
    let error = db.commit().unwrap_err();
    assert_eq!(error.kind, ErrorKind::NotCommitted);
    assert!(db.in_transaction());
    db.set_storage_observer(None).unwrap();
    db.commit().unwrap();
    db.set_storage_observer(Some(Arc::new(|barrier| {
        if barrier == WalBarrier::AfterSync {
            Err(std::io::Error::other("lost acknowledgement"))
        } else {
            Ok(())
        }
    })))
    .unwrap();
    let mut reader = db.connect();
    db.begin().unwrap();
    db.execute_sql("INSERT INTO renamed VALUES (2)").unwrap();
    let error = db.commit().unwrap_err();
    assert_eq!(error.kind, ErrorKind::OutcomeUnknown);
    assert!(error.tx_id.is_some());
    assert_eq!(count(&mut reader), 1);
    db.rollback().unwrap();
    assert_eq!(
        db.execute_sql("INSERT INTO renamed VALUES (3)")
            .unwrap_err()
            .kind,
        ErrorKind::OutcomeUnknown
    );
    drop(reader);
    drop(db);
    let mut db = Database::open(&path).unwrap();
    assert_eq!(count(&mut db), 2);
    db.execute_sql("INSERT INTO renamed VALUES (3)").unwrap();
    assert_eq!(count(&mut db), 3);
}

#[test]
fn offline_legacy_import_preserves_values_schema_source_and_rejects_existing_target() {
    let temp = Temp::new();
    let source = temp.0.join("source");
    let target = temp.0.join("target");
    {
        let mut db = rusql::MemoryDatabase::open(&source).unwrap();
        db.execute_atomic("CREATE TABLE renamed (id INTEGER PRIMARY KEY, payload BLOB DEFAULT X'00'); INSERT INTO renamed VALUES (1, X'00FF'); CREATE INDEX payload_index ON renamed (payload)").unwrap();
    }
    let source_bytes = std::fs::read(&source).unwrap();
    let mut db = Database::import_legacy(&source, &target).unwrap();
    assert_eq!(count(&mut db), 1);
    let id = db.snapshot().unwrap().row_ids("renamed").unwrap();
    drop(db);
    let db = Database::open(&target).unwrap();
    assert_eq!(db.snapshot().unwrap().row_ids("renamed").unwrap(), id);
    drop(db);
    assert_eq!(std::fs::read(&source).unwrap(), source_bytes);
    let target_bytes = std::fs::read(&target).unwrap();
    assert!(Database::import_legacy(&source, &target).is_err());
    assert_eq!(std::fs::read(&target).unwrap(), target_bytes);
}

#[test]
fn cumulative_wal_budget_checkpoints_committed_state_before_next_append() {
    let temp = Temp::new();
    let path = temp.file();
    let mut db = Database::open_with_options(
        &path,
        Options {
            max_wal_payload_bytes: 16 * 1024,
            ..Options::default()
        },
    )
    .unwrap();
    for i in 0..150u8 {
        db.set_metadata("bounded", vec![i; 8 * 1024]).unwrap();
    }
    assert!(std::fs::metadata(rusql::storage::wal::sidecar(&path, ".checkpoint")).is_ok());
    assert!(std::fs::metadata(&path).unwrap().len() < 1024 * 1024);
    drop(db);
    assert_eq!(
        Database::open(&path).unwrap().metadata("bounded").unwrap(),
        Some(vec![149; 8 * 1024])
    );
}

#[test]
fn add_drop_columns_and_delete_duplicate_rows_recover_by_identity() {
    let temp = Temp::new();
    let path = temp.file();
    let mut db = Database::open(&path).unwrap();
    db.execute_atomic(
        "CREATE TABLE t (v INTEGER, extra TEXT); INSERT INTO t VALUES (1, 'a'), (1, 'b'), (2, 'c')",
    )
    .unwrap();
    let original = db.snapshot().unwrap().row_ids("t").unwrap();
    let column = db.snapshot().unwrap().column_id("t", "v").unwrap();
    db.execute_atomic("DELETE FROM t WHERE extra = 'a'; ALTER TABLE t DROP COLUMN extra; ALTER TABLE t ADD COLUMN added BLOB DEFAULT X'00FF'; UPDATE t SET v=1").unwrap();
    drop(db);
    let db = Database::open(&path).unwrap();
    let snapshot = db.snapshot().unwrap();
    assert_eq!(snapshot.row_ids("t").unwrap(), original[1..]);
    assert_eq!(snapshot.column_id("t", "v").unwrap(), column);
    match &snapshot.execute_sql("SELECT * FROM t").unwrap()[0] {
        QueryResult::Select { rows, .. } => assert_eq!(
            rows,
            &vec![vec![Value::Integer(1), Value::Blob(vec![0, 255])]; 2]
        ),
        _ => panic!(),
    }
}

#[test]
fn current_constraints_survive_wal_checkpoint_and_legacy_csv_migration() {
    let temp = Temp::new();
    let legacy = temp.0.join("legacy");
    {
        let mut db = rusql::MemoryDatabase::open(&legacy).unwrap();
        db.execute_atomic("CREATE TABLE p(a INTEGER, b INTEGER, PRIMARY KEY(a,b)); CREATE TABLE c(a INTEGER, b INTEGER, n INTEGER CHECK(n > 0), FOREIGN KEY(a,b) REFERENCES p(a,b) ON UPDATE CASCADE ON DELETE CASCADE); INSERT INTO p VALUES(1,2)").unwrap();
        db.import_csv("c", "a,b,n\n1,2,7\n").unwrap();
    }
    let path = temp.file();
    let mut db = Database::import_legacy(&legacy, &path).unwrap();
    let before = db.snapshot().unwrap().row_ids("c").unwrap();
    db.execute_sql("UPDATE p SET a = 3").unwrap();
    drop(db);
    let mut db = Database::open(&path).unwrap();
    assert_eq!(db.snapshot().unwrap().row_ids("c").unwrap(), before);
    assert!(db.execute_sql("INSERT INTO c VALUES(3,2,0)").is_err());
    assert!(db.execute_sql("INSERT INTO c VALUES(9,9,1)").is_err());
    assert!(db.execute_sql("INSERT INTO p VALUES(3,2)").is_err());
    db.checkpoint().unwrap();
    drop(db);
    let mut db = Database::open(&path).unwrap();
    assert!(db.execute_sql("INSERT INTO c VALUES(3,2,0)").is_err());
    db.execute_sql("DELETE FROM p WHERE a = 3").unwrap();
    assert!(db.snapshot().unwrap().row_ids("c").unwrap().is_empty());
    let exported = temp.0.join("exported");
    db.export_legacy(&exported).unwrap();
    drop(db);
    let mut db = rusql::MemoryDatabase::open(&exported).unwrap();
    assert!(db.execute_sql("INSERT INTO c VALUES(9,9,1)").is_err());
}

#[test]
fn real_representation_changes_survive_wal_and_checkpoint() {
    fn bits(db: &mut Database) -> Vec<u64> {
        match db
            .execute_sql("SELECT n FROM t ORDER BY id")
            .unwrap()
            .pop()
            .unwrap()
        {
            QueryResult::Select { rows, .. } => rows
                .into_iter()
                .map(|row| {
                    let Value::Real(n) = row[0] else {
                        panic!("REAL expected")
                    };
                    n.to_bits()
                })
                .collect(),
            _ => panic!("SELECT expected"),
        }
    }
    let temp = Temp::new();
    let path = temp.file();
    let mut db = Database::open(&path).unwrap();
    db.execute_sql("CREATE TABLE t(id INTEGER PRIMARY KEY, n REAL DEFAULT -0.0); INSERT INTO t(id) VALUES(1),(2)").unwrap();
    let nan = 0x7ff8_0000_0000_0001;
    db.execute_params(
        "UPDATE t SET n = ? WHERE id = 2",
        &[Value::Real(f64::from_bits(nan))],
    )
    .unwrap();
    db.execute_sql("UPDATE t SET n = 0.0 WHERE id = 1").unwrap();
    assert_eq!(bits(&mut db), vec![0, nan]);
    drop(db);
    let mut db = Database::open(&path).unwrap();
    assert_eq!(bits(&mut db), vec![0, nan]);
    let next_nan = nan + 7;
    db.execute_params(
        "UPDATE t SET n = ? WHERE id = 2",
        &[Value::Real(f64::from_bits(next_nan))],
    )
    .unwrap();
    db.checkpoint().unwrap();
    drop(db);
    let mut db = Database::open(&path).unwrap();
    assert_eq!(bits(&mut db), vec![0, next_nan]);
    db.execute_sql("INSERT INTO t(id) VALUES(3)").unwrap();
    assert_eq!(bits(&mut db), vec![0, next_nan, (-0.0f64).to_bits()]);
}
