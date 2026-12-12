use rusql::{MemoryDatabase as Database, QueryResult, Value};

fn select(db: &mut Database, sql: &str) -> (Vec<String>, Vec<Vec<Value>>) {
    let results = db.execute_sql(sql).expect("query should succeed");
    match results.into_iter().last().unwrap() {
        QueryResult::Select { columns, rows } => (columns, rows),
        other => panic!("expected SELECT, got {other:?}"),
    }
}

fn int(n: i64) -> Value {
    Value::Integer(n)
}

fn text(s: &str) -> Value {
    Value::Text(s.to_string())
}

#[test]
fn create_insert_select_where_order_limit() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL, age INTEGER);")
        .unwrap();
    db.execute_sql(
        "INSERT INTO users (id, name, age) VALUES (1, 'Ada', 36), (2, 'Bob', 22), (3, 'Cy', 45);",
    )
    .unwrap();

    let (cols, rows) = select(
        &mut db,
        "SELECT name, age FROM users WHERE age > 25 ORDER BY age DESC;",
    );
    assert_eq!(cols, vec!["name", "age"]);
    assert_eq!(
        rows,
        vec![vec![text("Cy"), int(45)], vec![text("Ada"), int(36)]]
    );

    let (_, rows) = select(&mut db, "SELECT id FROM users ORDER BY id LIMIT 2;");
    assert_eq!(rows, vec![vec![int(1)], vec![int(2)]]);

    let (_, rows) = select(
        &mut db,
        "SELECT id FROM users ORDER BY id LIMIT 1 OFFSET 1;",
    );
    assert_eq!(rows, vec![vec![int(2)]]);
}

#[test]
fn aggregates_group_by_having() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE orders (region TEXT, amount INTEGER);")
        .unwrap();
    db.execute_sql(
        "INSERT INTO orders VALUES ('east', 10), ('east', 20), ('west', 5), ('west', 5), ('west', 5);",
    )
    .unwrap();

    let (cols, rows) = select(
        &mut db,
        "SELECT region, SUM(amount) AS total, COUNT(*) AS n FROM orders GROUP BY region ORDER BY region;",
    );
    assert_eq!(cols, vec!["region", "total", "n"]);
    assert_eq!(
        rows,
        vec![
            vec![text("east"), int(30), int(2)],
            vec![text("west"), int(15), int(3)],
        ]
    );

    let (_, rows) = select(
        &mut db,
        "SELECT region FROM orders GROUP BY region HAVING SUM(amount) > 20;",
    );
    assert_eq!(rows, vec![vec![text("east")]]);

    let (_, rows) = select(&mut db, "SELECT COUNT(*) FROM orders WHERE amount > 100;");
    assert_eq!(rows, vec![vec![int(0)]]);
}

#[test]
fn joins_and_aliases() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE a (id INTEGER, label TEXT);")
        .unwrap();
    db.execute_sql("CREATE TABLE b (id INTEGER, value TEXT);")
        .unwrap();
    db.execute_sql("INSERT INTO a VALUES (1, 'one'), (2, 'two');")
        .unwrap();
    db.execute_sql("INSERT INTO b VALUES (2, 'second');")
        .unwrap();

    let (_, rows) = select(
        &mut db,
        "SELECT a.label, b.value FROM a INNER JOIN b ON a.id = b.id;",
    );
    assert_eq!(rows, vec![vec![text("two"), text("second")]]);

    let (_, rows) = select(
        &mut db,
        "SELECT a.label, b.value FROM a LEFT JOIN b ON a.id = b.id ORDER BY a.id;",
    );
    assert_eq!(
        rows,
        vec![
            vec![text("one"), Value::Null],
            vec![text("two"), text("second")],
        ]
    );
}

#[test]
fn update_delete_and_unique_constraint() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT UNIQUE);")
        .unwrap();
    db.execute_sql("INSERT INTO t VALUES (1, 'a'), (2, 'b');")
        .unwrap();
    db.execute_sql("UPDATE t SET name = 'z' WHERE id = 2;")
        .unwrap();
    let (_, rows) = select(&mut db, "SELECT name FROM t ORDER BY id;");
    assert_eq!(rows, vec![vec![text("a")], vec![text("z")]]);

    assert!(db.execute_sql("INSERT INTO t VALUES (3, 'a');").is_err());
    assert!(db.execute_sql("INSERT INTO t VALUES (1, 'new');").is_err());

    db.execute_sql("DELETE FROM t WHERE id = 1;").unwrap();
    let (_, rows) = select(&mut db, "SELECT id FROM t;");
    assert_eq!(rows, vec![vec![int(2)]]);
}

#[test]
fn transaction_rollback() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (v INTEGER);").unwrap();
    db.execute_sql("BEGIN;").unwrap();
    db.execute_sql("INSERT INTO t VALUES (1);").unwrap();
    let (_, rows) = select(&mut db, "SELECT COUNT(*) FROM t;");
    assert_eq!(rows, vec![vec![int(1)]]);
    db.execute_sql("ROLLBACK;").unwrap();
    let (_, rows) = select(&mut db, "SELECT COUNT(*) FROM t;");
    assert_eq!(rows, vec![vec![int(0)]]);

    db.execute_sql("BEGIN;").unwrap();
    db.execute_sql("INSERT INTO t VALUES (7);").unwrap();
    db.execute_sql("COMMIT;").unwrap();
    let (_, rows) = select(&mut db, "SELECT v FROM t;");
    assert_eq!(rows, vec![vec![int(7)]]);
}

#[test]
fn persistence_roundtrip() {
    let dir = std::env::temp_dir();
    let path = dir.join(format!("rusql_test_{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut db = Database::open(&path).unwrap();
        db.execute_sql("CREATE TABLE kv (k TEXT PRIMARY KEY, v TEXT);")
            .unwrap();
        db.execute_sql("INSERT INTO kv VALUES ('hello', 'world');")
            .unwrap();
    }
    {
        let mut db = Database::open(&path).unwrap();
        let (_, rows) = select(&mut db, "SELECT v FROM kv WHERE k = 'hello';");
        assert_eq!(rows, vec![vec![text("world")]]);
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn expressions_functions_and_like() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (s TEXT, n INTEGER);")
        .unwrap();
    db.execute_sql("INSERT INTO t VALUES ('Hello', 3), ('World', -2);")
        .unwrap();

    let (_, rows) = select(
        &mut db,
        "SELECT UPPER(s), ABS(n), n * 2 FROM t WHERE s LIKE 'H%';",
    );
    assert_eq!(rows, vec![vec![text("HELLO"), int(3), int(6)]]);

    let (_, rows) = select(
        &mut db,
        "SELECT CASE WHEN n > 0 THEN 'pos' ELSE 'neg' END FROM t ORDER BY n;",
    );
    assert_eq!(rows, vec![vec![text("neg")], vec![text("pos")]]);

    let (_, rows) = select(&mut db, "SELECT COALESCE(NULL, 5), CAST('42' AS INTEGER);");
    assert_eq!(rows, vec![vec![int(5), int(42)]]);
}

#[test]
fn index_maps_follow_updates() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (id INTEGER PRIMARY KEY, code TEXT UNIQUE);")
        .unwrap();
    db.execute_sql("INSERT INTO t VALUES (1, 'a'), (2, 'b');")
        .unwrap();

    db.execute_sql("UPDATE t SET code = 'z' WHERE id = 1;")
        .unwrap();
    let (_, rows) = select(&mut db, "SELECT id FROM t WHERE code = 'z';");
    assert_eq!(rows, vec![vec![int(1)]]);
    let (_, rows) = select(&mut db, "SELECT id FROM t WHERE code = 'a';");
    assert!(rows.is_empty());

    // Swapping two unique values in one statement must be allowed.
    db.execute_sql("UPDATE t SET code = CASE WHEN id = 1 THEN 'b' ELSE 'a' END;")
        .unwrap();
    let (_, rows) = select(&mut db, "SELECT code FROM t ORDER BY id;");
    assert_eq!(rows, vec![vec![text("b")], vec![text("a")]]);

    // Two rows ending on the same value must be rejected.
    assert!(db.execute_sql("UPDATE t SET code = 'same';").is_err());

    // Primary key updates move the index entry too.
    db.execute_sql("UPDATE t SET id = 9 WHERE id = 1;").unwrap();
    let (_, rows) = select(&mut db, "SELECT code FROM t WHERE id = 9;");
    assert_eq!(rows, vec![vec![text("b")]]);
}

#[test]
fn index_is_used_and_kept_consistent() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (id INTEGER, name TEXT);")
        .unwrap();
    db.execute_sql("INSERT INTO t VALUES (1, 'a'), (2, 'b');")
        .unwrap();
    db.execute_sql("CREATE INDEX idx_id ON t (id);").unwrap();
    db.execute_sql("DELETE FROM t WHERE id = 1;").unwrap();
    let (_, rows) = select(&mut db, "SELECT name FROM t WHERE id = 2;");
    assert_eq!(rows, vec![vec![text("b")]]);
}
