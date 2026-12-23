//! Keep the process-wide I/O counters isolated from other tests.
use rusql::storage::io::{io_counters, reset_io_counters};
use rusql::{Database, Value};

fn cost(db: &mut Database, sql: &str) -> u64 {
    reset_io_counters();
    db.execute_batch(sql).unwrap();
    let bytes = io_counters().write_bytes;
    eprintln!("{sql} wrote {bytes} bytes");
    bytes
}

#[test]
fn ddl_leaves_unrelated_indexes_alone_and_batches_row_changes() {
    let dir = std::env::temp_dir().join(format!("rusql-schema-cost-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("db");
    let mut db = Database::open(&path).unwrap();
    db.execute_batch(
        "CREATE TABLE items(id INTEGER PRIMARY KEY, name TEXT, active INT);
        CREATE UNIQUE INDEX by_name ON items(lower(name));
        CREATE INDEX active_ids ON items(active,id) WHERE active=1",
    )
    .unwrap();
    db.bulk_insert(
        "items",
        &[],
        (0..4096).map(|n| {
            Ok(vec![
                Value::Integer(n),
                Value::Text(format!("Item-{n}")),
                Value::Integer(n % 2),
            ])
        }),
    )
    .unwrap();
    let pinned = db.snapshot().unwrap();
    db.begin().unwrap();
    let unrelated = cost(
        &mut db,
        "CREATE TABLE tasks(id INTEGER PRIMARY KEY, title TEXT)",
    );
    let empty_index = cost(&mut db, "CREATE INDEX task_title ON tasks(title)");
    let add = cost(&mut db, "ALTER TABLE items ADD COLUMN n INT DEFAULT 7");
    let row = db
        .query("SELECT id,n FROM items WHERE lower(name)='item-3055'")
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(row, [Value::Integer(3055), Value::Integer(7)]);
    let remove = cost(&mut db, "ALTER TABLE items DROP COLUMN n");
    db.commit().unwrap();
    assert!(pinned.query("SELECT * FROM tasks").is_err());
    db.begin().unwrap();
    let dropped = cost(&mut db, "DROP TABLE items");
    assert!(db.query("SELECT * FROM items").is_err());
    assert_eq!(
        pinned
            .query("SELECT id FROM items WHERE name='Item-3055'")
            .unwrap()
            .next()
            .unwrap()
            .unwrap(),
        [Value::Integer(3055)]
    );
    db.rollback().unwrap();
    drop((pinned, db));
    let mut options = Database::default_options();
    options.execution_limits.max_work_steps = 64;
    let mut limited = Database::open_with_options(&path, options).unwrap();
    let result = limited.execute_atomic("CREATE TABLE history(id INTEGER PRIMARY KEY, task INT); CREATE INDEX by_task ON history(task)");
    assert!(limited.execute_batch("DROP TABLE items").is_err());
    drop(limited);
    let db = Database::open(&path).unwrap();
    assert_eq!(
        db.query("PRAGMA integrity_check")
            .unwrap()
            .next()
            .unwrap()
            .unwrap(),
        [Value::Text("ok".into())]
    );
    assert_eq!(
        db.query("SELECT count(*) FROM items")
            .unwrap()
            .next()
            .unwrap()
            .unwrap(),
        [Value::Integer(4096)]
    );
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
    result.unwrap();
    assert!(unrelated < 128 * 1024 && empty_index < 128 * 1024);
    assert!(add < 1024 * 1024 && remove < 1024 * 1024 && dropped < 1536 * 1024);
}
