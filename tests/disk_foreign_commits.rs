//! Count page visits separately from other processes' workloads.
use rusql::storage::pager::{cache_counters, reset_cache_counters};
use rusql::{Database, Value};

fn visits() -> u64 {
    let (hits, misses) = cache_counters();
    hits + misses
}

#[test]
fn reuse_checked_references_only_for_the_published_generation() {
    let dir = std::env::temp_dir().join(format!("rusql-fk-commits-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("db");
    let mut db = Database::open(&path).unwrap();
    db.execute_atomic(
        "CREATE TABLE other(id INTEGER PRIMARY KEY, data BLOB);
        CREATE TABLE teams(id INT PRIMARY KEY);
        CREATE TABLE tasks(id INT PRIMARY KEY,team INT REFERENCES teams(id));
        INSERT INTO teams VALUES(1),(2)",
    )
    .unwrap();
    db.bulk_insert(
        "other",
        &[],
        (0..128).map(|n| Ok(vec![Value::Integer(n), Value::Blob(vec![5; 8192])])),
    )
    .unwrap();
    db.bulk_insert(
        "tasks",
        &[],
        (0..256).map(|n| Ok(vec![Value::Integer(n), Value::Integer(1)])),
    )
    .unwrap();
    drop(db);
    let mut db = Database::open(&path).unwrap();
    let mut other = db.connect().unwrap();
    let insert = db.prepare("INSERT INTO tasks VALUES(?,2)").unwrap();
    reset_cache_counters();
    db.begin().unwrap();
    db.execute_prepared(&insert, &[Value::Integer(300)])
        .unwrap();
    db.commit().unwrap();
    let first = visits();
    reset_cache_counters();
    for id in 301..317 {
        let peer = if id % 2 == 0 { &mut db } else { &mut other };
        peer.begin().unwrap();
        peer.execute_prepared(&insert, &[Value::Integer(id)])
            .unwrap();
        peer.commit().unwrap();
    }
    let repeated = visits();
    reset_cache_counters();
    for id in 317..325 {
        db.execute_prepared(&insert, &[Value::Integer(id)]).unwrap();
    }
    let implicit = visits();
    reset_cache_counters();
    for id in 325..333 {
        db.begin().unwrap();
        db.execute_prepared(&insert, &[Value::Integer(id)]).unwrap();
        // A preview materializes a private snapshot, then may be discarded.
        drop(db.snapshot().unwrap());
        db.rollback().unwrap();
    }
    let discarded = visits();
    eprintln!(
        "pager visits: cold={first}, 16 explicit={repeated}, 8 implicit={implicit}, 8 discarded={discarded}"
    );

    assert!(db
        .execute_batch("INSERT INTO tasks VALUES(400,99)")
        .unwrap_err()
        .to_string()
        .contains("foreign key"));
    assert!(!db.in_transaction());
    db.begin().unwrap();
    assert!(db
        .execute_batch("INSERT INTO tasks VALUES(400,99)")
        .is_err());
    db.execute_batch("INSERT INTO tasks VALUES(400,2)").unwrap();
    db.rollback().unwrap();
    other
        .execute_batch("PRAGMA foreign_keys=OFF; INSERT INTO tasks VALUES(401,99)")
        .unwrap();
    // Repairing an unchecked generation privately must not certify it when
    // the writer discards the repair, even if commit_seq stays unchanged.
    db.execute_batch("BEGIN; INSERT INTO teams VALUES(99); ROLLBACK")
        .unwrap();
    db.execute_batch("BEGIN; SAVEPOINT s; INSERT INTO teams VALUES(99); ROLLBACK TO s")
        .unwrap();
    assert!(db.commit().unwrap_err().to_string().contains("foreign key"));
    db.rollback().unwrap();
    for sql in [
        "INSERT INTO tasks VALUES(402,2)",
        "INSERT INTO teams VALUES(3)",
    ] {
        assert!(db
            .execute_batch(sql)
            .unwrap_err()
            .to_string()
            .contains("foreign key"));
    }
    db.execute_batch("INSERT INTO teams VALUES(99)").unwrap();
    db.execute_batch("BEGIN; INSERT INTO tasks VALUES(402,99); COMMIT")
        .unwrap();
    other
        .execute_batch(
            "PRAGMA foreign_keys=ON; BEGIN; PRAGMA foreign_keys=OFF;
             INSERT INTO tasks VALUES(404,77); PRAGMA foreign_keys=ON",
        )
        .unwrap();
    assert!(other.commit().is_err());
    other.rollback().unwrap();
    db.execute_atomic("INSERT INTO tasks VALUES(405,77); INSERT INTO teams VALUES(77)")
        .unwrap();
    assert!(db
        .execute_atomic("INSERT INTO tasks VALUES(406,78)")
        .is_err());
    assert_eq!(other.query("PRAGMA foreign_key_check").unwrap().count(), 0);
    assert_eq!(db.query("SELECT id FROM tasks").unwrap().count(), 284);
    drop((db, other));
    std::fs::remove_dir_all(dir).unwrap();
    assert!(
        first < 720,
        "unrelated table read during validation: {first} visits"
    );
    assert!(
        repeated < 1000,
        "revalidated references on every commit: {repeated} visits"
    );
    assert!(
        implicit < 500,
        "revalidated references on every autocommit: {implicit} visits"
    );
    assert!(
        discarded < 500,
        "revalidated references on every discarded preview: {discarded} visits"
    );
}
