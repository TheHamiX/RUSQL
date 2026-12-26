//! MVCC visibility, retention and differential coverage for the disk engine.
use rusql::storage::pager::PagerOptions;
use rusql::v2::disk_store::DiskStore;
use rusql::{v2, Database, QueryResult, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

struct Temp(PathBuf);
impl Temp {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "rusql-mvcc-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn db(&self) -> PathBuf {
        self.0.join("mvcc.db")
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn select_rows(results: Vec<QueryResult>) -> Vec<Vec<Value>> {
    let QueryResult::Select { rows, .. } = results.into_iter().last().expect("one result") else {
        panic!("expected SELECT rows");
    };
    rows
}

fn disk_rows(db: &Database, sql: &str) -> Vec<Vec<Value>> {
    db.query(sql).unwrap().map(|row| row.unwrap()).collect()
}

fn disk_exec_rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    select_rows(db.execute_sql(sql).unwrap())
}

fn legacy_rows(db: &mut rusql::MemoryDatabase, sql: &str) -> Vec<Vec<Value>> {
    select_rows(db.execute_sql(sql).unwrap())
}

fn memory_rows(db: &mut v2::MemoryDatabase, sql: &str) -> Vec<Vec<Value>> {
    select_rows(db.execute_sql(sql).unwrap())
}

fn disk_snapshot_rows(snapshot: &v2::Snapshot, sql: &str) -> Vec<Vec<Value>> {
    select_rows(snapshot.execute_sql(sql).unwrap())
}

fn memory_snapshot_rows(snapshot: &v2::MemorySnapshot, sql: &str) -> Vec<Vec<Value>> {
    select_rows(snapshot.execute_sql(sql).unwrap())
}

fn assert_disk_matches(db: &Database, reference: &mut v2::MemoryDatabase, queries: &[&str]) {
    for sql in queries {
        assert_eq!(disk_rows(db, sql), memory_rows(reference, sql), "{sql}");
    }
}

fn assert_pinned_matches(disk: &v2::Snapshot, reference: &v2::MemorySnapshot, queries: &[&str]) {
    for sql in queries {
        assert_eq!(
            disk_snapshot_rows(disk, sql),
            memory_snapshot_rows(reference, sql),
            "pinned: {sql}"
        );
    }
}

const QUERIES: &[&str] = &[
    "SELECT id, v, label FROM t ORDER BY id",
    "SELECT id FROM t WHERE v >= 20 ORDER BY id",
    "SELECT COUNT(*), SUM(v) FROM t",
];

#[test]
fn long_lived_reader_keeps_fixed_snapshot_across_update_delete_chains() {
    let temp = Temp::new("reader");
    let path = temp.db();
    let mut db = Database::open(&path).unwrap();
    db.execute_atomic(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER, label TEXT);
         CREATE INDEX t_v ON t(v);
         INSERT INTO t VALUES (1,10,'one'),(2,20,'two'),(3,30,'three')",
    )
    .unwrap();
    let old = db.snapshot().unwrap();
    let old_seq = old.commit_seq();
    assert_eq!(db.oldest_pinned_commit_seq().unwrap(), Some(old_seq));
    assert_eq!(
        disk_snapshot_rows(&old, "SELECT COUNT(*) FROM t"),
        vec![vec![Value::Integer(3)]]
    );

    db.execute_sql("UPDATE t SET v=11,label='one-1' WHERE id=1")
        .unwrap();
    db.execute_sql("UPDATE t SET v=12 WHERE id=1").unwrap();
    db.execute_sql("DELETE FROM t WHERE id=2").unwrap();
    db.execute_sql("INSERT INTO t VALUES (4,40,'four')")
        .unwrap();
    db.execute_sql("UPDATE t SET v=31 WHERE id=3").unwrap();
    db.execute_sql("DELETE FROM t WHERE id=3").unwrap();
    db.execute_sql("INSERT INTO t VALUES (3,33,'three-new')")
        .unwrap();
    db.execute_sql("DELETE FROM t WHERE id=4").unwrap();
    db.execute_sql("INSERT INTO t VALUES (5,50,'five')")
        .unwrap();
    assert_eq!(db.oldest_pinned_commit_seq().unwrap(), Some(old_seq));
    assert_eq!(
        disk_snapshot_rows(&old, "SELECT id, v, label FROM t ORDER BY id"),
        vec![
            vec![
                Value::Integer(1),
                Value::Integer(10),
                Value::Text("one".into())
            ],
            vec![
                Value::Integer(2),
                Value::Integer(20),
                Value::Text("two".into())
            ],
            vec![
                Value::Integer(3),
                Value::Integer(30),
                Value::Text("three".into())
            ],
        ]
    );
    assert_eq!(
        disk_snapshot_rows(&old, "SELECT id FROM t WHERE v=20 ORDER BY id"),
        vec![vec![Value::Integer(2)]]
    );
    assert_eq!(
        disk_snapshot_rows(&old, "SELECT id FROM t WHERE v>=10 ORDER BY id"),
        vec![
            vec![Value::Integer(1)],
            vec![Value::Integer(2)],
            vec![Value::Integer(3)]
        ]
    );
    assert_eq!(
        disk_rows(&db, "SELECT id, v, label FROM t ORDER BY id"),
        vec![
            vec![
                Value::Integer(1),
                Value::Integer(12),
                Value::Text("one-1".into())
            ],
            vec![
                Value::Integer(3),
                Value::Integer(33),
                Value::Text("three-new".into())
            ],
            vec![
                Value::Integer(5),
                Value::Integer(50),
                Value::Text("five".into())
            ],
        ]
    );
    assert!(disk_rows(&db, "SELECT id FROM t WHERE v=20").is_empty());
    assert_eq!(
        disk_rows(&db, "SELECT id FROM t WHERE v>=20 ORDER BY id"),
        vec![vec![Value::Integer(3)], vec![Value::Integer(5)]]
    );
    drop(old);
    assert_eq!(db.oldest_pinned_commit_seq().unwrap(), None);
    // A later commit prunes history no live snapshot can reach.
    db.execute_sql("UPDATE t SET v=13 WHERE id=1").unwrap();
    db.execute_sql("PRAGMA integrity_check").unwrap();
    let report = db.verify_storage().unwrap();
    assert!(report.is_ok(), "{}", report.render());
    drop(db);
    let store = DiskStore::open(&path, PagerOptions::default()).unwrap();
    let snapshot = store.snapshot();
    for area in [1i64, 2] {
        for item in snapshot.scan(
            Some(vec![Value::Integer(area)]),
            Some(vec![Value::Integer(area + 1)]),
        ) {
            let (key, value) = item.unwrap();
            assert!(!key.is_empty());
            assert_eq!(&value[..4], b"MVC1", "area {area}");
            let count = u32::from_le_bytes(value[4..8].try_into().unwrap());
            assert_eq!(count, 1, "stale version retained for area {area}");
        }
    }
    drop((snapshot, store));
    let db = Database::open(&path).unwrap();
    assert_eq!(
        disk_rows(&db, "SELECT id, v FROM t ORDER BY id"),
        vec![
            vec![Value::Integer(1), Value::Integer(13)],
            vec![Value::Integer(3), Value::Integer(33)],
            vec![Value::Integer(5), Value::Integer(50)],
        ]
    );
}

#[test]
fn rollback_checkpoint_reopen_and_pinned_views_survive() {
    let temp = Temp::new("rollback");
    let path = temp.db();
    let mut db = Database::open(&path).unwrap();
    db.execute_atomic(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER);
         INSERT INTO t VALUES (1,10),(2,20)",
    )
    .unwrap();
    let old = db.snapshot().unwrap();
    let seq = old.commit_seq();
    db.begin().unwrap();
    db.execute_sql("UPDATE t SET v=11 WHERE id=1").unwrap();
    db.execute_sql("DELETE FROM t WHERE id=2").unwrap();
    db.execute_sql("INSERT INTO t VALUES (3,30)").unwrap();
    assert_eq!(
        disk_rows(&db, "SELECT id, v FROM t ORDER BY id"),
        vec![
            vec![Value::Integer(1), Value::Integer(11)],
            vec![Value::Integer(3), Value::Integer(30)],
        ]
    );
    assert_eq!(
        disk_snapshot_rows(&old, "SELECT id, v FROM t ORDER BY id"),
        vec![
            vec![Value::Integer(1), Value::Integer(10)],
            vec![Value::Integer(2), Value::Integer(20)],
        ]
    );
    db.rollback().unwrap();
    assert_eq!(db.snapshot().unwrap().commit_seq(), seq);
    assert_eq!(
        disk_rows(&db, "SELECT id, v FROM t ORDER BY id"),
        vec![
            vec![Value::Integer(1), Value::Integer(10)],
            vec![Value::Integer(2), Value::Integer(20)],
        ]
    );
    db.begin().unwrap();
    db.execute_sql("UPDATE t SET v=12 WHERE id=1").unwrap();
    db.execute_sql("INSERT INTO t VALUES (4,40)").unwrap();
    db.commit().unwrap();
    db.checkpoint().unwrap();
    assert_eq!(
        disk_snapshot_rows(&old, "SELECT id, v FROM t ORDER BY id"),
        vec![
            vec![Value::Integer(1), Value::Integer(10)],
            vec![Value::Integer(2), Value::Integer(20)],
        ]
    );
    assert_eq!(
        disk_rows(&db, "SELECT id, v FROM t ORDER BY id"),
        vec![
            vec![Value::Integer(1), Value::Integer(12)],
            vec![Value::Integer(2), Value::Integer(20)],
            vec![Value::Integer(4), Value::Integer(40)],
        ]
    );
    drop((old, db));
    let mut db = Database::open(&path).unwrap();
    assert_eq!(
        disk_rows(&db, "SELECT id, v FROM t ORDER BY id"),
        vec![
            vec![Value::Integer(1), Value::Integer(12)],
            vec![Value::Integer(2), Value::Integer(20)],
            vec![Value::Integer(4), Value::Integer(40)],
        ]
    );
    assert_eq!(
        disk_exec_rows(&mut db, "PRAGMA integrity_check"),
        vec![vec![Value::Text("ok".into())]]
    );
    let report = db.verify_storage().unwrap();
    assert!(report.is_ok(), "{}", report.render());
}

#[test]
fn differential_chains_rollback_checkpoint_reopen_match_reference_engines() {
    let temp = Temp::new("differential");
    let path = temp.db();
    let mut db = Database::open(&path).unwrap();
    let mut reference = v2::MemoryDatabase::new();
    let setup = "CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER, label TEXT);
         CREATE INDEX ix_v ON t(v);
         INSERT INTO t VALUES (1,10,'a'),(2,20,'b'),(3,30,'c'),(4,40,'d')";
    db.execute_atomic(setup).unwrap();
    reference.execute_atomic(setup).unwrap();
    assert_disk_matches(&db, &mut reference, QUERIES);

    let old = db.snapshot().unwrap();
    let reference_old = reference.snapshot().unwrap();
    let mutations = [
        "UPDATE t SET v=v+1,label=label||'!' WHERE id=1",
        "DELETE FROM t WHERE id=2",
        "INSERT INTO t VALUES (5,50,'e')",
        "UPDATE t SET v=99 WHERE id=5",
        "DELETE FROM t WHERE id=5",
        "INSERT INTO t VALUES (5,55,'e2')",
        "UPDATE t SET v=31 WHERE id=3",
        "DELETE FROM t WHERE id=3",
        "INSERT INTO t VALUES (3,33,'c2')",
    ];
    for sql in mutations {
        db.execute_sql(sql).unwrap();
        reference.execute_sql(sql).unwrap();
        assert_disk_matches(&db, &mut reference, QUERIES);
        assert_pinned_matches(&old, &reference_old, QUERIES);
    }
    db.begin().unwrap();
    reference.begin().unwrap();
    for sql in [
        "UPDATE t SET v=100 WHERE id=1",
        "DELETE FROM t WHERE id=4",
        "INSERT INTO t VALUES (6,60,'f')",
    ] {
        db.execute_sql(sql).unwrap();
        reference.execute_sql(sql).unwrap();
    }
    db.savepoint("inner").unwrap();
    reference.savepoint("inner").unwrap();
    for sql in [
        "UPDATE t SET label='tmp' WHERE id=1",
        "DELETE FROM t WHERE id=6",
    ] {
        db.execute_sql(sql).unwrap();
        reference.execute_sql(sql).unwrap();
    }
    db.rollback_to_savepoint("inner").unwrap();
    reference.rollback_to_savepoint("inner").unwrap();
    db.rollback().unwrap();
    reference.rollback().unwrap();
    assert_disk_matches(&db, &mut reference, QUERIES);
    assert_pinned_matches(&old, &reference_old, QUERIES);

    db.checkpoint().unwrap();
    assert_disk_matches(&db, &mut reference, QUERIES);
    drop((old, reference_old));
    db.execute_sql("UPDATE t SET v=56 WHERE id=5").unwrap();
    reference
        .execute_sql("UPDATE t SET v=56 WHERE id=5")
        .unwrap();
    assert_disk_matches(&db, &mut reference, QUERIES);
    db.execute_sql("PRAGMA integrity_check").unwrap();
    let report = db.verify_storage().unwrap();
    assert!(report.is_ok(), "{}", report.render());

    // Legacy reference engine agrees on the committed SQL result.
    let mut legacy = rusql::MemoryDatabase::new();
    legacy.execute_sql(setup).unwrap();
    for sql in mutations {
        legacy.execute_sql(sql).unwrap();
    }
    legacy.execute_sql("UPDATE t SET v=56 WHERE id=5").unwrap();
    for sql in QUERIES {
        assert_eq!(disk_rows(&db, sql), legacy_rows(&mut legacy, sql), "{sql}");
    }

    drop(db);
    let mut reopened = Database::open(&path).unwrap();
    assert_disk_matches(&reopened, &mut reference, QUERIES);
    reopened
        .execute_sql("INSERT INTO t VALUES (7,70,'g')")
        .unwrap();
    reference
        .execute_sql("INSERT INTO t VALUES (7,70,'g')")
        .unwrap();
    assert_disk_matches(&reopened, &mut reference, QUERIES);
}

#[test]
fn api_and_pragma_expose_the_oldest_pinned_commit_sequence() {
    let temp = Temp::new("pragma");
    let path = temp.db();
    let mut db = Database::open(&path).unwrap();
    db.execute_atomic("CREATE TABLE t(n INTEGER)").unwrap();
    db.execute_atomic("INSERT INTO t VALUES (1)").unwrap();
    assert_eq!(db.oldest_pinned_commit_seq().unwrap(), None);
    assert_eq!(
        disk_exec_rows(&mut db, "PRAGMA oldest_pinned_commit_seq"),
        vec![vec![Value::Null]]
    );
    let metrics = db.snapshot_metrics().unwrap();
    assert_eq!(metrics.oldest_snapshot_seq, None);
    assert_eq!(metrics.pinned_snapshots, 0);

    let first = db.snapshot().unwrap();
    let first_seq = first.commit_seq();
    let first_ro = first.clone();
    db.execute_sql("INSERT INTO t VALUES (2)").unwrap();
    let second = db.snapshot().unwrap();
    let second_seq = second.commit_seq();
    assert!(second_seq > first_seq);
    assert_eq!(db.oldest_pinned_commit_seq().unwrap(), Some(first_seq));
    assert_eq!(first.oldest_pinned_commit_seq(), Some(first_seq));
    assert_eq!(
        disk_exec_rows(&mut db, "PRAGMA oldest_pinned_commit_seq"),
        vec![vec![Value::Integer(first_seq as i64)]]
    );
    assert_eq!(
        disk_snapshot_rows(&first, "PRAGMA oldest_pinned_commit_seq"),
        vec![vec![Value::Integer(first_seq as i64)]]
    );
    let metrics = db.snapshot_metrics().unwrap();
    assert_eq!(metrics.current_commit_seq, second_seq);
    assert_eq!(metrics.oldest_snapshot_seq, Some(first_seq));
    assert!(metrics.retained_bytes > 0);
    assert!(metrics.pinned_snapshots >= 2);
    assert!(db
        .execute_sql("PRAGMA oldest_pinned_commit_seq(1)")
        .is_err());

    drop(first);
    assert_eq!(
        db.oldest_pinned_commit_seq().unwrap(),
        Some(first_seq),
        "a clone still pins the first snapshot"
    );
    drop(first_ro);
    assert_eq!(db.oldest_pinned_commit_seq().unwrap(), Some(second_seq));
    drop(second);
    assert_eq!(db.oldest_pinned_commit_seq().unwrap(), None);
    assert_eq!(
        disk_exec_rows(&mut db, "PRAGMA oldest_pinned_commit_seq"),
        vec![vec![Value::Null]]
    );
    assert_eq!(db.snapshot_metrics().unwrap().retained_bytes, 0);
    let seq = db.snapshot().unwrap().commit_seq();
    drop(db);

    let ro = Database::open_read_only(&path).unwrap();
    assert_eq!(ro.commit_seq(), seq);
    assert_eq!(ro.oldest_pinned_commit_seq(), Some(seq));
    assert_eq!(
        disk_snapshot_rows(&ro, "PRAGMA oldest_pinned_commit_seq"),
        vec![vec![Value::Integer(seq as i64)]]
    );
    drop(ro);
    let mut db = Database::open(&path).unwrap();
    assert_eq!(
        disk_exec_rows(&mut db, "PRAGMA integrity_check"),
        vec![vec![Value::Text("ok".into())]]
    );
}
