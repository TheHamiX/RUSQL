use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rusql::db::OpenOptions;
use rusql::{MemoryDatabase as Database, QueryResult, Value};

static SEQUENCE: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "rusql_concurrency_{}_{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn database(&self) -> PathBuf {
        self.0.join("test.db")
    }

    fn initialize(&self) {
        Database::open(self.database())
            .unwrap()
            .execute_sql("CREATE TABLE t(n INTEGER); INSERT INTO t VALUES (1)")
            .unwrap();
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn reader(path: &Path) -> rusql::Result<Database> {
    Database::open_with_options(
        path,
        OpenOptions {
            read_only: true,
            ..OpenOptions::default()
        },
    )
}

#[test]
fn multiple_readers_share_a_snapshot_and_exclude_the_writer_until_drop() {
    let dir = TempDir::new();
    dir.initialize();
    let mut first = reader(&dir.database()).unwrap();
    let mut second = reader(&dir.database()).unwrap();
    assert_eq!(
        first.execute_sql("SELECT * FROM t").unwrap(),
        second.execute_sql("SELECT * FROM t").unwrap()
    );
    assert!(Database::open(dir.database()).is_err());
    drop(first);
    assert!(Database::open(dir.database()).is_err());
    drop(second);
    assert!(Database::open(dir.database()).is_ok());
}

#[test]
fn readers_and_writers_honor_busy_timeout_and_retry_after_lock_release() {
    let dir = TempDir::new();
    dir.initialize();
    let first = reader(&dir.database()).unwrap();
    let started = Instant::now();
    assert!(Database::open_with_options(
        dir.database(),
        OpenOptions {
            busy_timeout: Duration::from_millis(30),
            ..OpenOptions::default()
        }
    )
    .is_err());
    assert!(started.elapsed() >= Duration::from_millis(25));
    let path = dir.database();
    let waiter = std::thread::spawn(move || {
        Database::open_with_options(
            path,
            OpenOptions {
                busy_timeout: Duration::from_secs(2),
                ..OpenOptions::default()
            },
        )
    });
    std::thread::sleep(Duration::from_millis(25));
    drop(first);
    let writer = waiter.join().unwrap().unwrap();
    assert!(reader(&dir.database()).is_err());
    drop(writer);
    assert!(reader(&dir.database()).is_ok());
}

#[test]
fn read_only_connections_reject_every_write_route_and_allow_read_transactions() {
    let dir = TempDir::new();
    dir.initialize();
    let original = std::fs::read(dir.database()).unwrap();
    let mut db = reader(&dir.database()).unwrap();
    for sql in [
        "INSERT INTO t VALUES(2)",
        "UPDATE t SET n=2",
        "DELETE FROM t",
        "CREATE TABLE extra(n INTEGER)",
        "CREATE TABLE IF NOT EXISTS t(n INTEGER)",
        "DROP TABLE t",
        "CREATE INDEX i ON t(n)",
        "ALTER TABLE t ADD COLUMN x INTEGER",
    ] {
        assert!(
            db.execute_sql(sql)
                .unwrap_err()
                .message
                .contains("read-only"),
            "{sql}"
        );
    }
    let direct = rusql::parser::parse_statements("INSERT INTO t VALUES(2)")
        .unwrap()
        .remove(0);
    assert!(db.execute(direct).is_err());
    let prepared = db.prepare("INSERT INTO t VALUES(?)").unwrap();
    assert!(db
        .execute_prepared(&prepared, &[Value::Integer(2)])
        .is_err());
    assert!(db
        .execute_params("INSERT INTO t VALUES(?)", &[Value::Integer(2)])
        .is_err());
    let named = db.prepare("INSERT INTO t VALUES(:n)").unwrap();
    assert!(db
        .execute_prepared_named(&named, &[(":n", Value::Integer(2))])
        .is_err());
    assert!(db
        .execute_atomic("SELECT * FROM t; INSERT INTO t VALUES(2)")
        .is_err());
    assert!(db.import_csv("t", "n\n2\n").is_err());
    assert!(db.import_csv("t", "n\n").is_err());
    assert!(db.restore_sql("SELECT 1").is_err());
    assert!(db.save().is_err());
    assert!(db.save_as(dir.0.join("copy.db")).is_err());
    db.begin().unwrap();
    assert!(db.execute_sql("INSERT INTO t VALUES(2)").is_err());
    db.execute_sql("SELECT * FROM t").unwrap();
    db.commit().unwrap();
    db.execute_sql("BEGIN; SELECT * FROM t; COMMIT").unwrap();
    db.execute_atomic("SELECT n FROM t UNION ALL SELECT 2")
        .unwrap();
    db.execute_sql("WITH c AS (SELECT n FROM t) SELECT * FROM c")
        .unwrap();
    assert!(db.export_csv("t").is_ok());
    assert!(db.dump_sql().is_ok());
    drop(db);
    assert_eq!(std::fs::read(dir.database()).unwrap(), original);
    assert!(!dir.0.join("copy.db").exists());
}

#[test]
fn read_only_open_requires_existing_regular_database_and_releases_failed_locks() {
    let dir = TempDir::new();
    assert!(reader(&dir.database()).is_err());
    assert!(!dir.database().exists());
    dir.initialize();
    assert!(reader(&dir.database()).is_ok());
    assert!(Database::open_with_options(
        &dir.0,
        OpenOptions {
            read_only: true,
            ..OpenOptions::default()
        }
    )
    .is_err());
}

#[test]
fn read_only_open_recovers_pending_commit_before_acquiring_shared_snapshot() {
    let dir = TempDir::new();
    dir.initialize();
    let old = std::fs::read(dir.database()).unwrap();
    Database::open(dir.database())
        .unwrap()
        .execute_sql("INSERT INTO t VALUES(2)")
        .unwrap();
    let committed = std::fs::read(dir.database()).unwrap();
    std::fs::write(dir.0.join("test.db.journal"), &committed).unwrap();
    std::fs::write(dir.database(), old).unwrap();
    let mut db = reader(&dir.database()).unwrap();
    assert_eq!(
        db.execute_sql("SELECT COUNT(*) AS total FROM t").unwrap(),
        vec![QueryResult::Select {
            columns: vec!["total".into()],
            rows: vec![vec![Value::Integer(2)]]
        }]
    );
    assert!(!dir.0.join("test.db.journal").exists());
    assert_eq!(std::fs::read(dir.database()).unwrap(), committed);
    assert!(reader(&dir.database()).is_ok());
}

#[test]
fn save_as_rejects_current_sidecars_without_switching_files_or_locks() {
    let dir = TempDir::new();
    dir.initialize();
    let mut db = Database::open(dir.database()).unwrap();
    let original = std::fs::read(dir.database()).unwrap();
    for suffix in [".lock", ".journal", ".wal"] {
        let target = dir.0.join(format!("test.db{suffix}"));
        let before = std::fs::read(&target).ok();
        assert!(db.save_as(&target).is_err(), "accepted sidecar {suffix}");
        assert_eq!(std::fs::read(&target).ok(), before);
        assert_eq!(std::fs::read(dir.database()).unwrap(), original);
        assert!(Database::open(dir.database()).is_err());
    }
    db.execute_sql("INSERT INTO t VALUES(2)").unwrap();
    drop(db);
    let mut reopened = Database::open(dir.database()).unwrap();
    assert_eq!(
        reopened
            .execute_sql("SELECT COUNT(*) AS total FROM t")
            .unwrap(),
        vec![QueryResult::Select {
            columns: vec!["total".into()],
            rows: vec![vec![Value::Integer(2)]],
        }]
    );
}

#[cfg(unix)]
#[test]
fn save_as_rejects_hardlink_and_symlink_aliases_of_current_sidecars() {
    let dir = TempDir::new();
    dir.initialize();
    let mut db = Database::open(dir.database()).unwrap();
    let sidecar = dir.0.join("test.db.lock");
    let hardlink = dir.0.join("hardlink");
    let symlink = dir.0.join("symlink");
    std::fs::hard_link(&sidecar, &hardlink).unwrap();
    std::os::unix::fs::symlink(&sidecar, &symlink).unwrap();
    for target in [hardlink, symlink] {
        assert!(db.save_as(target).is_err());
    }
    assert!(Database::open(dir.database()).is_err());
}

#[cfg(unix)]
#[test]
fn hardlinked_main_files_cannot_bypass_connection_lock_coordination() {
    let dir = TempDir::new();
    dir.initialize();
    let db = Database::open(dir.database()).unwrap();
    let alias = dir.0.join("alias.db");
    std::fs::hard_link(dir.database(), &alias).unwrap();
    assert!(Database::open(&alias).is_err());
    assert!(reader(&alias).is_err());
    drop(db);
    assert!(Database::open(dir.database()).is_err());
    assert!(reader(&dir.database()).is_err());
    std::fs::remove_file(alias).unwrap();
    assert!(Database::open(dir.database()).is_ok());
}

#[test]
fn save_as_rejects_destination_whose_sidecar_is_the_current_database() {
    let dir = TempDir::new();
    let source = dir.0.join("special.db.lock");
    let mut db = Database::open(&source).unwrap();
    db.execute_sql("CREATE TABLE t(n INTEGER); INSERT INTO t VALUES(1)")
        .unwrap();
    let original = std::fs::read(&source).unwrap();
    assert!(db.save_as(dir.0.join("special.db")).is_err());
    assert!(!dir.0.join("special.db").exists());
    assert_eq!(std::fs::read(&source).unwrap(), original);
    assert!(Database::open(&source).is_err());
}

#[cfg(unix)]
#[test]
fn hardlinks_added_to_an_open_database_reject_writes_before_publication() {
    let dir = TempDir::new();
    dir.initialize();
    let mut db = Database::open(dir.database()).unwrap();
    let original = std::fs::read(dir.database()).unwrap();
    let alias = dir.0.join("alias.db");
    std::fs::hard_link(dir.database(), &alias).unwrap();
    assert!(db.execute_sql("INSERT INTO t VALUES(2)").is_err());
    assert_eq!(std::fs::read(&alias).unwrap(), original);
    assert_eq!(std::fs::read(dir.database()).unwrap(), original);
    assert_eq!(
        db.execute_sql("SELECT COUNT(*) AS total FROM t").unwrap(),
        vec![QueryResult::Select {
            columns: vec!["total".into()],
            rows: vec![vec![Value::Integer(1)]]
        }]
    );
    std::fs::remove_file(alias).unwrap();
    db.execute_sql("INSERT INTO t VALUES(2)").unwrap();
}

#[test]
fn lock_child() {
    let Ok(path) = std::env::var("RUSQL_CONCURRENCY_CHILD") else {
        return;
    };
    let read_only = std::env::var("RUSQL_CONCURRENCY_READER").is_ok();
    let _db = Database::open_with_options(
        path,
        OpenOptions {
            read_only,
            ..OpenOptions::default()
        },
    )
    .unwrap();
    println!("LOCKED");
    use std::io::Write;
    std::io::stdout().flush().unwrap();
    if std::env::var("RUSQL_CONCURRENCY_EXIT").is_ok() {
        return;
    }
    std::thread::sleep(Duration::from_secs(30));
}

#[test]
fn os_releases_reader_and_writer_locks_on_process_exit_and_crash() {
    use std::io::{BufRead, BufReader};
    for read_only in [false, true] {
        for crash in [false, true] {
            let dir = TempDir::new();
            dir.initialize();
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", "lock_child", "--nocapture"])
                .env("RUSQL_CONCURRENCY_CHILD", dir.database())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            if read_only {
                command.env("RUSQL_CONCURRENCY_READER", "1");
            }
            if !crash {
                command.env("RUSQL_CONCURRENCY_EXIT", "1");
            }
            let mut child = command.spawn().unwrap();
            let mut output = BufReader::new(child.stdout.take().unwrap());
            let mut line = String::new();
            loop {
                line.clear();
                assert_ne!(
                    output.read_line(&mut line).unwrap(),
                    0,
                    "child exited before locking"
                );
                if line.trim() == "LOCKED" {
                    break;
                }
            }
            if crash {
                assert!(Database::open(dir.database()).is_err());
                if read_only {
                    assert!(reader(&dir.database()).is_ok());
                }
                child.kill().unwrap();
            }
            let status = child.wait().unwrap();
            assert_eq!(status.success(), !crash);
            assert!(Database::open(dir.database()).is_ok());
        }
    }
}
