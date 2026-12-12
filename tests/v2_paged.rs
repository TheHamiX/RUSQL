//! End-to-end SQL reads from the WAL-derived page projection.
#![cfg(unix)]

use rusql::storage::pager::{PagerBarrier, PagerOptions};
use rusql::v2::paged::PagedReadLimits;
use rusql::v2::{ErrorKind, MemoryDatabase as Database, Options};
use rusql::{QueryResult, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "rusql-v2-paged-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn path(&self) -> PathBuf {
        self.0.join("database")
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn page_sql_matches_composition_constraints_binary_and_stable_ids() {
    let temp = Temp::new();
    let mut db = Database::open(temp.path()).unwrap();
    db.execute_atomic(
        "CREATE TABLE parent(id INTEGER PRIMARY KEY);
         CREATE TABLE child(id INTEGER PRIMARY KEY, p INTEGER REFERENCES parent(id) ON DELETE CASCADE, b BLOB);
         INSERT INTO parent VALUES(1);
         INSERT INTO child VALUES(2,1,X'00FF'),(3,1,NULL);",
    )
    .unwrap();
    db.rebuild_page_projection(PagerOptions::default()).unwrap();
    let old = db.snapshot().unwrap();
    let old_pages = old.paged_snapshot().unwrap();
    let ids = old.row_ids("child").unwrap();
    assert_eq!(
        old_pages.get_row("child", ids[0]).unwrap().unwrap()[2],
        Value::Blob(vec![0, 255])
    );
    for sql in [
        "SELECT * FROM child ORDER BY id",
        "WITH c AS (SELECT id,b FROM child) SELECT id,(SELECT b FROM c WHERE c.id=child.id) AS b FROM child ORDER BY id",
        "SELECT id AS n FROM child UNION SELECT id FROM parent ORDER BY n",
    ] {
        assert_eq!(
            old.execute_paged_sql(sql, PagedReadLimits::default()).unwrap(),
            old.execute_sql(sql).unwrap(),
            "{sql}"
        );
    }
    db.execute_sql("UPDATE child SET id=8 WHERE id=2; DELETE FROM parent WHERE id=1")
        .unwrap();
    let current = db.snapshot().unwrap();
    assert!(matches!(
        &current.execute_paged_sql("SELECT * FROM child", PagedReadLimits::default()).unwrap()[0],
        QueryResult::Select { rows, .. } if rows.is_empty()
    ));
    assert_eq!(old_pages.scan_table("child").unwrap().count(), 2);
    assert_eq!(old_pages.commit_seq(), old.commit_seq());
    assert_eq!(
        current.paged_snapshot().unwrap().commit_seq(),
        current.commit_seq()
    );
}

#[test]
fn page_limits_and_read_only_preflight_leave_wal_unchanged() {
    let temp = Temp::new();
    let mut db = Database::open(temp.path()).unwrap();
    db.execute_sql(
        "CREATE TABLE t(n INTEGER, data TEXT); INSERT INTO t VALUES(1,'payload'),(2,'more')",
    )
    .unwrap();
    db.rebuild_page_projection(PagerOptions::default()).unwrap();
    let snapshot = db.snapshot().unwrap();
    let original = std::fs::read(temp.path()).unwrap();
    for limits in [
        PagedReadLimits {
            max_materialized_rows: 1,
            ..Default::default()
        },
        PagedReadLimits {
            max_materialized_bytes: 1,
            ..Default::default()
        },
    ] {
        assert_eq!(
            snapshot
                .execute_paged_sql("SELECT * FROM t", limits)
                .unwrap_err()
                .kind,
            ErrorKind::ResourceLimit
        );
    }
    assert!(snapshot
        .execute_paged_sql("SELECT 1; DELETE FROM t", PagedReadLimits::default())
        .is_err());
    assert!(snapshot
        .execute_paged_sql(
            "SELECT missing FROM t WHERE FALSE",
            PagedReadLimits::default()
        )
        .is_err());
    assert_eq!(std::fs::read(temp.path()).unwrap(), original);
}

#[test]
fn acknowledged_wal_commit_survives_page_failure_and_rebuild() {
    let temp = Temp::new();
    let mut db = Database::open(temp.path()).unwrap();
    db.execute_sql("CREATE TABLE t(n INTEGER); INSERT INTO t VALUES(1)")
        .unwrap();
    db.rebuild_page_projection(PagerOptions::default()).unwrap();
    let old = db.snapshot().unwrap();
    db.set_page_observer(Some(Arc::new(|barrier| {
        if barrier == PagerBarrier::BeforePageWrite {
            Err(std::io::Error::other("injected projection failure"))
        } else {
            Ok(())
        }
    })))
    .unwrap();
    db.begin().unwrap();
    db.execute_sql("INSERT INTO t VALUES(2)").unwrap();
    let receipt = db
        .commit()
        .expect("a page failure cannot uncommit synced WAL");
    let committed = db.snapshot().unwrap();
    assert_eq!(receipt.commit_seq, committed.commit_seq());
    assert!(committed.paged_snapshot().is_err());
    assert_eq!(
        old.paged_snapshot()
            .unwrap()
            .scan_table("t")
            .unwrap()
            .count(),
        1
    );
    db.rebuild_page_projection(PagerOptions::default()).unwrap();
    assert_eq!(
        db.snapshot()
            .unwrap()
            .paged_snapshot()
            .unwrap()
            .scan_table("t")
            .unwrap()
            .count(),
        2
    );
    drop(db);
    let reopened = Database::open(temp.path()).unwrap();
    reopened
        .rebuild_page_projection(PagerOptions::default())
        .unwrap();
    assert_eq!(
        reopened
            .snapshot()
            .unwrap()
            .execute_paged_sql("SELECT * FROM t ORDER BY n", PagedReadLimits::default())
            .unwrap(),
        committed.execute_sql("SELECT * FROM t ORDER BY n").unwrap()
    );
    // Old immutable page views may remain alive while the WAL is reopened.
    assert_eq!(
        old.paged_snapshot()
            .unwrap()
            .scan_table("t")
            .unwrap()
            .count(),
        1
    );
}

#[test]
fn rename_drop_recreate_and_checkpoint_never_reuse_page_identities() {
    let temp = Temp::new();
    let mut db = Database::open(temp.path()).unwrap();
    db.execute_sql("CREATE TABLE t(n INTEGER); INSERT INTO t VALUES(1),(1),(2)")
        .unwrap();
    db.rebuild_page_projection(PagerOptions::default()).unwrap();
    let old = db.snapshot().unwrap();
    let ids = old.row_ids("t").unwrap();
    let table = old.table_id("t").unwrap();
    db.execute_sql("ALTER TABLE t RENAME TO renamed; DELETE FROM renamed WHERE n=2")
        .unwrap();
    let renamed = db.snapshot().unwrap();
    assert_eq!(renamed.table_id("renamed").unwrap(), table);
    assert_eq!(renamed.row_ids("renamed").unwrap(), ids[..2]);
    assert_eq!(
        renamed
            .paged_snapshot()
            .unwrap()
            .scan_table("renamed")
            .unwrap()
            .count(),
        2
    );
    db.execute_sql(
        "DROP TABLE renamed; CREATE TABLE renamed(n INTEGER); INSERT INTO renamed VALUES(9)",
    )
    .unwrap();
    db.checkpoint().unwrap();
    drop(db);
    let reopened = Database::open(temp.path()).unwrap();
    reopened
        .rebuild_page_projection(PagerOptions::default())
        .unwrap();
    let snapshot = reopened.snapshot().unwrap();
    assert_ne!(snapshot.table_id("renamed").unwrap(), table);
    assert!(snapshot
        .paged_snapshot()
        .unwrap()
        .get_row("renamed", ids[0])
        .unwrap()
        .is_none());
    assert_eq!(
        snapshot
            .paged_snapshot()
            .unwrap()
            .scan_table("renamed")
            .unwrap()
            .count(),
        1
    );
    assert_eq!(
        old.paged_snapshot()
            .unwrap()
            .scan_table("t")
            .unwrap()
            .count(),
        3
    );
}

#[test]
fn lazy_page_scan_retains_snapshot_pin_and_cleans_last_generation() {
    let temp = Temp::new();
    let mut db = Database::open(temp.path()).unwrap();
    db.execute_sql("CREATE TABLE t(n INTEGER); INSERT INTO t VALUES(1),(2)")
        .unwrap();
    db.rebuild_page_projection(PagerOptions::default()).unwrap();
    let snapshot = db.snapshot().unwrap();
    let pages = snapshot.paged_snapshot().unwrap();
    let path = pages.file_path().to_path_buf();
    let mut rows = pages.scan_table("t").unwrap();
    drop(snapshot);
    assert_eq!(
        db.snapshot_metrics().unwrap().pinned_snapshots,
        1,
        "the lazy page view must retain its original SQL snapshot pin"
    );
    db.rebuild_page_projection(PagerOptions::default()).unwrap();
    assert!(path.exists());
    drop(pages);
    drop(db);
    assert_eq!(rows.next().unwrap().unwrap().1, vec![Value::Integer(1)]);
    assert!(path.exists());
    drop(rows);
    assert!(
        !path.exists(),
        "the final page reader releases its generation"
    );
    let mut root = path.as_os_str().to_os_string();
    root.push(".root");
    assert!(!PathBuf::from(root).exists());
}

#[test]
fn corrupted_page_values_fail_even_while_scalar_catalog_is_intact() {
    let temp = Temp::new();
    let mut db = Database::open(temp.path()).unwrap();
    db.execute_sql("CREATE TABLE t(n INTEGER); INSERT INTO t VALUES(41)")
        .unwrap();
    db.rebuild_page_projection(PagerOptions {
        cache_pages: 1,
        ..Default::default()
    })
    .unwrap();
    let snapshot = db.snapshot().unwrap();
    let pages = snapshot.paged_snapshot().unwrap();
    let path = pages.file_path();
    let mut bytes = std::fs::read(path).unwrap();
    let record = bytes.windows(4).position(|part| part == b"R2B2").unwrap();
    // Deliberately damage a row value page, leaving the completion marker and
    // authoritative WAL/catalog intact. This proves the read consumes pages.
    bytes[record + 4] ^= 1;
    std::fs::write(path, bytes).unwrap();
    let mut rows = pages.scan_table("t").unwrap();
    assert_eq!(
        rows.next().unwrap().unwrap_err().kind,
        ErrorKind::Corruption
    );
    assert!(rows.next().is_none());
    assert_eq!(
        snapshot
            .execute_paged_sql("SELECT * FROM t", PagedReadLimits::default())
            .unwrap_err()
            .kind,
        ErrorKind::Corruption
    );
    assert!(snapshot.execute_sql("SELECT * FROM t").is_ok());
    db.rebuild_page_projection(PagerOptions::default()).unwrap();
    assert!(db
        .snapshot()
        .unwrap()
        .execute_paged_sql("SELECT * FROM t", PagedReadLimits::default())
        .is_ok());
}

#[test]
fn page_projection_crash_child() {
    let Some(path) = std::env::var_os("RUSQL_TEST_PAGE_CRASH_PATH") else {
        return;
    };
    let boundary = std::env::var("RUSQL_TEST_PAGE_CRASH_BOUNDARY").unwrap();
    let mut db = Database::open(PathBuf::from(path)).unwrap();
    db.rebuild_page_projection(PagerOptions::default()).unwrap();
    let publications = AtomicU64::new(0);
    db.set_page_observer(Some(Arc::new(move |barrier| {
        let stop = match boundary.as_str() {
            "before" => barrier == PagerBarrier::BeforePageWrite,
            "partial" => barrier == PagerBarrier::AfterRootPublish,
            "marker" => {
                barrier == PagerBarrier::AfterRootPublish
                    && publications.fetch_add(1, Ordering::Relaxed) == 2
            }
            _ => panic!("unknown test boundary"),
        };
        if stop {
            std::process::exit(71);
        }
        Ok(())
    })))
    .unwrap();
    db.execute_sql("UPDATE t SET n=2").unwrap();
    panic!("expected process exit at page publication boundary");
}

#[test]
fn wal_recovery_rebuilds_before_partial_and_completed_page_publications() {
    for boundary in ["before", "partial", "marker"] {
        let temp = Temp::new();
        let mut db = Database::open(temp.path()).unwrap();
        db.execute_sql("CREATE TABLE t(n INTEGER); INSERT INTO t VALUES(1),(1)")
            .unwrap();
        let ids = db.snapshot().unwrap().row_ids("t").unwrap();
        drop(db);
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "page_projection_crash_child", "--nocapture"])
            .env("RUSQL_TEST_PAGE_CRASH_PATH", temp.path())
            .env("RUSQL_TEST_PAGE_CRASH_BOUNDARY", boundary)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(71), "{boundary}: {output:?}");
        let reopened = Database::open(temp.path()).unwrap();
        reopened
            .rebuild_page_projection(PagerOptions::default())
            .unwrap();
        let snapshot = reopened.snapshot().unwrap();
        assert_eq!(snapshot.row_ids("t").unwrap(), ids);
        assert_eq!(
            snapshot
                .execute_paged_sql("SELECT n FROM t", PagedReadLimits::default())
                .unwrap(),
            vec![QueryResult::Select {
                columns: vec!["n".into()],
                rows: vec![vec![Value::Integer(2)], vec![Value::Integer(2)]]
            }],
            "{boundary}"
        );
    }
}

#[test]
fn concurrent_page_readers_observe_whole_multirow_commits() {
    let temp = Temp::new();
    let mut db = Database::open(temp.path()).unwrap();
    db.execute_sql("CREATE TABLE t(n INTEGER); INSERT INTO t VALUES(0),(0)")
        .unwrap();
    db.rebuild_page_projection(PagerOptions::default()).unwrap();
    let reader = db.connect();
    let thread = std::thread::spawn(move || {
        for _ in 0..80 {
            let snapshot = reader.snapshot().unwrap();
            let pages = snapshot.paged_snapshot().unwrap();
            assert_eq!(pages.commit_seq(), snapshot.commit_seq());
            let rows = pages
                .scan_table("t")
                .unwrap()
                .collect::<rusql::v2::Result<Vec<_>>>()
                .unwrap();
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0].1, rows[1].1, "a partial SQL update became visible");
            std::thread::yield_now();
        }
    });
    for _ in 0..12 {
        db.execute_sql("UPDATE t SET n=n+1").unwrap();
    }
    thread.join().unwrap();
}

#[test]
fn page_sql_obeys_connection_cancellation_and_query_work_limits() {
    let temp = Temp::new();
    let token = rusql::CancellationToken::new();
    let mut db = Database::open_with_options(
        temp.path(),
        Options {
            cancellation: token.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    db.execute_sql("CREATE TABLE t(n INTEGER); INSERT INTO t VALUES(1),(2)")
        .unwrap();
    let snapshot = db.snapshot().unwrap();
    token.cancel();
    let error = snapshot
        .execute_paged_sql("SELECT * FROM t", PagedReadLimits::default())
        .unwrap_err();
    assert!(error.message.contains("cancelled"), "{error}");
    token.reset();
    assert!(snapshot
        .execute_paged_sql("SELECT * FROM t", PagedReadLimits::default())
        .is_ok());
    drop(snapshot);
    drop(db);
    let db = Database::open_with_options(
        temp.path(),
        Options {
            execution_limits: rusql::ExecutionLimits {
                max_work_steps: 0,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap();
    assert!(db
        .snapshot()
        .unwrap()
        .execute_paged_sql("SELECT * FROM t", PagedReadLimits::default())
        .is_err());
    drop(db);
    let db = Database::open_with_options(
        temp.path(),
        Options {
            query_limits: rusql::QueryLimits {
                max_intermediate_rows: 1,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap();
    assert!(db
        .snapshot()
        .unwrap()
        .execute_paged_sql("SELECT * FROM t", PagedReadLimits::default())
        .is_err());
}

#[test]
fn schema_only_and_column_ddl_update_the_completed_page_view() {
    let temp = Temp::new();
    let mut db = Database::open(temp.path()).unwrap();
    db.execute_sql("CREATE TABLE t(n INTEGER); INSERT INTO t VALUES(1),(2)")
        .unwrap();
    let original = db.snapshot().unwrap();
    let ids = original.row_ids("t").unwrap();
    for ddl in [
        "ALTER TABLE t ADD COLUMN b BLOB DEFAULT X'00FF'",
        "ALTER TABLE t RENAME COLUMN n TO number",
        "CREATE INDEX numbers ON t(number)",
        "ALTER TABLE t ADD CONSTRAINT positive CHECK(number>0)",
        "ALTER TABLE t DROP CONSTRAINT positive",
        "DROP INDEX numbers ON t",
        "ALTER TABLE t DROP COLUMN b",
    ] {
        db.execute_sql(ddl).unwrap();
        let snapshot = db.snapshot().unwrap();
        let pages = snapshot.paged_snapshot().unwrap();
        assert_eq!(pages.commit_seq(), snapshot.commit_seq(), "{ddl}");
        assert_eq!(pages.schema_version(), snapshot.schema_version(), "{ddl}");
        assert_eq!(snapshot.row_ids("t").unwrap(), ids, "{ddl}");
        assert_eq!(
            snapshot
                .execute_paged_sql("SELECT * FROM t", PagedReadLimits::default())
                .unwrap(),
            snapshot.execute_sql("SELECT * FROM t").unwrap(),
            "{ddl}"
        );
    }
    assert_eq!(
        original
            .paged_snapshot()
            .unwrap()
            .scan_table("t")
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .1,
        vec![Value::Integer(1)]
    );
}
