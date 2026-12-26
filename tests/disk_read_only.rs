//! An agent should be able to inspect a database without creating or repairing it.
use rusql::storage::wal::sidecar;
use rusql::{v2::ErrorKind, Database, DatabaseOptions, Value};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

struct Directory(PathBuf);
impl Directory {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("rusql-ro-{name}-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }
    fn files(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        self.0
            .read_dir()
            .unwrap()
            .map(|item| {
                let path = item.unwrap().path();
                let data = fs::read(&path).unwrap();
                (path, data)
            })
            .collect()
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn existing_only_opens_never_create_an_accidental_database() {
    let dir = Directory::new("absent");
    let path = dir.0.join("typo");
    assert!(Database::open_read_only(&path).is_err());
    assert!(Database::open_existing(&path).is_err());
    assert!(dir.files().is_empty());
    drop(Database::open(&path).unwrap());
    fs::remove_file(sidecar(&path, ".pages")).unwrap();
    let files = dir.files();
    assert!(Database::open_read_only(&path).is_err());
    assert!(Database::open_existing(&path).is_err());
    assert_eq!(dir.files(), files);
}

#[test]
fn readers_coexist_with_writer_and_keep_stable_snapshots() {
    let dir = Directory::new("locks");
    let path = dir.0.join("db");
    let mut db = Database::open(&path).unwrap();
    db.execute_batch("CREATE TABLE t(i INT); INSERT INTO t VALUES(1),(2)")
        .unwrap();
    let first_seq = db.snapshot().unwrap().commit_seq();
    // A read-only snapshot can open while the writer connection is live.
    let a = Database::open_read_only(&path).unwrap();
    let mut opts = DatabaseOptions::default();
    opts.execution_limits.max_output_rows = 1;
    let b = Database::open_read_only_with_options(&path, opts).unwrap();
    let c = a.clone();
    assert_eq!(a.commit_seq(), first_seq);
    assert_eq!(b.commit_seq(), first_seq);
    assert!(b.execute_sql("SELECT i FROM t").is_err());
    assert!(a.execute_sql("INSERT INTO t VALUES(3)").is_err());
    // Commits and checkpoint rotation do not change the pinned snapshots.
    db.execute_batch("INSERT INTO t VALUES(3)").unwrap();
    db.checkpoint().unwrap();
    let second_seq = db.snapshot().unwrap().commit_seq();
    assert!(second_seq > first_seq);
    assert_eq!(a.commit_seq(), first_seq);
    assert_eq!(b.commit_seq(), first_seq);
    assert_eq!(
        c.query("SELECT sum(i) FROM t")
            .unwrap()
            .next()
            .unwrap()
            .unwrap(),
        [Value::Integer(3)]
    );
    let d = Database::open_read_only(&path).unwrap();
    assert_eq!(d.commit_seq(), second_seq);
    assert_eq!(
        d.query("SELECT sum(i) FROM t")
            .unwrap()
            .next()
            .unwrap()
            .unwrap(),
        [Value::Integer(6)]
    );
    // A second writer is still excluded.
    assert_eq!(Database::open(&path).err().unwrap().kind, ErrorKind::Busy);
    drop(db);
    // Once the writer closes, a new writer may open while readers stay alive.
    let mut db = Database::open_existing(&path).unwrap();
    db.execute_batch("INSERT INTO t VALUES(4)").unwrap();
    assert_eq!(
        a.query("SELECT sum(i) FROM t")
            .unwrap()
            .next()
            .unwrap()
            .unwrap(),
        [Value::Integer(3)]
    );
    assert_eq!(
        d.query("SELECT sum(i) FROM t")
            .unwrap()
            .next()
            .unwrap()
            .unwrap(),
        [Value::Integer(6)]
    );
    let latest = Database::open_read_only(&path).unwrap();
    assert_eq!(
        latest
            .query("SELECT sum(i) FROM t")
            .unwrap()
            .next()
            .unwrap()
            .unwrap(),
        [Value::Integer(10)]
    );
    drop((a, b, c, d, latest, db));
    let files = dir.files();
    let reader = Database::open_read_only(&path).unwrap();
    assert_eq!(reader.commit_seq(), second_seq + 1);
    drop(reader);
    assert_eq!(dir.files(), files);
}

#[test]
fn long_reader_keeps_old_pages_safe_while_writer_churns_the_table() {
    let dir = Directory::new("retain");
    let path = dir.0.join("db");
    let mut db = Database::open(&path).unwrap();
    db.execute_batch("CREATE TABLE t(id INT PRIMARY KEY, body TEXT)")
        .unwrap();
    let original = "a".repeat(4000);
    db.execute_params(
        "INSERT INTO t VALUES(?, ?)",
        &[Value::Integer(1), Value::Text(original.clone())],
    )
    .unwrap();
    let old = Database::open_read_only(&path).unwrap();
    for round in 0..30 {
        let body = format!("{round}").repeat(4000);
        db.execute_params("UPDATE t SET body = ? WHERE id = 1", &[Value::Text(body)])
            .unwrap();
        if round % 7 == 0 {
            db.checkpoint().unwrap();
            let check = old
                .query("SELECT body FROM t WHERE id = 1")
                .unwrap()
                .next()
                .unwrap()
                .unwrap();
            assert_eq!(check, [Value::Text(original.clone())]);
        }
    }
    let old_row = old
        .query("SELECT body FROM t WHERE id = 1")
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(old_row, [Value::Text(original)]);
    let fresh = Database::open_read_only(&path).unwrap();
    let fresh_row = fresh
        .query("SELECT body FROM t WHERE id = 1")
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(fresh_row, [Value::Text("29".repeat(4000))]);
    drop((old, fresh));
    db.execute_params(
        "UPDATE t SET body = ? WHERE id = 1",
        &[Value::Text("after".repeat(1000))],
    )
    .unwrap();
    drop(db);
}

#[test]
fn writer_snapshot_survives_connection_close_and_keeps_pages_pinned() {
    let dir = Directory::new("outlive");
    let path = dir.0.join("db");
    let mut db = Database::open(&path).unwrap();
    db.execute_batch("CREATE TABLE t(id INT PRIMARY KEY, body TEXT)")
        .unwrap();
    let original = "z".repeat(5000);
    db.execute_params(
        "INSERT INTO t VALUES(?, ?)",
        &[Value::Integer(1), Value::Text(original.clone())],
    )
    .unwrap();
    let old = db.snapshot().unwrap();
    drop(db);
    let mut next = Database::open(&path).unwrap();
    for round in 0..20 {
        next.execute_params(
            "UPDATE t SET body = ? WHERE id = 1",
            &[Value::Text(format!("{round}").repeat(5000))],
        )
        .unwrap();
    }
    let row = old
        .query("SELECT body FROM t WHERE id = 1")
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(row, [Value::Text(original)]);
    drop(old);
    next.execute_params(
        "UPDATE t SET body = ? WHERE id = 1",
        &[Value::Text("last".into())],
    )
    .unwrap();
}

#[test]
fn reader_open_and_writer_commits_are_serialized_without_partial_views() {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    let dir = Directory::new("race");
    let path = dir.0.join("db");
    let mut db = Database::open(&path).unwrap();
    db.execute_batch(
        "CREATE TABLE t(id INT PRIMARY KEY, a INT, b INT); INSERT INTO t VALUES(1,1,1),(2,2,2)",
    )
    .unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let stop = done.clone();
    let reader_path = path.clone();
    let reader = std::thread::spawn(move || {
        let mut opens = 0usize;
        while !stop.load(Ordering::Relaxed) || opens == 0 {
            let snap = Database::open_read_only(&reader_path).unwrap();
            let mismatch = snap
                .query("SELECT COUNT(*) FROM t WHERE a != b")
                .unwrap()
                .next()
                .unwrap()
                .unwrap();
            assert_eq!(mismatch, [Value::Integer(0)]);
            let count = snap
                .query("SELECT COUNT(*) FROM t")
                .unwrap()
                .next()
                .unwrap()
                .unwrap();
            assert_eq!(count, [Value::Integer(2)]);
            opens += 1;
        }
    });
    for round in 0..25 {
        db.execute_params(
            "UPDATE t SET a = ?, b = ?",
            &[Value::Integer(round), Value::Integer(round)],
        )
        .unwrap();
        if round % 5 == 0 {
            db.checkpoint().unwrap();
        }
    }
    done.store(true, Ordering::Relaxed);
    reader.join().unwrap();
}

fn multiprocess_body(tag: &str) -> String {
    format!("{tag}-{}", "x".repeat(4000))
}

fn wait_for_file(path: &Path, label: &str) {
    let started = Instant::now();
    while !path.exists() {
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "timed out waiting for {label}: {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn mp_child(mode: &str, db: &Path) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "mvcc_multiprocess_child", "--nocapture"])
        .env("RUSQL_MVCC_CHILD", mode)
        .env("RUSQL_MVCC_DB", db)
        .stdout(Stdio::null());
    command
}

#[test]
fn mvcc_multiprocess_child() {
    let Ok(mode) = std::env::var("RUSQL_MVCC_CHILD") else {
        return;
    };
    let env_path = |name: &str| PathBuf::from(std::env::var(name).unwrap());
    let db_path = env_path("RUSQL_MVCC_DB");
    let ready = env_path("RUSQL_MVCC_READY");
    match mode.as_str() {
        "writer" => {
            let rounds: usize = std::env::var("RUSQL_MVCC_ROUNDS").unwrap().parse().unwrap();
            let done = env_path("RUSQL_MVCC_DONE");
            let mut db = Database::open(&db_path).unwrap();
            fs::write(&ready, b"writer-ready").unwrap();
            for round in 0..rounds {
                let body = multiprocess_body(&format!("child-writer-{round}"));
                db.execute_params("UPDATE t SET body = ? WHERE id = 1", &[Value::Text(body)])
                    .unwrap();
                if round % 5 == 0 {
                    db.checkpoint().unwrap();
                }
            }
            fs::write(&done, rounds.to_string()).unwrap();
        }
        "reader" => {
            let stop = env_path("RUSQL_MVCC_STOP");
            let report = env_path("RUSQL_MVCC_REPORT");
            let expected = fs::read_to_string(env_path("RUSQL_MVCC_EXPECT")).unwrap();
            let snapshot = Database::open_read_only(&db_path).unwrap();
            fs::write(&ready, b"reader-ready").unwrap();
            let started = Instant::now();
            let mut checks = 0usize;
            while !stop.exists() && started.elapsed() < Duration::from_secs(30) {
                let row = snapshot
                    .query("SELECT id, body FROM t ORDER BY id")
                    .unwrap()
                    .next()
                    .unwrap()
                    .unwrap();
                assert_eq!(row, vec![Value::Integer(1), Value::Text(expected.clone())]);
                let count = snapshot
                    .query("SELECT COUNT(*) FROM t")
                    .unwrap()
                    .next()
                    .unwrap()
                    .unwrap();
                assert_eq!(count, vec![Value::Integer(1)]);
                checks += 1;
                std::thread::sleep(Duration::from_millis(2));
            }
            fs::write(&report, checks.to_string()).unwrap();
        }
        other => panic!("unknown child mode: {other}"),
    }
}

#[test]
fn multiprocess_reader_and_writer_keep_isolated_snapshots() {
    let dir = Directory::new("multiprocess");
    let path = dir.0.join("db");
    let original = multiprocess_body("original");
    {
        let mut db = Database::open(&path).unwrap();
        db.execute_batch("CREATE TABLE t(id INT PRIMARY KEY, body TEXT)")
            .unwrap();
        db.execute_params(
            "INSERT INTO t VALUES(?, ?)",
            &[Value::Integer(1), Value::Text(original.clone())],
        )
        .unwrap();
    }
    // This process pins the original snapshot before any child starts.
    let old = Database::open_read_only(&path).unwrap();
    let check_old = |snapshot: &rusql::v2::Snapshot| {
        let rows = snapshot
            .query("SELECT id, body FROM t ORDER BY id")
            .unwrap()
            .map(|row| row.unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            rows,
            vec![vec![Value::Integer(1), Value::Text(original.clone())]]
        );
    };

    // Child process opens a writer and commits while this process reads.
    let writer_rounds = 25usize;
    let writer_ready = dir.0.join("writer-ready");
    let writer_done = dir.0.join("writer-done");
    let mut child = mp_child("writer", &path)
        .env("RUSQL_MVCC_READY", &writer_ready)
        .env("RUSQL_MVCC_DONE", &writer_done)
        .env("RUSQL_MVCC_ROUNDS", writer_rounds.to_string())
        .spawn()
        .unwrap();
    wait_for_file(&writer_ready, "writer child ready");
    let mut checks_while_writing = 0usize;
    loop {
        check_old(&old);
        checks_while_writing += 1;
        assert!(
            checks_while_writing < 10_000,
            "writer child did not finish in time"
        );
        if child.try_wait().unwrap().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(child.wait().unwrap().success(), "writer child failed");
    assert_eq!(
        fs::read_to_string(&writer_done).unwrap(),
        writer_rounds.to_string()
    );
    check_old(&old);
    let latest = multiprocess_body(&format!("child-writer-{}", writer_rounds - 1));
    {
        let current = Database::open_read_only(&path).unwrap();
        let row = current
            .query("SELECT body FROM t WHERE id = 1")
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        assert_eq!(row, vec![Value::Text(latest.clone())]);
    }

    // Child process keeps a snapshot while this process opens a writer, commits
    // and checkpoints; the child must keep reading its pinned version.
    let expect_path = dir.0.join("expect");
    fs::write(&expect_path, &latest).unwrap();
    let reader_ready = dir.0.join("reader-ready");
    let reader_stop = dir.0.join("reader-stop");
    let reader_report = dir.0.join("reader-report");
    let mut reader = mp_child("reader", &path)
        .env("RUSQL_MVCC_READY", &reader_ready)
        .env("RUSQL_MVCC_STOP", &reader_stop)
        .env("RUSQL_MVCC_REPORT", &reader_report)
        .env("RUSQL_MVCC_EXPECT", &expect_path)
        .spawn()
        .unwrap();
    wait_for_file(&reader_ready, "reader child ready");
    let mut db = Database::open(&path).unwrap();
    for round in 0..20 {
        let body = multiprocess_body(&format!("parent-writer-{round}"));
        db.execute_params("UPDATE t SET body = ? WHERE id = 1", &[Value::Text(body)])
            .unwrap();
        if round % 5 == 0 {
            db.checkpoint().unwrap();
        }
    }
    db.execute_batch("INSERT INTO t VALUES(2, 'extra')")
        .unwrap();
    let current = Database::open_read_only(&path).unwrap();
    let current_rows = current
        .query("SELECT id FROM t ORDER BY id")
        .unwrap()
        .map(|row| row.unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        current_rows,
        vec![vec![Value::Integer(1)], vec![Value::Integer(2)]]
    );
    fs::write(&reader_stop, b"stop").unwrap();
    assert!(reader.wait().unwrap().success(), "reader child failed");
    let checks: usize = fs::read_to_string(&reader_report).unwrap().parse().unwrap();
    assert!(checks > 0, "reader child made no snapshot checks");
    check_old(&old);
    assert_eq!(
        current
            .query("SELECT body FROM t WHERE id = 1")
            .unwrap()
            .next()
            .unwrap()
            .unwrap(),
        vec![Value::Text(multiprocess_body("parent-writer-19"))]
    );
}

#[test]
fn legacy_database_without_commit_gate_keeps_shared_owner_locks() {
    let dir = Directory::new("legacy");
    let path = dir.0.join("db");
    let mut db = Database::open(&path).unwrap();
    db.execute_batch("CREATE TABLE t(i INT); INSERT INTO t VALUES(1)")
        .unwrap();
    drop(db);
    fs::remove_file(sidecar(&path, ".gate.lock")).unwrap();
    let files = dir.files();
    let reader = Database::open_read_only(&path).unwrap();
    assert_eq!(dir.files(), files);
    assert_eq!(Database::open(&path).err().unwrap().kind, ErrorKind::Busy);
    assert_eq!(dir.files(), files);
    drop(reader);
    let db = Database::open(&path).unwrap();
    assert!(sidecar(&path, ".gate.lock").exists());
    drop(db);
}

#[test]
fn reads_replay_checkpoint_and_wal_without_truncation_or_manifest_repair() {
    let dir = Directory::new("tails");
    let path = dir.0.join("db");
    let mut db = Database::open(&path).unwrap();
    db.execute_batch("CREATE TABLE t(n INT PRIMARY KEY); INSERT INTO t VALUES(11)")
        .unwrap();
    db.checkpoint().unwrap();
    db.execute_batch("INSERT INTO t VALUES(22)").unwrap();
    let seq = db.snapshot().unwrap().commit_seq();
    drop(db);
    fs::remove_file(sidecar(&path, ".pages.root")).unwrap();
    for p in [&path, &sidecar(&path, ".pages")] {
        OpenOptions::new()
            .append(true)
            .open(p)
            .unwrap()
            .write_all(b"tail")
            .unwrap();
    }
    let files = dir.files();
    let snapshot = Database::open_read_only(&path).unwrap();
    assert_eq!(snapshot.commit_seq(), seq);
    assert_eq!(
        snapshot
            .query("SELECT sum(n) FROM t")
            .unwrap()
            .next()
            .unwrap()
            .unwrap(),
        [Value::Integer(33)]
    );
    drop(snapshot);
    assert_eq!(dir.files(), files);
    drop(Database::open_existing(&path).unwrap());
    assert!(sidecar(&path, ".pages.root").exists());
    assert_eq!(
        fs::metadata(&path).unwrap().len() + 4,
        files[&path].len() as u64
    );
}
