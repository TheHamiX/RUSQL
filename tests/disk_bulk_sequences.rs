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

#[test]
fn generated_ids_follow_live_primary_keys_after_updates() {
    let dir = Scratch::new();
    let mut db = dir.open();
    db.execute_batch(SCHEMA).unwrap();
    db.execute_batch(
        "CREATE INDEX a_partial ON docs(id) WHERE id<10;
        INSERT INTO docs(name) VALUES ('first'); UPDATE docs SET id=500 WHERE id=1",
    )
    .unwrap();
    drop(db);
    let mut db = dir.open();
    db.begin().unwrap();
    let insert = db.prepare("INSERT INTO docs(name) VALUES(?)").unwrap();
    for (name, id) in [("second", 501), ("third", 502)] {
        db.execute_prepared(&insert, &[text(name)]).unwrap();
        assert_eq!(db.last_insert_rowid(), id);
    }
    db.savepoint("original").unwrap();
    db.execute_batch("UPDATE docs SET id=900 WHERE id=501")
        .unwrap();
    db.import_csv("docs", b"name\nfourth\n".as_slice()).unwrap();
    assert_eq!(db.last_insert_rowid(), 901);
    db.rollback_to_savepoint("original").unwrap();
    db.execute_batch(
        "UPDATE docs SET id=2000 WHERE id=501; DELETE FROM docs WHERE id=2000;
        INSERT INTO docs(name) SELECT 'next'",
    )
    .unwrap();
    assert_eq!(db.last_insert_rowid(), 503);
    db.commit().unwrap();
    db.execute_batch(
        "UPDATE docs SET id=1000 WHERE id=502; INSERT INTO docs(name) VALUES('fifth'),('sixth')",
    )
    .unwrap();
    assert_eq!(ids(&db, "docs"), [500, 503, 1000, 1001, 1002]);
    db.execute_batch("UPDATE docs SET id=9223372036854775807 WHERE id=503")
        .unwrap();
    assert!(db
        .execute_batch("INSERT INTO docs(name) VALUES('overflow')")
        .unwrap_err()
        .to_string()
        .contains("counter exhausted"));
    assert_eq!(ids(&db, "docs"), [500, 1000, 1001, 1002, i64::MAX]);
}

#[test]
fn generated_ids_see_updates_from_triggers_and_upserts() {
    let dir = Scratch::new();
    let mut db = dir.open();
    db.execute_batch(SCHEMA).unwrap();
    db.execute_batch(
        "CREATE TABLE events(n INT);
        CREATE TRIGGER renumber AFTER INSERT ON events BEGIN
            UPDATE docs SET id=new.n WHERE name='original';
            INSERT INTO docs(name) VALUES ('trigger');
        END;
        INSERT INTO docs(name) VALUES ('original'); INSERT INTO events VALUES (198);",
    )
    .unwrap();
    assert_eq!(ids(&db, "docs"), [198, 199]);
    db.execute_batch(
        "INSERT INTO docs(name) VALUES ('trigger') ON CONFLICT(name) DO UPDATE SET id=300;
        INSERT INTO docs(name) VALUES ('final')",
    )
    .unwrap();
    assert_eq!(ids(&db, "docs"), [198, 300, 301]);
}

#[test]
fn trigger_inserts_on_the_same_table_advance_the_outer_counter() {
    let dir = Scratch::new();
    let mut db = dir.open();
    db.execute_batch(SCHEMA).unwrap();
    db.execute_batch(
        "CREATE TRIGGER duplicate AFTER INSERT ON docs WHEN new.tag=1 BEGIN
            INSERT INTO docs(name,tag) VALUES(new.name||'-copy',2);
        END;
        INSERT INTO docs(name,tag) VALUES('first',1),('second',1)",
    )
    .unwrap();
    assert_eq!(ids(&db, "docs"), [1, 2, 3, 4]);
    db.execute_batch("DELETE FROM docs").unwrap();
    drop(db);
    let mut db = dir.open();
    db.execute_batch("INSERT INTO docs(name) VALUES('last')")
        .unwrap();
    assert_eq!(ids(&db, "docs"), [5]);
}
