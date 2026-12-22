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
