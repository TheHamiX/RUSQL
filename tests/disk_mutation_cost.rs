use rusql::storage::io::{io_counters, reset_io_counters};
use rusql::v2::spill::Config;
use rusql::{Database, QueryResult, Value};

#[test]
fn ordered_mutations_spill_and_batch_without_losing_matching_source_rows() {
    let dir = std::env::temp_dir().join(format!("rusql-mutation-cost-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let mut db = Database::open(dir.join("db")).unwrap();
    db.execute_atomic("CREATE TABLE t(id INT PRIMARY KEY, v INT, body TEXT); CREATE INDEX tv ON t(v); CREATE TABLE delta(k INT, n INT); INSERT INTO delta VALUES(1,100),(1,999),(2,200)").unwrap();
    db.bulk_insert(
        "t",
        &[],
        (0..1024).map(|i| {
            Ok(vec![
                Value::Integer(i),
                Value::Integer(i % 5),
                Value::Text("Z".repeat(100)),
            ])
        }),
    )
    .unwrap();
    db.execute_batch("CREATE TABLE copied(id INT PRIMARY KEY, v INT, body TEXT); CREATE INDEX cv ON copied(v); CREATE UNIQUE INDEX cf ON copied(lower(body)) WHERE v=9").unwrap();
    reset_io_counters();
    db.execute_batch("INSERT INTO copied SELECT * FROM t")
        .unwrap();
    let copied = io_counters().write_bytes;
    assert_eq!(
        db.query("SELECT id FROM copied WHERE v=2").unwrap().count(),
        205
    );
    assert!(db
        .execute_batch(
            "INSERT INTO copied SELECT id+1024,v,body FROM t UNION ALL SELECT id,v,body FROM t"
        )
        .is_err());
    assert!(db
        .execute_batch("INSERT INTO copied VALUES (2000,9,'One'), (2001,9,'one')")
        .is_err());
    assert_eq!(db.query("SELECT id FROM copied").unwrap().count(), 1024);
    let before = db.snapshot().unwrap();
    db.set_spill_config(Config {
        run_bytes: 2048,
        max_row_bytes: 4096,
        merge_fan_in: 4,
    });
    db.begin().unwrap();
    let changed = db.execute_sql("UPDATE t SET v=delta.n FROM delta WHERE t.v=delta.k ORDER BY t.id DESC LIMIT 3 OFFSET 1 RETURNING id, v").unwrap();
    let QueryResult::Select { rows, .. } = &changed[0] else {
        panic!()
    };
    assert_eq!(
        rows,
        &[[1021, 100], [1017, 200], [1016, 100]].map(|r| r.map(Value::Integer).to_vec())
    );
    db.savepoint("test").unwrap();
    reset_io_counters();
    db.execute_sql("UPDATE t SET v=v+1").unwrap();
    let updated = io_counters().write_bytes;
    assert_eq!(db.query("SELECT id FROM t WHERE v=101").unwrap().count(), 2);
    db.rollback_to_savepoint("test").unwrap();
    let deleted = db
        .execute_sql("DELETE FROM t ORDER BY v DESC, id LIMIT 2 RETURNING id")
        .unwrap();
    let QueryResult::Select { rows, .. } = &deleted[0] else {
        panic!()
    };
    assert_eq!(
        rows,
        &[[1017], [1016]].map(|r| r.map(Value::Integer).to_vec())
    );
    reset_io_counters();
    db.execute_sql("DELETE FROM t").unwrap();
    let removed = io_counters().write_bytes;
    db.commit().unwrap();
    assert_eq!(db.query("SELECT id FROM t").unwrap().count(), 0);
    assert_eq!(before.query("SELECT id FROM t").unwrap().count(), 1024);
    drop((db, before));
    std::fs::remove_dir_all(dir).unwrap();
    assert!(
        copied < 2 * 1024 * 1024,
        "INSERT SELECT wrote {copied} bytes"
    );
    assert!(
        updated < 4 * 1024 * 1024 && removed < 4 * 1024 * 1024,
        "update wrote {updated}, delete wrote {removed}"
    );
}
