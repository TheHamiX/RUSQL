#![cfg(unix)]

use rusql::storage::pager::{PagerBarrier, PagerOptions};
use rusql::storage::wal::{sidecar, StorageErrorKind};
use rusql::v2::disk::Database;
use rusql::v2::disk_store::DiskStore;
use rusql::Value;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "rusql-reclaim-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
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

fn query_rows(db: &Database, sql: &str) -> Vec<Vec<Value>> {
    db.query(sql)
        .unwrap_or_else(|error| panic!("{sql}: {error}"))
        .map(|row| row.unwrap())
        .collect()
}

fn query_params(db: &Database, sql: &str, values: &[Value]) -> Vec<Vec<Value>> {
    db.query_params(sql, values)
        .unwrap_or_else(|error| panic!("{sql}: {error}"))
        .map(|row| row.unwrap())
        .collect()
}

fn snapshot_rows(snapshot: &rusql::v2::Snapshot, sql: &str) -> Vec<Vec<Value>> {
    snapshot
        .query(sql)
        .unwrap_or_else(|error| panic!("{sql}: {error}"))
        .map(|row| row.unwrap())
        .collect()
}

fn page_len(path: &Path) -> u64 {
    std::fs::metadata(sidecar(path, ".pages")).unwrap().len()
}

fn text(value: impl Into<String>) -> Value {
    Value::Text(value.into())
}

fn key(n: i64) -> Vec<Value> {
    vec![Value::Integer(n)]
}

fn vacuum_temps() -> Vec<PathBuf> {
    let directory = std::env::var_os("RUSQL_TEMP_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let prefix = format!("rusql-vacuum-{}-", std::process::id());
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(&prefix))
        })
        .collect()
}

#[test]
fn reader_pinned_reuse_preserves_snapshots_and_reuses_after_release() {
    let temp = Temp::new();
    let path = temp.db();
    let mut db = Database::open(&path).unwrap();
    db.execute_atomic(
        "CREATE TABLE r(id INTEGER PRIMARY KEY, v TEXT, n INT);
         CREATE INDEX ix_v ON r(v);
         CREATE INDEX ix_n ON r(n);",
    )
    .unwrap();
    db.begin().unwrap();
    for id in 1..=20i64 {
        db.execute_params(
            "INSERT INTO r VALUES (?, ?, ?)",
            &[
                Value::Integer(id),
                text(format!("seed-{id:03}-{}", "x".repeat(200))),
                Value::Integer(id),
            ],
        )
        .unwrap();
    }
    db.commit().unwrap();
    let snapshot = db.snapshot().unwrap();
    let clone = snapshot.clone();
    drop(snapshot);
    let old_rows = snapshot_rows(&clone, "SELECT id, v FROM r ORDER BY id");
    let old_ids = clone.row_ids("r").unwrap();
    let old_index = snapshot_rows(&clone, "SELECT id FROM r WHERE n = 7");
    assert_eq!(old_index, vec![vec![Value::Integer(7)]]);
    let early = page_len(&path);
    for round in 0..80 {
        db.execute_params(
            "UPDATE r SET v = ?, n = ? WHERE id = 1",
            &[
                text(format!("v-{round}-{}", "y".repeat(200))),
                Value::Integer(round),
            ],
        )
        .unwrap();
    }
    let pinned = page_len(&path);
    assert!(
        pinned > early,
        "a pinned snapshot must prevent page reuse: early={early}, pinned={pinned}"
    );
    assert_eq!(
        snapshot_rows(&clone, "SELECT id, v FROM r ORDER BY id"),
        old_rows
    );
    assert_eq!(clone.row_ids("r").unwrap(), old_ids);
    assert_eq!(
        snapshot_rows(&clone, "SELECT id FROM r WHERE n = 7"),
        vec![vec![Value::Integer(7)]]
    );

    drop(db);
    assert_eq!(
        snapshot_rows(&clone, "SELECT id, v FROM r ORDER BY id"),
        old_rows
    );
    // A writer may open while the old snapshot is still alive; page reuse is
    // skipped until the snapshot releases its shared page lock.
    drop(Database::open(&path).unwrap());
    assert_eq!(
        snapshot_rows(&clone, "SELECT id, v FROM r ORDER BY id"),
        old_rows
    );
    drop(clone);
    let mut db = Database::open(&path).unwrap();
    assert_eq!(
        query_params(&db, "SELECT v FROM r WHERE id = ?", &[Value::Integer(1)]),
        vec![vec![text(format!("v-79-{}", "y".repeat(200)))]]
    );
    let after_open = page_len(&path);
    for round in 80..200 {
        db.execute_params(
            "UPDATE r SET v = ?, n = ? WHERE id = 1",
            &[
                text(format!("v-{round}-{}", "y".repeat(200))),
                Value::Integer(round),
            ],
        )
        .unwrap();
    }
    let reused = page_len(&path);
    assert!(
        reused <= after_open + 32 * 4096,
        "reopened page reuse must be bounded: before={after_open}, after={reused}, pinned={pinned}"
    );
    assert_eq!(
        query_rows(&db, "SELECT COUNT(*) FROM r"),
        vec![vec![Value::Integer(20)]]
    );
    drop(db);
    let db = Database::open(&path).unwrap();
    assert_eq!(
        query_params(&db, "SELECT v FROM r WHERE id = ?", &[Value::Integer(1)]),
        vec![vec![text(format!("v-199-{}", "y".repeat(200)))]]
    );
}

#[test]
fn indexed_delete_reinsert_churn_prunes_tombstones_and_reuses_pages() {
    let temp = Temp::new();
    let path = temp.db();
    let mut db = Database::open(&path).unwrap();
    db.execute_atomic(
        "CREATE TABLE t(id INT PRIMARY KEY, k TEXT UNIQUE, body TEXT);
         CREATE INDEX ix_body ON t(body);",
    )
    .unwrap();
    let mut last_key = String::new();
    let mut last_id = 0i64;
    db.execute_params(
        "INSERT INTO t VALUES (?, ?, ?)",
        &[
            Value::Integer(1),
            text(format!("{}0", "k".repeat(240))),
            text("seed"),
        ],
    )
    .unwrap();
    let early = page_len(&path);
    for cycle in 0..350i64 {
        last_id = cycle + 2;
        last_key = format!("{}{cycle:04}", "k".repeat(236));
        db.begin().unwrap();
        db.execute_sql("DELETE FROM t").unwrap();
        db.execute_params(
            "INSERT INTO t VALUES (?, ?, ?)",
            &[
                Value::Integer(last_id),
                text(last_key.clone()),
                text(format!("body-{}", "b".repeat(64))),
            ],
        )
        .unwrap();
        db.commit().unwrap();
    }
    let after = page_len(&path);
    assert!(
        after <= early + 16 * 4096,
        "tombstone churn must reuse pages: early={early}, after={after}"
    );
    assert_eq!(
        query_rows(&db, "SELECT COUNT(*) FROM t"),
        vec![vec![Value::Integer(1)]]
    );
    assert_eq!(
        query_params(
            &db,
            "SELECT id FROM t WHERE k = ?",
            &[text(last_key.clone())]
        ),
        vec![vec![Value::Integer(last_id)]]
    );
    assert!(db
        .execute_params(
            "INSERT INTO t VALUES (?, ?, ?)",
            &[
                Value::Integer(last_id + 1),
                text(last_key.clone()),
                text("duplicate"),
            ],
        )
        .is_err());
    db.execute_params("DELETE FROM t WHERE id = ?", &[Value::Integer(last_id)])
        .unwrap();
    db.execute_params(
        "INSERT INTO t VALUES (?, ?, ?)",
        &[
            Value::Integer(last_id + 1),
            text(last_key.clone()),
            text("reinserted"),
        ],
    )
    .unwrap();
    assert_eq!(
        query_params(
            &db,
            "SELECT id FROM t WHERE k = ?",
            &[text(last_key.clone())]
        ),
        vec![vec![Value::Integer(last_id + 1)]]
    );
    drop(db);
    let db = Database::open(&path).unwrap();
    assert_eq!(
        query_params(&db, "SELECT id FROM t WHERE k = ?", &[text(last_key)]),
        vec![vec![Value::Integer(last_id + 1)]]
    );
}

#[test]
fn vacuum_compacts_live_pages_preserves_snapshots_and_cleans_temporary_files() {
    let temp = Temp::new();
    let path = temp.db();
    let mut db = Database::open(&path).unwrap();
    db.execute_atomic(
        "CREATE TABLE t(id INT PRIMARY KEY, k TEXT UNIQUE, body TEXT);
         CREATE INDEX ix_body ON t(body);",
    )
    .unwrap();
    db.set_metadata("vacuum-meta", vec![4, 5, 6]).unwrap();
    db.begin().unwrap();
    for id in 1..=80i64 {
        db.execute_params(
            "INSERT INTO t VALUES (?, ?, ?)",
            &[
                Value::Integer(id),
                text(format!("key-{id:03}")),
                text("x".repeat(300)),
            ],
        )
        .unwrap();
    }
    db.commit().unwrap();
    let old = db.snapshot().unwrap();
    let old_rows = snapshot_rows(&old, "SELECT id, k FROM t ORDER BY id");
    let old_ids = old.row_ids("t").unwrap();

    db.begin().unwrap();
    for id in 1..=30i64 {
        db.execute_params(
            "UPDATE t SET body = ? WHERE id = ?",
            &[
                text(format!("updated-{id}-{}", "y".repeat(400))),
                Value::Integer(id),
            ],
        )
        .unwrap();
    }
    db.execute_sql("DELETE FROM t WHERE id > 40").unwrap();
    db.commit().unwrap();
    for round in 0..5 {
        db.execute_sql(&format!(
            "UPDATE t SET body = '{}-{round}' WHERE id = 1",
            "z".repeat(500)
        ))
        .unwrap();
    }
    let expected = query_rows(&db, "SELECT id, k FROM t ORDER BY id");
    assert_eq!(expected.len(), 40);
    let live_ids = db.snapshot().unwrap().row_ids("t").unwrap();

    assert!(db.vacuum(&path).is_err());
    assert!(vacuum_temps().is_empty());
    assert_eq!(query_rows(&db, "SELECT id, k FROM t ORDER BY id"), expected);
    let source_bytes = std::fs::read(sidecar(&path, ".pages")).unwrap();
    let source_pages = page_len(&path);
    let destination = temp.0.join("compact.db");
    db.vacuum(&destination).unwrap();
    assert!(vacuum_temps().is_empty());
    assert_eq!(
        std::fs::read(sidecar(&path, ".pages")).unwrap(),
        source_bytes
    );
    assert!(page_len(&destination) < source_pages);
    let mut dest = Database::open(&destination).unwrap();
    assert_eq!(
        query_rows(&dest, "SELECT id, k FROM t ORDER BY id"),
        expected
    );
    assert_eq!(dest.metadata("vacuum-meta").unwrap(), Some(vec![4, 5, 6]));
    let dest_snapshot = dest.snapshot().unwrap();
    assert_eq!(dest_snapshot.row_ids("t").unwrap(), live_ids);
    assert_eq!(
        dest_snapshot.commit_seq(),
        db.snapshot().unwrap().commit_seq()
    );
    drop(dest_snapshot);
    assert!(dest
        .execute_sql("INSERT INTO t VALUES (999, 'key-001', 'duplicate')")
        .is_err());
    dest.execute_sql("INSERT INTO t VALUES (999, 'fresh-key', 'ok')")
        .unwrap();
    assert_eq!(
        query_params(&dest, "SELECT k FROM t WHERE id = 999", &[]),
        vec![vec![text("fresh-key")]]
    );
    assert_eq!(
        snapshot_rows(&old, "SELECT id, k FROM t ORDER BY id"),
        old_rows
    );
    assert_eq!(old.row_ids("t").unwrap(), old_ids);

    assert!(db.vacuum(&destination).is_err());
    assert!(vacuum_temps().is_empty());
    assert_eq!(query_rows(&db, "SELECT id, k FROM t ORDER BY id"), expected);
    let reserved = sidecar(&path, ".pages");
    assert!(db.vacuum(&reserved).is_err());
    assert!(vacuum_temps().is_empty());
    let token = db.cancellation_token();
    token.cancel();
    let canceled = temp.0.join("canceled.db");
    assert!(db.vacuum(&canceled).is_err());
    assert!(!canceled.exists());
    assert!(vacuum_temps().is_empty());
    token.reset();
    let missing = temp.0.join("missing").join("out.db");
    assert!(db.vacuum(&missing).is_err());
    assert!(!missing.exists());
    assert!(vacuum_temps().is_empty());

    drop(dest);
    drop(old);
    drop(db);
    let db = Database::open(&path).unwrap();
    assert_eq!(query_rows(&db, "SELECT id, k FROM t ORDER BY id"), expected);
}

#[test]
fn disk_full_during_reused_page_overwrite_fences_and_recovers() {
    for barrier in [PagerBarrier::BeforePageWrite, PagerBarrier::AfterPageWrite] {
        let temp = Temp::new();
        let path = temp.db();
        let mut store = DiskStore::open(&path, PagerOptions::default()).unwrap();
        let mut tx = store.begin().unwrap();
        for n in 0..24 {
            tx.put(key(n), vec![1; 600]).unwrap();
        }
        store.commit(tx).unwrap();
        let mut tx = store.begin().unwrap();
        tx.put(key(0), vec![2; 600]).unwrap();
        store.commit(tx).unwrap();
        store
            .set_page_observer(Some(Arc::new(move |observed| {
                if observed == barrier {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::StorageFull,
                        "injected disk full",
                    ))
                } else {
                    Ok(())
                }
            })))
            .unwrap();
        let mut tx = store.begin().unwrap();
        let error = tx.put(key(1), vec![3; 600]).unwrap_err();
        assert_eq!(error.kind, StorageErrorKind::NotCommitted, "{barrier:?}");
        drop(tx);
        assert!(store.is_poisoned(), "{barrier:?}");
        let snapshot = store.snapshot();
        assert_eq!(
            snapshot.get(&key(1)).unwrap().unwrap(),
            vec![1; 600],
            "{barrier:?}"
        );
        assert_eq!(
            snapshot.get(&key(0)).unwrap().unwrap(),
            vec![2; 600],
            "{barrier:?}"
        );
        drop(snapshot);
        drop(store);
        let store = DiskStore::open(&path, PagerOptions::default()).unwrap();
        assert_eq!(
            store.snapshot().get(&key(1)).unwrap().unwrap(),
            vec![1; 600],
            "{barrier:?}"
        );
        assert_eq!(
            store.snapshot().get(&key(0)).unwrap().unwrap(),
            vec![2; 600],
            "{barrier:?}"
        );
        drop(store);
        let mut store = DiskStore::open(&path, PagerOptions::default()).unwrap();
        let mut tx = store.begin().unwrap();
        tx.put(key(1), vec![4; 600]).unwrap();
        let receipt = store.commit(tx).unwrap();
        assert!(receipt.commit_seq >= 3, "{barrier:?}");
    }
}

#[test]
fn a_torn_private_reuse_cannot_break_checkpoint_recovery() {
    let temp = Temp::new();
    let path = temp.db();
    let file = sidecar(&path, ".pages");
    let mut store = DiskStore::open(&path, PagerOptions::default()).unwrap();
    for n in [1, 2] {
        let mut tx = store.begin().unwrap();
        tx.put(key(1), vec![n; 20]).unwrap();
        store.commit(tx).unwrap();
        if n == 1 {
            store.checkpoint().unwrap();
        }
    }
    let committed = std::fs::read(&file).unwrap();
    let mut tx = store.begin().unwrap();
    tx.put(key(1), vec![3; 20]).unwrap();
    drop(tx);
    drop(store);
    // Simulate an incomplete sector write to every page touched by the
    // abandoned statement. The previous commit still needs to reopen.
    let mut after = std::fs::read(&file).unwrap();
    let mut changed = 0;
    for (i, page) in after.chunks_mut(4096).enumerate() {
        if committed.get(i * 4096..(i + 1) * 4096) != Some(page) {
            changed += 1;
            page[..512].fill(0);
        }
    }
    assert!(changed > 0);
    std::fs::write(&file, after).unwrap();
    let mut store = DiskStore::open(&path, PagerOptions::default()).unwrap();
    assert_eq!(store.snapshot().get(&key(1)).unwrap(), Some(vec![2; 20]));
    // Moving the checkpoint forward must free the reservation again.
    for n in 4..=25 {
        store.checkpoint().unwrap();
        let mut tx = store.begin().unwrap();
        tx.put(key(1), vec![n; 20]).unwrap();
        store.commit(tx).unwrap();
    }
    assert!(page_len(&path) <= 7 * 4096);
}
