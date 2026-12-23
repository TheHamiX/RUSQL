//! Change logical entries through the valid low-level storage API. All page
//! checksums still match, so a checksum-only implementation cannot pass.
use rusql::storage::pager::PagerOptions;
use rusql::v2::disk_store::DiskStore;
use rusql::{Database, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rusql-integrity-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("db");
        let mut db = Database::open(&path).unwrap();
        db.execute_atomic("CREATE TABLE t(id INTEGER PRIMARY KEY, value TEXT NOT NULL); CREATE UNIQUE INDEX active ON t(lower(value)) WHERE id>0; INSERT INTO t VALUES (1,'first'), (2,'second'), (3,'third'),(0,'first')").unwrap();
        db.execute_params("INSERT INTO t VALUES(4,?)", &[Value::Text("Z".repeat(512))])
            .unwrap();
        Self(path)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.0.parent().unwrap());
    }
}
fn alter(
    path: &Path,
    area: i64,
    change: impl FnOnce(&mut rusql::v2::disk_store::DiskTxn, Vec<Value>),
) {
    let mut store = DiskStore::open(path, PagerOptions::default()).unwrap();
    let mut tx = store.begin().unwrap();
    let key = tx
        .scan(Some(vec![Value::Integer(area)]), None)
        .next()
        .unwrap()
        .unwrap()
        .0;
    assert_eq!(key[0], Value::Integer(area));
    change(&mut tx, key);
    store.commit(tx).unwrap();
}
fn check(db: &Database, name: &str) -> Result<Vec<Vec<Value>>, String> {
    db.query(&format!("PRAGMA {name}"))
        .map_err(|e| e.message)?
        .map(|r| r.map_err(|e| e.message))
        .collect()
}
#[test]
fn integrity_check_detects_a_missing_or_extra_index_entry() {
    for missing in [true, false] {
        let temp = Scratch::new();
        alter(&temp.0, 2, |tx, mut key| {
            if missing {
                tx.remove(key).unwrap()
            } else {
                *key.last_mut().unwrap() = Value::Blob(900u64.to_be_bytes().to_vec());
                tx.put(key, vec![]).unwrap();
            }
        });
        let db = Database::open(&temp.0).unwrap();
        let err = check(&db, "integrity_check").unwrap_err();
        assert!(err.contains("index"), "{err}");
        assert_eq!(
            check(&db, "quick_check").unwrap(),
            vec![vec![Value::Text("ok".into())]]
        );
        assert!(db
            .snapshot()
            .unwrap()
            .execute_sql("PRAGMA integrity_check")
            .is_err());
    }
}
#[test]
fn checks_reject_unreadable_rows_and_missing_digest_markers() {
    let temp = Scratch::new();
    alter(&temp.0, 1, |tx, key| {
        tx.put(key, b"malformed".to_vec()).unwrap()
    });
    let db = Database::open(&temp.0).unwrap();
    for name in ["integrity_check", "quick_check"] {
        assert!(check(&db, name).is_err());
    }
    let temp = Scratch::new();
    alter(&temp.0, 4, |tx, key| tx.remove(key).unwrap());
    let db = Database::open(&temp.0).unwrap();
    assert!(check(&db, "integrity_check")
        .unwrap_err()
        .contains("marker"));
}
#[test]
fn inspection_is_read_only_uses_the_requesting_snapshot_and_respects_limits() {
    let temp = Scratch::new();
    let mut db = Database::open(&temp.0).unwrap();
    let old = db.snapshot().unwrap();
    let seq = old.commit_seq();
    db.begin().unwrap();
    db.execute_sql("UPDATE t SET value='changed' WHERE id=2")
        .unwrap();
    for name in ["integrity_check", "quick_check"] {
        let stmt = format!("PRAGMA {name}");
        assert_eq!(
            check(&db, name).unwrap(),
            vec![vec![Value::Text("ok".into())]]
        );
        assert!(old.execute_sql(&stmt).is_ok());
    }
    db.rollback().unwrap();
    assert_eq!(db.snapshot().unwrap().commit_seq(), seq);
    drop((old, db));
    let mut options = Database::default_options();
    options.execution_limits.max_work_steps = 3;
    let db = Database::open_with_options(&temp.0, options).unwrap();
    for name in ["integrity_check", "quick_check"] {
        assert!(check(&db, name).unwrap_err().contains("work limit"));
    }
}

#[test]
fn jsonb_expression_index_uses_scans_until_transactional_upgrade() {
    let temp = Scratch::new();
    {
        let mut db = Database::open(&temp.0).unwrap();
        db.execute_atomic("CREATE TABLE docs(body TEXT); INSERT INTO docs VALUES('[1]'); CREATE UNIQUE INDEX binary_doc ON docs(jsonb(body))").unwrap();
    }
    // Recreate an actual layout-3 index entry, not just the marker.
    let old = Value::Blob(b"$RUSQL-JSONB-1$[1]".to_vec());
    let new = Value::Blob(vec![0x2b, 0x13, b'1']);
    {
        let mut store = DiskStore::open(&temp.0, PagerOptions::default()).unwrap();
        let mut tx = store.begin().unwrap();
        let mut key = tx
            .scan(Some(vec![Value::Integer(2)]), Some(vec![Value::Integer(3)]))
            .map(|r| r.unwrap().0)
            .find(|key| key[3] == new)
            .unwrap();
        tx.remove(key.clone()).unwrap();
        key[3] = old;
        tx.put(key, vec![]).unwrap();
        tx.put(vec![Value::Integer(3)], b"3".to_vec()).unwrap();
        store.commit(tx).unwrap();
    }
    let sql = "SELECT body FROM docs WHERE jsonb(body) = jsonb('[1]')";
    let mut db = Database::open(&temp.0).unwrap();
    assert_eq!(db.query(sql).unwrap().count(), 1);
    assert!(check(&db, "quick_check").is_ok());
    let error = check(&db, "integrity_check").unwrap_err();
    assert!(error.contains("upgrade"), "{error}");
    db.begin().unwrap();
    db.execute_batch("INSERT INTO docs VALUES('[2]')").unwrap();
    assert!(check(&db, "integrity_check").is_ok());
    db.rollback().unwrap();
    assert_eq!(db.query(sql).unwrap().count(), 1);
    assert!(check(&db, "integrity_check")
        .unwrap_err()
        .contains("upgrade"));
    assert!(db
        .execute_batch("INSERT INTO docs VALUES('[ 1 ]')")
        .is_err());
    db.execute_batch("INSERT INTO docs VALUES('[2]')").unwrap();
    drop(db);
    let db = Database::open(&temp.0).unwrap();
    assert_eq!(db.query(sql).unwrap().count(), 1);
    assert!(check(&db, "integrity_check").is_ok());
}

#[test]
fn unknown_index_layout_is_never_rewritten() {
    let temp = Scratch::new();
    alter(&temp.0, 3, |tx, key| tx.put(key, b"99".to_vec()).unwrap());
    let mut db = Database::open(&temp.0).unwrap();
    let before = db.snapshot().unwrap().commit_seq();
    assert!(db.execute_sql("INSERT INTO t VALUES(6,'test')").is_err());
    assert!(db
        .bulk_insert(
            "t",
            &[],
            [Ok(vec![Value::Integer(7), Value::Text("another".into())])]
        )
        .is_err());
    assert_eq!(db.snapshot().unwrap().commit_seq(), before);
    assert!(check(&db, "integrity_check")
        .unwrap_err()
        .contains("unknown"));
}

#[test]
fn ddl_preserves_shifted_index_ordinals_and_rolls_back_invalid_definitions() {
    let temp = Scratch::new();
    let mut db = Database::open(&temp.0).unwrap();
    let pinned = db.snapshot().unwrap();
    db.begin().unwrap();
    for sql in [
        "ALTER TABLE t ADD CONSTRAINT pair UNIQUE(value,id)",
        "CREATE INDEX aaa ON t(value COLLATE NOCASE)",
        "CREATE INDEX zzz ON t(value,id)",
        "ALTER TABLE t RENAME COLUMN value TO label",
        "ALTER TABLE t RENAME TO docs",
        "DROP INDEX aaa",
        "DROP INDEX zzz",
        "ALTER TABLE docs DROP CONSTRAINT pair",
    ] {
        db.execute_batch(sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        assert!(check(&db, "integrity_check").is_ok(), "{sql}");
    }
    for sql in [
        "CREATE UNIQUE INDEX a_bad ON docs(lower(label))",
        "ALTER TABLE docs ADD COLUMN required INT NOT NULL",
        "ALTER TABLE docs ADD COLUMN bogus INT UNIQUE DEFAULT 3",
        "ALTER TABLE docs ADD CONSTRAINT positive CHECK(id>0)",
    ] {
        assert!(db.execute_batch(sql).is_err(), "{sql}");
        assert!(check(&db, "integrity_check").is_ok(), "{sql}");
    }
    db.commit().unwrap();
    assert_eq!(
        pinned
            .query("SELECT value FROM t WHERE id=3")
            .unwrap()
            .next()
            .unwrap()
            .unwrap(),
        [Value::Text("third".into())]
    );
    drop((db, pinned));
    let mut db = Database::open(&temp.0).unwrap();
    assert_eq!(
        db.query_params(
            "SELECT id FROM docs WHERE id>0 AND lower(label)=?",
            &[Value::Text("z".repeat(512))]
        )
        .unwrap()
        .next()
        .unwrap()
        .unwrap(),
        [Value::Integer(4)]
    );
    assert!(db
        .execute_batch("INSERT INTO docs VALUES(5,'FIRST')")
        .is_err());
    db.execute_batch(
        "DROP TABLE docs; CREATE TABLE docs(id INT PRIMARY KEY); INSERT INTO docs VALUES (4)",
    )
    .unwrap();
    assert!(check(&db, "integrity_check").is_ok());
    drop(db);
    let store = DiskStore::open(&temp.0, PagerOptions::default()).unwrap();
    let tx = store.begin().unwrap();
    assert!(tx
        .scan(Some(vec![Value::Integer(4)]), Some(vec![Value::Integer(5)]))
        .next()
        .is_none());
}
