//! A full count needs only live leaf references, even for overflow rows.
use rusql::storage::io::{io_counters, reset_io_counters};
use rusql::v2::Options;
use rusql::{Database, QueryResult, Value};

#[test]
fn count_star_skips_overflow_pages_and_preserves_snapshot_and_query_limits() {
    let dir = std::env::temp_dir().join(format!("rusql-count-cost-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let file = dir.join("db");
    let mut db = Database::open(&file).unwrap();
    db.execute_batch("CREATE TABLE t(id INT PRIMARY KEY,v BLOB);CREATE TABLE empty(j INT)")
        .unwrap();
    db.bulk_insert(
        "t",
        &[],
        (0..128).map(|i| Ok(vec![Value::Integer(i), Value::Blob(vec![i as u8; 16384])])),
    )
    .unwrap();
    let snap = db.snapshot().unwrap();
    db.execute_batch("DELETE FROM t WHERE id<64").unwrap();
    reset_io_counters();
    let mut cursor = snap.query("SELECT COUNT(*) AS n FROM t AS old").unwrap();
    assert_eq!(cursor.columns(), ["n"]);
    assert_eq!(cursor.next().unwrap().unwrap(), [Value::Integer(128)]);
    assert!(cursor.next().is_none());
    drop(cursor);
    let result = db.execute_sql("SELECT COUNT(*) AS n FROM t").unwrap();
    assert_eq!(
        result[0],
        QueryResult::Select {
            columns: vec!["n".into()],
            rows: vec![vec![Value::Integer(64)]]
        }
    );
    let bytes = io_counters().read_bytes;
    for (sql, expected) in [
        ("SELECT count(*) FROM empty", 0),
        ("SELECT count(*) FROM t WHERE id<70", 6),
        ("SELECT count(*) FILTER(WHERE id=72) FROM t", 1),
        ("WITH t AS (SELECT 42 AS id) SELECT count(*) FROM t", 1),
    ] {
        assert_eq!(
            db.query(sql).unwrap().next().unwrap().unwrap(),
            [Value::Integer(expected)],
            "{sql}"
        );
    }
    drop((snap, db));
    for (byte_limit, row_limit, succeeds) in [
        (64 * (16384 + 8), 64, true),
        (64 * (16384 + 8) - 1, 64, false),
        (usize::MAX, 63, false),
    ] {
        let mut options = Options::default();
        options.query_limits.max_intermediate_bytes = byte_limit;
        options.query_limits.max_intermediate_rows = row_limit;
        let db = Database::open_with_options(&file, options).unwrap();
        assert_eq!(db.query("SELECT COUNT(*) FROM t").is_ok(), succeeds);
    }
    std::fs::remove_dir_all(dir).unwrap();
    assert!(
        bytes < 80 * 4096,
        "read {bytes} bytes counting rows with overflow payloads"
    );
}
