//! Run alone because the I/O counters cover the entire test process.
use rusql::storage::io::{io_counters, reset_io_counters};
use rusql::{Database, Value};

#[test]
fn create_as_batches_inferred_rows_without_rewriting_existing_indexes() {
    let dir = std::env::temp_dir().join(format!("rusql-ctas-cost-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("db");
    let mut db = Database::open(&path).unwrap();
    db.execute_batch("CREATE TABLE src(n INTEGER PRIMARY KEY, s TEXT); CREATE UNIQUE INDEX src_lower ON src(lower(s))").unwrap();
    db.bulk_insert(
        "src",
        &[],
        (0..4096).map(|n| Ok(vec![Value::Integer(n), Value::Text(format!("Item-{n}"))])),
    )
    .unwrap();
    let peer = db.connect().unwrap();
    db.begin().unwrap();
    reset_io_counters();
    db.execute_batch(
        "CREATE TABLE copied AS WITH source AS (SELECT n, s FROM src) SELECT n,s FROM source",
    )
    .unwrap();
    let written = io_counters().write_bytes;
    eprintln!("inferred CTAS wrote {written} bytes");
    assert!(peer.query("SELECT n FROM copied").is_err());
    db.commit().unwrap();
    drop((peer, db));
    let mut db = Database::open(&path).unwrap();
    let scalar = |db: &Database, sql: &str| db.query(sql).unwrap().next().unwrap().unwrap();
    assert_eq!(
        scalar(&db, "SELECT count(*), sum(n) FROM copied"),
        [Value::Integer(4096), Value::Integer(4095 * 2048)]
    );
    assert_eq!(
        scalar(&db, "SELECT n FROM src WHERE lower(s)='item-3055'"),
        [Value::Integer(3055)]
    );
    db.execute_batch("CREATE TABLE mixed AS SELECT key, value FROM json_each('[null,2,3.5,4]')")
        .unwrap();
    assert_eq!(
        scalar(
            &db,
            "SELECT typeof(key),typeof(value),value FROM mixed WHERE key=1"
        ),
        [
            Value::Text("integer".into()),
            Value::Text("real".into()),
            Value::Real(2.0)
        ]
    );
    assert!(db
        .execute_batch("CREATE TABLE bad AS SELECT value FROM jsonb_each('[1,{}]')")
        .is_err());
    assert!(db.query("SELECT * FROM bad").is_err());
    assert_eq!(
        scalar(&db, "PRAGMA integrity_check"),
        [Value::Text("ok".into())]
    );
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
    assert!(written < 1024 * 1024, "CTAS page writes = {written}");
}
