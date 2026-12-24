//! An agent should be able to inspect a database without creating or repairing it.
use rusql::storage::wal::sidecar;
use rusql::{v2::ErrorKind, Database, DatabaseOptions, Value};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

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
