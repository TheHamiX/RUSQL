//! Keep this in its own test process to isolate cumulative I/O counters.
use rusql::storage::io::{io_counters, reset_io_counters};
use rusql::{Database, Value};

fn ids(db: &Database) -> Vec<i64> {
    db.query("SELECT id FROM t ORDER BY id")
        .unwrap()
        .map(|row| {
            let Value::Integer(id) = row.unwrap()[0] else {
                panic!("expected id")
            };
            id
        })
        .collect()
}

#[test]
fn prepared_writes_share_pages_without_sharing_uncommitted_rows() {
    let dir = std::env::temp_dir().join(format!("rusql-prepared-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("db");
    let mut db = Database::open(&path).unwrap();
    db.execute_batch("CREATE TABLE t(id INTEGER PRIMARY KEY, value TEXT NOT NULL); INSERT INTO t VALUES(9,'original')").unwrap();
    let peer = db.connect().unwrap();
    let stmt = db.prepare("INSERT INTO t(value,id) VALUES(?2,?1)").unwrap();
    let add = |db: &mut Database, i| {
        db.execute_prepared(
            &stmt,
            &[Value::Integer(i), Value::Text(format!("value-{i}"))],
        )
    };
    db.begin().unwrap();
    add(&mut db, 10).unwrap();
    assert_eq!(db.changes(), 1);
    assert_eq!(db.last_insert_rowid(), 10);
    assert!(add(&mut db, 10).is_err());
    assert!(add(&mut db, 9).is_err());
    assert!(db
        .execute_prepared(&stmt, &[Value::Integer(11), Value::Null])
        .is_err());
    assert_eq!(ids(&peer), [9]);
    let old = db.snapshot().unwrap();
    assert!(add(&mut db, 10).is_err());
    add(&mut db, 11).unwrap();
    db.savepoint("middle").unwrap();
    add(&mut db, 12).unwrap();
    db.rollback_to_savepoint("middle").unwrap();
    db.release_savepoint("middle").unwrap();
    assert_eq!(ids(&db), [9, 10, 11]);
    assert_eq!(old.scan_table("t").unwrap().count(), 2);
    drop(old);
    add(&mut db, 12).unwrap();
    assert!(db
        .execute_atomic("INSERT INTO t VALUES(13,'a'); INSERT INTO t VALUES(12,'b')")
        .is_err());
    assert_eq!(ids(&db), [9, 10, 11, 12]);
    add(&mut db, 13).unwrap();
    assert!(db
        .restore_sql("INSERT INTO t VALUES(14,'a'); INSERT INTO t VALUES(13,'b');".as_bytes())
        .is_err());
    assert_eq!(ids(&db), [9, 10, 11, 12, 13]);
    add(&mut db, 14).unwrap();
    assert!(db
        .bulk_insert(
            "t",
            &[],
            [Ok(vec![
                Value::Integer(14),
                Value::Text("duplicate".into())
            ])]
        )
        .is_err());
    db.execute_sql("UPDATE t SET id=15 WHERE id=14").unwrap();
    assert_eq!(ids(&db), [9, 10, 11, 12, 13, 15]);
    assert_eq!(ids(&peer), [9]);
    db.rollback().unwrap();
    assert_eq!(ids(&db), [9]);
    reset_io_counters();
    db.begin().unwrap();
    for i in 10..=4105 {
        add(&mut db, i).unwrap();
    }
    assert!(add(&mut db, 11).is_err());
    assert!(add(&mut db, 4105).is_err());
    assert_eq!(ids(&peer), [9]);
    db.commit().unwrap();
    let writes = io_counters().write_bytes;
    assert_eq!(ids(&peer), (9..=4105).collect::<Vec<_>>());
    drop(peer);
    drop(db);
    let db = Database::open(&path).unwrap();
    let mut next = 9i64;
    let mut previous = 0u64;
    for item in db.snapshot().unwrap().scan_table("t").unwrap() {
        let (rid, row) = item.unwrap();
        assert!(rid > previous, "rows are ordered by internal row id");
        previous = rid;
        assert_eq!(row[0], Value::Integer(next));
        next += 1;
    }
    assert_eq!(next, 4106);
    assert_eq!(ids(&db), (9..=4105).collect::<Vec<_>>());
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
    assert!(
        writes < 2 * 1024 * 1024,
        "4096 prepared inserts wrote {writes} bytes"
    );
}
