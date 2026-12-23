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
fn shared_reads_keep_both_locks_and_honor_limits() {
    let dir = Directory::new("locks");
    let path = dir.0.join("db");
    let mut db = Database::open(&path).unwrap();
    db.execute_batch("CREATE TABLE t(i INT); INSERT INTO t VALUES(1),(2)")
        .unwrap();
    assert_eq!(
        Database::open_read_only(&path).err().unwrap().kind,
        ErrorKind::Busy
    );
    drop(db);
    let files = dir.files();
    let a = Database::open_read_only(&path).unwrap();
    let mut opts = DatabaseOptions::default();
    opts.execution_limits.max_output_rows = 1;
    let b = Database::open_read_only_with_options(&path, opts).unwrap();
    let c = a.clone();
    assert!(b.execute_sql("SELECT i FROM t").is_err());
    assert!(a.execute_sql("INSERT INTO t VALUES(3)").is_err());
    assert_eq!(a.commit_seq(), b.commit_seq());
    drop((a, b));
    assert_eq!(Database::open(&path).err().unwrap().kind, ErrorKind::Busy);
    assert_eq!(
        c.query("SELECT sum(i) FROM t")
            .unwrap()
            .next()
            .unwrap()
            .unwrap(),
        [Value::Integer(3)]
    );
    drop(c);
    assert_eq!(dir.files(), files);
    let mut db = Database::open_existing(&path).unwrap();
    db.execute_batch("INSERT INTO t VALUES(3)").unwrap();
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
