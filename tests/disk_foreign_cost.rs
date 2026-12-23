//! Isolate physical read and write counts from other tests.
use rusql::storage::io::{io_counters, reset_io_counters};
use rusql::storage::pager::{cache_counters, reset_cache_counters};
use rusql::{Database, Value};

#[test]
fn parent_checks_avoid_blob_reads_and_repeated_whole_database_validation() {
    let dir = std::env::temp_dir().join(format!("rusql-fk-cost-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("db");
    let mut db = Database::open(&path).unwrap();
    db.execute_batch("CREATE TABLE p(k TEXT COLLATE NOCASE PRIMARY KEY,payload BLOB); CREATE TABLE c(id INTEGER PRIMARY KEY, owner TEXT REFERENCES p(k)); CREATE INDEX children ON c(owner COLLATE NOCASE)").unwrap();
    db.bulk_insert(
        "p",
        &[],
        (0..32).map(|i| {
            Ok(vec![
                Value::Text(format!("item{i}")),
                Value::Blob(vec![i; 16 * 1024]),
            ])
        }),
    )
    .unwrap();
    let stmt = db.prepare("INSERT INTO c VALUES(?1,?2)").unwrap();
    db.begin().unwrap();
    reset_io_counters();
    reset_cache_counters();
    for id in 0..128 {
        db.execute_prepared(
            &stmt,
            &[Value::Integer(id), Value::Text(format!("ITEM{}", id % 32))],
        )
        .unwrap();
    }
    assert!(db
        .execute_prepared(&stmt, &[Value::Integer(128), Value::Text("missing".into())])
        .is_err());
    db.commit().unwrap();
    let (hits, misses) = cache_counters();
    let writes = io_counters().write_bytes;
    eprintln!(
        "inserted rows, pager visits={}, written={writes}",
        hits + misses
    );
    drop(db);
    let db = Database::open(&path).unwrap();
    reset_io_counters();
    assert!(db
        .query("PRAGMA foreign_key_check")
        .unwrap()
        .next()
        .is_none());
    let reads = io_counters().read_bytes;
    eprintln!("read during cold foreign_key_check={reads}");
    assert_eq!(db.query("SELECT id FROM c").unwrap().count(), 128);
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
    assert!(reads < 128 * 1024, "a key-only check read {reads} bytes");
    assert!(
        hits + misses < 5000,
        "128 inserts visited {} pages",
        hits + misses
    );
    assert!(writes < 192 * 1024, "128 child rows wrote {writes} bytes");
}
