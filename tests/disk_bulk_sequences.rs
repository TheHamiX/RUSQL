use rusql::{Database, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "rusql-bulk-seq-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn open(&self) -> Database {
        Database::open(self.0.join("db")).unwrap()
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn ids(db: &Database, table: &str) -> Vec<i64> {
    db.query(&format!("SELECT id FROM {table} ORDER BY id"))
        .unwrap()
        .map(|v| match v.unwrap()[0] {
            Value::Integer(i) => i,
            ref other => panic!("{other:?}"),
        })
        .collect()
}
fn text(v: &str) -> Value {
    Value::Text(v.into())
}
const SCHEMA: &str =
    "CREATE TABLE docs(id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT UNIQUE, tag INT DEFAULT 7)";

#[test]
fn generated_and_supplied_ids_follow_the_persisted_high_water_mark() {
    let dir = Scratch::new();
    let mut db = dir.open();
    db.execute_batch(SCHEMA).unwrap();
    db.execute_batch("INSERT INTO docs(id,name) VALUES(8,'deleted'); DELETE FROM docs")
        .unwrap();
    let names = [String::from("name")];
    assert_eq!(
        db.bulk_insert("Docs", &names, [Ok(vec![text("ab")]), Ok(vec![text("cd")])])
            .unwrap(),
        2
    );
    assert_eq!(db.changes(), 2);
    assert_eq!(db.last_insert_rowid(), 10);
    assert_eq!(
        db.import_csv("docs", b"name,id\nfoo,20\nbar,\\N\nbaz,4\n".as_slice())
            .unwrap(),
        3
    );
    assert_eq!(db.last_insert_rowid(), 4);
    db.execute_batch("DELETE FROM docs WHERE id=21").unwrap();
    drop(db);
    let mut db = dir.open();
    db.execute_batch("INSERT INTO docs(name) VALUES ('last')")
        .unwrap();
    assert_eq!(db.last_insert_rowid(), 22);
    assert_eq!(ids(&db, "docs"), [4, 9, 10, 20, 22]);
    assert_eq!(
        db.query("SELECT id FROM docs WHERE tag=7").unwrap().count(),
        5
    );
}

#[test]
fn a_failed_stream_rolls_back_its_rows_and_counter_only() {
    let dir = Scratch::new();
    let mut db = dir.open();
    db.execute_batch(SCHEMA).unwrap();
    db.execute_batch(
        "INSERT INTO docs(name) VALUES('a'); BEGIN; INSERT INTO docs(name) VALUES('b')",
    )
    .unwrap();
    let peer = db.connect().unwrap();
    assert!(db
        .import_csv("docs", b"id,name\n300,first\n301,a\n".as_slice())
        .is_err());
    assert_eq!(ids(&db, "docs"), [1, 2]);
    db.savepoint("start").unwrap();
    db.import_csv("docs", b"id,name\n100,ok\n".as_slice())
        .unwrap();
    db.execute_batch("INSERT INTO docs(name) VALUES('follows')")
        .unwrap();
    assert_eq!(db.last_insert_rowid(), 101);
    assert_eq!(ids(&peer, "docs"), [1]);
    db.rollback_to_savepoint("start").unwrap();
    db.release_savepoint("start").unwrap();
    db.import_csv("docs", b"name\nend\n".as_slice()).unwrap();
    assert_eq!(db.last_insert_rowid(), 3);
    db.commit().unwrap();
    assert_eq!(ids(&peer, "docs"), [1, 2, 3]);
}

#[test]
fn overflow_aborts_the_whole_implicit_import_and_releases_the_writer() {
    let dir = Scratch::new();
    let mut db = dir.open();
    db.execute_batch(SCHEMA).unwrap();
    let mut peer = db.connect().unwrap();
    let err = db
        .import_csv(
            "docs",
            b"id,name\n9223372036854775807,maximum\n\\N,too_far\n".as_slice(),
        )
        .unwrap_err();
    assert!(err.to_string().contains("counter exhausted"), "{err}");
    assert!(!db.in_transaction());
    assert!(ids(&db, "docs").is_empty());
    peer.execute_batch("INSERT INTO docs(name) VALUES('next')")
        .unwrap();
    assert_eq!(ids(&db, "docs"), [1]);
}

#[test]
fn csv_obeys_temp_shadowing_and_explicit_main_names() {
    let dir = Scratch::new();
    let mut db = dir.open();
    db.execute_batch(SCHEMA).unwrap();
    db.execute_batch("CREATE TEMP TABLE docs(id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT UNIQUE, tag INT DEFAULT 5)").unwrap();
    db.import_csv("docs", b"id,name\n99,local\n".as_slice())
        .unwrap();
    assert!(ids(&db, "main.docs").is_empty());
    assert_eq!(ids(&db, "temp.docs"), [99]);
    assert!(db
        .import_csv("temp.docs", b"name\ntry\nlocal\n".as_slice())
        .is_err());
    assert_eq!(ids(&db, "temp.docs"), [99]);
    assert!(ids(&db, "main.docs").is_empty());
    db.import_csv("temp.docs", b"name\nsecond\n".as_slice())
        .unwrap();
    db.import_csv("main.docs", b"name\npersistent\n".as_slice())
        .unwrap();
    assert_eq!(ids(&db, "temp.docs"), [99, 100]);
    assert_eq!(ids(&db, "main.docs"), [1]);
    drop(db);
    assert_eq!(ids(&dir.open(), "docs"), [1]);
}
