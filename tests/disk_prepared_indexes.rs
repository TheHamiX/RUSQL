//! Run alone so other tests cannot change process-wide I/O counters.
use rusql::storage::io::{io_counters, reset_io_counters};
use rusql::{Database, Value};

fn scalar(db: &Database, sql: &str) -> Value {
    let rows = db
        .query(sql)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(rows.len(), 1, "{sql}");
    rows[0][0].clone()
}

#[test]
fn repeated_indexed_inserts_are_batched_with_immediate_constraints() {
    let dir = std::env::temp_dir().join(format!("rusql-prepared-indexes-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("db");
    let mut db = Database::open(&path).unwrap();
    db.execute_batch("CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, grp INT NOT NULL, label TEXT COLLATE NOCASE, UNIQUE(grp, label));
                      CREATE INDEX by_group ON t(grp);
                      INSERT INTO t VALUES (9, 5, 'before')").unwrap();
    let peer = db.connect().unwrap();
    let stmt = db
        .prepare("INSERT INTO t(label, grp) VALUES(?2, ?1)")
        .unwrap();
    let add = |db: &mut Database, group, label: &str| {
        db.execute_prepared(
            &stmt,
            &[Value::Integer(group), Value::Text(label.to_owned())],
        )
    };
    db.begin().unwrap();
    reset_io_counters();
    for i in 0..4096 {
        add(&mut db, i % 17, &format!("n{i}")).unwrap();
        assert_eq!(db.last_insert_rowid(), i + 10);
        if i == 40 {
            assert!(add(&mut db, 6, "N40").is_err());
            assert!(add(&mut db, 5, "BEFORE").is_err());
            assert!(db
                .execute_sql("INSERT INTO t VALUES(50, 3, 'different')")
                .is_err());
        }
    }
    assert!(add(&mut db, 0, "n0").is_err());
    assert!(add(&mut db, 15, "N4095").is_err());
    assert_eq!(scalar(&peer, "SELECT count(*) FROM t"), Value::Integer(1));
    db.commit().unwrap();
    let written = io_counters().write_bytes;
    eprintln!("indexed prepared page writes = {written} bytes");
    assert_eq!(
        scalar(&peer, "SELECT count(*) FROM t WHERE grp=5"),
        Value::Integer(242)
    );
    db.begin().unwrap();
    add(&mut db, 0, "N40").unwrap();
    assert_eq!(db.last_insert_rowid(), 4106);
    let old = db.snapshot().unwrap();
    db.savepoint("s").unwrap();
    add(&mut db, 3, "try").unwrap();
    db.rollback_to_savepoint("s").unwrap();
    db.release_savepoint("s").unwrap();
    add(&mut db, 3, "retry").unwrap();
    assert_eq!(db.last_insert_rowid(), 4107);
    db.execute_batch("INSERT INTO t(grp) VALUES (2); INSERT INTO t(grp) VALUES (2)")
        .unwrap();
    assert_eq!(old.scan_table("t").unwrap().count(), 4098);
    db.commit().unwrap();
    drop((peer, old, db));
    let mut db = Database::open(&path).unwrap();
    assert_eq!(
        scalar(&db, "SELECT count(*) FROM t WHERE label IS NULL"),
        Value::Integer(2)
    );
    assert_eq!(
        scalar(&db, "SELECT id FROM t WHERE grp=6 AND label='N40'"),
        Value::Integer(50)
    );
    assert_eq!(
        scalar(&db, "PRAGMA integrity_check"),
        Value::Text("ok".into())
    );
    db.begin().unwrap();
    add(&mut db, 2, "abort").unwrap();
    assert_eq!(db.last_insert_rowid(), 4110);
    db.rollback().unwrap();
    assert_eq!(
        scalar(&db, "SELECT count(*) FROM t WHERE label='abort'"),
        Value::Integer(0)
    );
    db.execute_sql("CREATE TABLE r(id INTEGER PRIMARY KEY, txt TEXT NOT NULL)")
        .unwrap();
    let make_script = |n| {
        (n..n + 1024)
            .map(|i| format!("INSERT INTO r VALUES({i},'a');"))
            .collect::<String>()
    };
    db.begin().unwrap();
    reset_io_counters();
    db.execute_atomic(&make_script(1)).unwrap();
    db.restore_sql(make_script(1025).as_bytes()).unwrap();
    db.savepoint("group").unwrap();
    db.execute_batch(&make_script(2049)).unwrap();
    db.rollback_to_savepoint("group").unwrap();
    db.execute_batch(&make_script(2049)).unwrap();
    db.release_savepoint("group").unwrap();
    db.commit().unwrap();
    let scripts_written = io_counters().write_bytes;
    eprintln!("script page writes = {scripts_written} bytes");
    assert_eq!(scalar(&db, "SELECT count(*) FROM r"), Value::Integer(3072));
    db.begin().unwrap();
    db.execute_batch("INSERT INTO r VALUES(3073,'prefix')")
        .unwrap();
    assert!(db
        .restore_sql(format!("{}THIS IS INVALID;", make_script(3074)).as_bytes())
        .is_err());
    assert!(db
        .execute_atomic(&format!(
            "{}INSERT INTO r VALUES(1,'repeated');",
            make_script(3074)
        ))
        .is_err());
    db.commit().unwrap();
    assert_eq!(scalar(&db, "SELECT count(*) FROM r"), Value::Integer(3073));
    assert_eq!(
        scalar(&db, "PRAGMA integrity_check"),
        Value::Text("ok".into())
    );
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
    assert!(
        scripts_written < 2 * 1024 * 1024,
        "atomic, restore and savepoint scripts wrote {scripts_written} bytes"
    );
    assert!(
        written < 4 * 1024 * 1024,
        "4096 prepared rows with three indexes wrote {written} bytes"
    );
}
