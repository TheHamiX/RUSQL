//! Duplicate index hits must not reread or retain every matching BLOB.
use rusql::storage::io::{io_counters, reset_io_counters};
use rusql::v2::spill::Config;
use rusql::{Database, Value};

#[test]
fn overlapping_index_probes_sort_ids_before_loading_wide_rows() {
    let dir = std::env::temp_dir().join(format!("rusql-union-cost-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let mut db = Database::open(dir.join("db")).unwrap();
    db.execute_atomic("CREATE TABLE t(id INTEGER PRIMARY KEY, a INT, b INT, body BLOB); CREATE INDEX ta ON t(a); CREATE INDEX tb ON t(b)").unwrap();
    db.bulk_insert(
        "t",
        &[],
        (0..80).map(|i| {
            Ok(vec![
                Value::Integer(i),
                Value::Integer(i % 2),
                Value::Integer(i % 4),
                Value::Blob(vec![i as u8; 16384]),
            ])
        }),
    )
    .unwrap();
    db.set_spill_config(Config {
        run_bytes: 512,
        max_row_bytes: 65536,
        merge_fan_in: 3,
    });
    let sql = "SELECT id FROM t WHERE b=2 OR a=0";
    let plan = db
        .query(&format!("EXPLAIN QUERY PLAN {sql}"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert!(plan.last().unwrap().to_text().contains(" OR "), "{plan:?}");
    reset_io_counters();
    let rows = db
        .query(sql)
        .unwrap()
        .map(|r| r.unwrap()[0].clone())
        .collect::<Vec<_>>();
    let bytes = io_counters().read_bytes;
    assert_eq!(
        rows,
        (0..80).step_by(2).map(Value::Integer).collect::<Vec<_>>()
    );
    db.execute_sql("UPDATE t SET a=a+10 WHERE b=2 OR a=0")
        .unwrap();
    assert_eq!(db.query("SELECT id FROM t WHERE a=10").unwrap().count(), 40);
    assert_eq!(db.query("SELECT id FROM t WHERE a=20").unwrap().count(), 0);
    db.execute_sql("DELETE FROM t WHERE a=10 OR id IN (1,4,5)")
        .unwrap();
    assert_eq!(db.query("SELECT id FROM t").unwrap().count(), 38);
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
    // Five overflow pages per row and an allowance for index and tree pages.
    assert!(
        bytes < 230 * 4096,
        "read {bytes} bytes for 40 distinct hits"
    );
}
