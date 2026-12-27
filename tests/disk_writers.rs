use rusql::v2::ErrorKind;
use rusql::{Database, QueryResult, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "rusql-disk-writers-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn db(&self) -> PathBuf {
        self.0.join("db")
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    match db.execute_sql(sql).unwrap().pop().unwrap() {
        QueryResult::Select { rows, .. } => rows,
        other => panic!("expected SELECT, got {other:?}"),
    }
}

fn scalar(db: &mut Database, sql: &str) -> i64 {
    match rows(db, sql)[0][0] {
        Value::Integer(value) => value,
        ref other => panic!("expected integer, got {other:?}"),
    }
}

fn pragma_count(db: &mut Database) -> i64 {
    match db.execute_sql("PRAGMA active_writers").unwrap().remove(0) {
        QueryResult::Select { columns, rows } => {
            assert_eq!(columns, vec!["active_writers".to_string()]);
            assert_eq!(rows.len(), 1);
            match rows[0][0] {
                Value::Integer(value) => value,
                ref other => panic!("expected integer, got {other:?}"),
            }
        }
        other => panic!("expected SELECT, got {other:?}"),
    }
}

fn setup(path: &Path) -> Database {
    let mut db = Database::create_new_multi_writer(path).unwrap();
    db.execute_batch(
        "CREATE TABLE a(id INTEGER PRIMARY KEY, v TEXT);
         CREATE TABLE b(id INTEGER PRIMARY KEY, v TEXT);
         INSERT INTO a VALUES (1, 'a1'), (2, 'a2');
         INSERT INTO b VALUES (1, 'b1'), (2, 'b2');",
    )
    .unwrap();
    db
}

#[test]
fn disjoint_rows_and_tables_commit_concurrently() {
    let temp = Temp::new();
    let path = temp.db();
    let mut db = setup(&path);
    assert_eq!(db.active_writers(), 0);
    assert_eq!(pragma_count(&mut db), 0);
    let mut first = db.connect().unwrap();
    let mut second = db.connect().unwrap();
    first.begin().unwrap();
    second.begin().unwrap();
    assert_eq!(first.active_writers(), 2);
    assert_eq!(second.active_writers(), 2);
    assert_eq!(pragma_count(&mut first), 2);
    // Same table, disjoint rows.
    first
        .execute_sql("UPDATE a SET v = 'first' WHERE id = 1")
        .unwrap();
    second
        .execute_sql("UPDATE a SET v = 'second' WHERE id = 2")
        .unwrap();
    // A second table touched by the same transactions.
    first
        .execute_sql("INSERT INTO b VALUES (10, 'first-b')")
        .unwrap();
    second
        .execute_sql("INSERT INTO b VALUES (11, 'second-b')")
        .unwrap();
    let first_receipt = first.commit().unwrap();
    assert_eq!(first.active_writers(), 1);
    let second_receipt = second.commit().unwrap();
    assert_eq!(second.active_writers(), 0);
    assert!(second_receipt.commit_seq > first_receipt.commit_seq);
    assert_eq!(pragma_count(&mut db), 0);
    assert_eq!(
        rows(&mut db, "SELECT id, v FROM a ORDER BY id"),
        vec![
            vec![Value::Integer(1), Value::Text("first".into())],
            vec![Value::Integer(2), Value::Text("second".into())]
        ]
    );
    assert_eq!(
        rows(&mut db, "SELECT id, v FROM b ORDER BY id"),
        vec![
            vec![Value::Integer(1), Value::Text("b1".into())],
            vec![Value::Integer(2), Value::Text("b2".into())],
            vec![Value::Integer(10), Value::Text("first-b".into())],
            vec![Value::Integer(11), Value::Text("second-b".into())]
        ]
    );
    db.execute_sql("PRAGMA integrity_check").unwrap();
    drop((first, second, db));
    let mut reopened = Database::open(&path).unwrap();
    assert_eq!(
        rows(&mut reopened, "SELECT COUNT(*) FROM b"),
        vec![vec![Value::Integer(4)]]
    );
    assert_eq!(
        scalar(&mut reopened, "SELECT COUNT(*) FROM a WHERE v='second'"),
        1
    );
}

#[test]
fn overlapping_row_change_returns_typed_conflict_without_partial_commit() {
    let temp = Temp::new();
    let path = temp.db();
    let mut db = setup(&path);
    let mut first = db.connect().unwrap();
    let mut second = db.connect().unwrap();
    first.begin().unwrap();
    second.begin().unwrap();
    first
        .execute_sql("UPDATE a SET v = 'winner' WHERE id = 1")
        .unwrap();
    second
        .execute_sql("UPDATE a SET v = 'loser' WHERE id = 1")
        .unwrap();
    first.commit().unwrap();
    let error = second.commit().unwrap_err();
    assert_eq!(error.kind, ErrorKind::RetryConflict);
    assert!(error.tx_id.is_some());
    assert!(error.message.contains("write conflict"), "{error}");
    // Conflict publishes nothing and leaves the transaction active.
    assert!(second.in_transaction());
    assert_eq!(second.active_writers(), 1);
    second.rollback().unwrap();
    assert_eq!(second.active_writers(), 0);
    assert_eq!(
        rows(&mut db, "SELECT v FROM a WHERE id = 1"),
        vec![vec![Value::Text("winner".into())]]
    );
    // A retry on a fresh snapshot works.
    second.begin().unwrap();
    second
        .execute_sql("UPDATE a SET v = 'retried' WHERE id = 1")
        .unwrap();
    second.commit().unwrap();
    assert_eq!(
        rows(&mut db, "SELECT v FROM a WHERE id = 1"),
        vec![vec![Value::Text("retried".into())]]
    );
}

#[test]
fn overlapping_insert_and_unique_value_conflicts_are_typed() {
    let temp = Temp::new();
    let path = temp.db();
    let mut db = Database::create_new_multi_writer(&path).unwrap();
    db.execute_batch("CREATE TABLE u(k INTEGER PRIMARY KEY, v TEXT UNIQUE)")
        .unwrap();
    let mut first = db.connect().unwrap();
    let mut second = db.connect().unwrap();
    first.begin().unwrap();
    second.begin().unwrap();
    first
        .execute_sql("INSERT INTO u VALUES (1, 'same')")
        .unwrap();
    second
        .execute_sql("INSERT INTO u VALUES (2, 'same')")
        .unwrap();
    first.commit().unwrap();
    let error = second.commit().unwrap_err();
    assert_eq!(error.kind, ErrorKind::RetryConflict);
    assert!(error.tx_id.is_some());
    second.rollback().unwrap();
    assert_eq!(
        rows(&mut db, "SELECT k, v FROM u"),
        vec![vec![Value::Integer(1), Value::Text("same".into())]]
    );
}

#[test]
fn disjoint_schema_changes_merge_or_conflict_cleanly() {
    let temp = Temp::new();
    let path = temp.db();
    let mut db = Database::create_new_multi_writer(&path).unwrap();
    let mut first = db.connect().unwrap();
    let mut second = db.connect().unwrap();
    first.begin().unwrap();
    second.begin().unwrap();
    first.execute_sql("CREATE TABLE c1(x INTEGER)").unwrap();
    second.execute_sql("CREATE TABLE c2(y INTEGER)").unwrap();
    first.commit().unwrap();
    second.commit().unwrap();
    assert_eq!(rows(&mut db, "SELECT x FROM c1"), Vec::<Vec<Value>>::new());
    assert_eq!(rows(&mut db, "SELECT y FROM c2"), Vec::<Vec<Value>>::new());
}

#[test]
fn single_writer_default_and_explicit_lease_remain_available() {
    let temp = Temp::new();
    let single_path = temp.0.join("single");
    {
        let db = Database::open(&single_path).unwrap();
        let mut first = db.connect().unwrap();
        let mut second = db.connect().unwrap();
        first.begin().unwrap();
        assert_eq!(db.active_writers(), 1);
        assert_eq!(second.begin().unwrap_err().kind, ErrorKind::Busy);
        first.rollback().unwrap();
        second.begin().unwrap();
        assert_eq!(db.active_writers(), 1);
        second.rollback().unwrap();
    }
    let path = temp.db();
    let db = setup(&path);
    let mut lease = db.connect().unwrap();
    let mut other = db.connect().unwrap();
    lease.begin_single_writer().unwrap();
    assert_eq!(db.active_writers(), 1);
    let error = other.begin().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Busy);
    lease.rollback().unwrap();
    assert_eq!(db.active_writers(), 0);
    other.begin().unwrap();
    assert_eq!(db.active_writers(), 1);
    // While a normal multi-writer transaction is active the lease is Busy.
    let error = lease.begin_single_writer().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Busy);
    other.rollback().unwrap();
    lease.begin_single_writer().unwrap();
    lease.commit().unwrap();
    assert_eq!(db.active_writers(), 0);
}

#[test]
fn snapshot_isolation_holds_across_rebased_commits() {
    let temp = Temp::new();
    let path = temp.db();
    let mut db = setup(&path);
    let before = db.snapshot().unwrap();
    let before_seq = before.commit_seq();
    let mut first = db.connect().unwrap();
    let mut second = db.connect().unwrap();
    first.begin().unwrap();
    second.begin().unwrap();
    first
        .execute_sql("UPDATE a SET v = 'one' WHERE id = 1")
        .unwrap();
    second
        .execute_sql("UPDATE a SET v = 'two' WHERE id = 2")
        .unwrap();
    first.commit().unwrap();
    second.commit().unwrap();
    assert!(db.snapshot().unwrap().commit_seq() > before_seq);
    assert_eq!(
        match before
            .execute_sql("SELECT id, v FROM a ORDER BY id")
            .unwrap()
            .remove(0)
        {
            QueryResult::Select { rows, .. } => rows,
            other => panic!("expected SELECT, got {other:?}"),
        },
        vec![
            vec![Value::Integer(1), Value::Text("a1".into())],
            vec![Value::Integer(2), Value::Text("a2".into())]
        ]
    );
    assert_eq!(
        rows(&mut db, "SELECT id, v FROM a ORDER BY id"),
        vec![
            vec![Value::Integer(1), Value::Text("one".into())],
            vec![Value::Integer(2), Value::Text("two".into())]
        ]
    );
}

#[test]
fn checkpoint_rejects_active_writers_and_succeeds_after_commit() {
    let temp = Temp::new();
    let path = temp.db();
    let db = setup(&path);
    let mut writer = db.connect().unwrap();
    writer.begin().unwrap();
    writer
        .execute_sql("UPDATE b SET v = 'pending' WHERE id = 1")
        .unwrap();
    assert_eq!(db.checkpoint().unwrap_err().kind, ErrorKind::Busy);
    writer.commit().unwrap();
    db.checkpoint().unwrap();
    drop((writer, db));
    let mut reopened = Database::open(&path).unwrap();
    assert_eq!(
        rows(&mut reopened, "SELECT v FROM b WHERE id = 1"),
        vec![vec![Value::Text("pending".into())]]
    );
    assert_eq!(reopened.active_writers(), 0);
}

#[test]
fn lone_rebased_commit_reclaims_its_replaced_pages() {
    let temp = Temp::new();
    let path = temp.db();
    drop(setup(&path));
    // Reopen so the free list starts empty.
    let db = Database::open_multi_writer(&path).unwrap();
    let mut first = db.connect().unwrap();
    let mut second = db.connect().unwrap();
    second.begin().unwrap();
    first.begin().unwrap();
    first
        .execute_sql("UPDATE a SET v = 'first' WHERE id = 1")
        .unwrap();
    first.commit().unwrap();
    // The second connection was still active, so `first` could not reclaim.
    assert_eq!(db.resource_stats().free_pages, 0);
    second
        .execute_sql("UPDATE b SET v = 'second' WHERE id = 1")
        .unwrap();
    // `second` is now the only active writer; its rebased commit can return
    // the pages it replaced to the free list.
    second.commit().unwrap();
    assert!(db.resource_stats().free_pages > 0);
    drop((first, second, db));
    let mut reopened = Database::open(&path).unwrap();
    assert_eq!(
        rows(&mut reopened, "SELECT v FROM a WHERE id = 1"),
        vec![vec![Value::Text("first".into())]]
    );
    assert_eq!(
        rows(&mut reopened, "SELECT v FROM b WHERE id = 1"),
        vec![vec![Value::Text("second".into())]]
    );
}

#[test]
fn group_commit_coalesces_wal_syncs_across_connections() {
    use rusql::storage::wal::WalBarrier;
    use std::sync::{atomic::AtomicUsize, Arc};
    let temp = Temp::new();
    let path = temp.db();
    let mut db = setup(&path);
    let mut first = db.connect().unwrap();
    let mut second = db.connect().unwrap();
    first.begin().unwrap();
    second.begin().unwrap();
    first
        .execute_sql("UPDATE a SET v = 'g1' WHERE id = 1")
        .unwrap();
    second
        .execute_sql("UPDATE b SET v = 'g2' WHERE id = 1")
        .unwrap();
    let syncs = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&syncs);
    db.set_storage_observer(Some(Arc::new(move |barrier| {
        if barrier == WalBarrier::AfterSync {
            counter.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    })))
    .unwrap();
    let receipts = Database::commit_group(&mut [&mut first, &mut second]).unwrap();
    assert_eq!(receipts.len(), 2);
    assert_eq!(syncs.load(Ordering::SeqCst), 1, "one group WAL sync");
    drop((first, second));
    let mut reader = db.connect().unwrap();
    assert_eq!(
        rows(&mut reader, "SELECT v FROM a WHERE id = 1"),
        vec![vec![Value::Text("g1".into())]]
    );
    assert_eq!(
        rows(&mut reader, "SELECT v FROM b WHERE id = 1"),
        vec![vec![Value::Text("g2".into())]]
    );
}

#[test]
fn active_writers_pragma_is_read_only_and_available_in_other_engines() {
    let temp = Temp::new();
    let path = temp.db();
    let mut db = setup(&path);
    assert!(db.execute_sql("PRAGMA active_writers(1)").is_err());
    assert_eq!(pragma_count(&mut db), 0);
    let mut legacy = rusql::MemoryDatabase::new();
    let result = legacy.execute_sql("PRAGMA active_writers").unwrap();
    assert_eq!(
        result,
        vec![QueryResult::Select {
            columns: vec!["active_writers".into()],
            rows: vec![vec![Value::Integer(0)]],
        }]
    );
}
