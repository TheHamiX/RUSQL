use rusql::{MemoryDatabase, QueryResult, Value};

fn memory_rows(db: &mut MemoryDatabase, sql: &str) -> Vec<Vec<Value>> {
    let QueryResult::Select { rows, .. } = db.execute_sql(sql).unwrap().pop().unwrap() else {
        panic!("expected SELECT");
    };
    rows
}

fn v2_rows(db: &mut rusql::v2::MemoryDatabase, sql: &str) -> Vec<Vec<Value>> {
    let QueryResult::Select { rows, .. } = db.execute_sql(sql).unwrap().pop().unwrap() else {
        panic!("expected SELECT");
    };
    rows
}

fn int(n: i64) -> Vec<Value> {
    vec![Value::Integer(n)]
}

#[test]
fn intersect_and_except_follow_left_to_right_value_equality() {
    let mut db = MemoryDatabase::new();
    // Operators have equal precedence and fold left to right: ((1,2,2) INTERSECT (2)) UNION ALL (3).
    assert_eq!(
        memory_rows(
            &mut db,
            "SELECT 1 AS n UNION ALL SELECT 2 UNION ALL SELECT 2 INTERSECT SELECT 2 UNION ALL SELECT 3"
        ),
        vec![int(2), int(3)]
    );
    assert_eq!(
        memory_rows(
            &mut db,
            "SELECT 1 AS n UNION ALL SELECT 2 UNION ALL SELECT 2 INTERSECT SELECT 2"
        ),
        vec![int(2)]
    );
    assert_eq!(
        memory_rows(
            &mut db,
            "SELECT 1 AS n UNION ALL SELECT 2 UNION ALL SELECT 2 EXCEPT SELECT 2"
        ),
        vec![int(1)]
    );
    // INTERSECT and EXCEPT return distinct rows, including NULL.
    assert_eq!(
        memory_rows(
            &mut db,
            "SELECT NULL AS n UNION ALL SELECT NULL EXCEPT SELECT 1"
        ),
        vec![vec![Value::Null]]
    );
    assert_eq!(
        memory_rows(
            &mut db,
            "SELECT NULL AS n UNION ALL SELECT NULL INTERSECT SELECT NULL"
        ),
        vec![vec![Value::Null]]
    );
    // Mixed chains fold left to right; the final ORDER BY applies to the result.
    assert_eq!(
        memory_rows(
            &mut db,
            "SELECT 1 AS n UNION SELECT 2 INTERSECT SELECT 2 UNION SELECT 3 ORDER BY n"
        ),
        vec![int(2), int(3)]
    );
    assert_eq!(
        memory_rows(
            &mut db,
            "SELECT 1 AS n UNION SELECT 2 EXCEPT SELECT 2 UNION ALL SELECT 4 ORDER BY n"
        ),
        vec![int(1), int(4)]
    );
    let mut db = rusql::v2::MemoryDatabase::new();
    assert_eq!(
        v2_rows(
            &mut db,
            "SELECT 1 AS n UNION ALL SELECT 2 UNION ALL SELECT 2 INTERSECT SELECT 2 ORDER BY n"
        ),
        vec![int(2)]
    );
    assert_eq!(
        v2_rows(
            &mut db,
            "SELECT 1 AS n EXCEPT SELECT 2 UNION SELECT 2 ORDER BY n"
        ),
        vec![int(1), int(2)]
    );
}

#[test]
fn intersect_and_except_validate_width_and_modifiers() {
    let mut db = MemoryDatabase::new();
    let error = db
        .execute_sql("SELECT 1 WHERE FALSE INTERSECT SELECT 1, 2")
        .unwrap_err();
    assert!(error.to_string().contains("width"), "{error}");
    let error = db
        .execute_sql("SELECT 1 EXCEPT SELECT 1 EXCEPT SELECT 1, 2")
        .unwrap_err();
    assert!(error.to_string().contains("width"), "{error}");
    let error = db
        .execute_sql("SELECT 1 INTERSECT DISTINCT SELECT 1")
        .unwrap_err();
    assert!(error.to_string().contains("INTERSECT DISTINCT"), "{error}");
    let error = db
        .execute_sql("SELECT 1 EXCEPT DISTINCT SELECT 1")
        .unwrap_err();
    assert!(error.to_string().contains("EXCEPT DISTINCT"), "{error}");
    let error = db
        .execute_sql("SELECT 1 AS a INTERSECT SELECT 1 ORDER BY missing")
        .unwrap_err();
    assert!(error.to_string().contains("ORDER BY"), "{error}");
}

#[test]
fn savepoints_roll_back_rows_and_schema_in_resident_engines() {
    for disk in [false, true] {
        let mut db = MemoryDatabase::new();
        let mut v2 = rusql::v2::MemoryDatabase::new();
        let sql = "BEGIN;\n\
            CREATE TABLE t(id INT PRIMARY KEY, v TEXT);\n\
            INSERT INTO t VALUES(1, 'a');\n\
            SAVEPOINT outer_sp;\n\
            INSERT INTO t VALUES(2, 'b');\n\
            CREATE TABLE extra(id INT);\n\
            SAVEPOINT inner_sp;\n\
            INSERT INTO t VALUES(3, 'c');\n\
            ROLLBACK TO inner_sp;\n\
            INSERT INTO t VALUES(4, 'd');\n\
            ROLLBACK TO SAVEPOINT outer_sp;\n\
            INSERT INTO t VALUES(5, 'e');\n\
            RELEASE SAVEPOINT outer_sp;\n\
            COMMIT;";
        let _ = disk;
        db.execute_sql(sql).unwrap();
        assert_eq!(
            memory_rows(&mut db, "SELECT id FROM t ORDER BY id"),
            vec![int(1), int(5)]
        );
        assert!(db.execute_sql("SELECT * FROM extra").is_err());
        v2.execute_sql(sql).unwrap();
        assert_eq!(
            v2_rows(&mut v2, "SELECT id FROM t ORDER BY id"),
            vec![int(1), int(5)]
        );
        assert!(v2.execute_sql("SELECT * FROM extra").is_err());
    }
}

#[test]
fn savepoint_outside_transaction_starts_one_and_errors_are_clear() {
    let mut db = MemoryDatabase::new();
    db.execute_sql(
        "CREATE TABLE t(id INT);\n\
         SAVEPOINT s;\n\
         INSERT INTO t VALUES(1);\n\
         ROLLBACK TO s;\n\
         INSERT INTO t VALUES(2);\n\
         RELEASE s;\n\
         COMMIT;",
    )
    .unwrap();
    assert_eq!(memory_rows(&mut db, "SELECT id FROM t"), vec![int(2)]);
    let error = db.execute_sql("RELEASE missing").unwrap_err();
    assert!(error.to_string().contains("no transaction"), "{error}");
    let error = db.execute_sql("ROLLBACK TO missing").unwrap_err();
    assert!(error.to_string().contains("no transaction"), "{error}");
    let error = db.execute_sql("ROLLBACK").unwrap_err();
    assert!(error.to_string().contains("no transaction"), "{error}");
    db.begin().unwrap();
    let error = db.execute_sql("ROLLBACK TO missing").unwrap_err();
    assert!(error.to_string().contains("no such savepoint"), "{error}");
    let error = db.execute_sql("RELEASE missing").unwrap_err();
    assert!(error.to_string().contains("no such savepoint"), "{error}");
    db.rollback().unwrap();
    // Savepoints inside an atomic batch are rejected.
    let error = db
        .execute_atomic("SAVEPOINT s; INSERT INTO t VALUES(3)")
        .unwrap_err();
    assert!(error.to_string().contains("transaction control"), "{error}");
    assert_eq!(memory_rows(&mut db, "SELECT id FROM t"), vec![int(2)]);
}

#[cfg(unix)]
#[test]
fn savepoints_work_on_the_disk_engine_and_survive_reopen() {
    use rusql::v2::disk::Database;
    let dir = std::env::temp_dir().join(format!("rusql-savepoint-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("db.db");
    let mut db = Database::open(&path).unwrap();
    db.execute_sql(
        "CREATE TABLE t(id INT PRIMARY KEY, v TEXT);\n\
         INSERT INTO t VALUES(1, 'a');\n\
         BEGIN;\n\
         SAVEPOINT outer_sp;\n\
         INSERT INTO t VALUES(2, 'b');\n\
         CREATE TABLE extra(id INT);\n\
         SAVEPOINT inner_sp;\n\
         INSERT INTO t VALUES(3, 'c');\n\
         ROLLBACK TO inner_sp;\n\
         INSERT INTO t VALUES(4, 'd');\n\
         ROLLBACK TO SAVEPOINT outer_sp;\n\
         INSERT INTO t VALUES(5, 'e');\n\
         COMMIT;",
    )
    .unwrap();
    let select = "SELECT id FROM t ORDER BY id";
    let collected = |db: &Database, sql: &str| {
        db.query(sql)
            .unwrap()
            .collect::<Vec<_>>()
            .into_iter()
            .map(|r| r.unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(collected(&db, select), vec![int(1), int(5)]);
    assert!(db.query("SELECT * FROM extra").is_err());
    assert!(db
        .execute_sql("RELEASE s")
        .unwrap_err()
        .to_string()
        .contains("no transaction"));
    db.begin().unwrap();
    assert!(db
        .execute_sql("ROLLBACK TO missing")
        .unwrap_err()
        .to_string()
        .contains("no such savepoint"));
    db.rollback().unwrap();
    assert!(db
        .execute_atomic("SAVEPOINT s; INSERT INTO t VALUES(9)")
        .unwrap_err()
        .to_string()
        .contains("transaction control"));
    // A savepoint outside a transaction starts one; RELEASE does not commit yet.
    db.execute_sql("SAVEPOINT auto; INSERT INTO t VALUES(6, 'f'); ROLLBACK TO auto; INSERT INTO t VALUES(7, 'g'); COMMIT")
        .unwrap();
    assert_eq!(collected(&db, select), vec![int(1), int(5), int(7)]);
    drop(db);
    let db = Database::open(&path).unwrap();
    assert_eq!(collected(&db, select), vec![int(1), int(5), int(7)]);
    drop(db);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[cfg(unix)]
#[test]
fn vacuum_reclaims_dead_pages_into_a_fresh_database() {
    use rusql::v2::disk::Database;
    let dir = std::env::temp_dir().join(format!("rusql-vacuum-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("db.db");
    let mut db = Database::open(&path).unwrap();
    db.execute_sql("CREATE TABLE t(id INT PRIMARY KEY, body TEXT)")
        .unwrap();
    db.begin().unwrap();
    for id in 1..=200i64 {
        db.execute_params(
            "INSERT INTO t VALUES(?, ?)",
            &[Value::Integer(id), Value::Text("x".repeat(400))],
        )
        .unwrap();
    }
    db.execute_sql("DELETE FROM t WHERE id > 5").unwrap();
    db.commit().unwrap();
    db.checkpoint().unwrap();
    let pages = |name: &str| {
        std::fs::metadata(dir.join(format!("{name}.pages")))
            .unwrap()
            .len()
    };
    let before = pages("db.db");
    // A live destination alias is rejected.
    assert!(db.vacuum(&path).is_err());
    let destination = dir.join("compact.db");
    db.vacuum(&destination).unwrap();
    let after = pages("compact.db");
    assert!(after < before, "compacted {after} should be below {before}");
    let compact = Database::open(&destination).unwrap();
    let rows = |db: &Database| -> Vec<Vec<Value>> {
        db.query("SELECT id FROM t ORDER BY id")
            .unwrap()
            .map(|row| row.unwrap())
            .collect()
    };
    let expected = vec![int(1), int(2), int(3), int(4), int(5)];
    assert_eq!(rows(&compact), expected);
    // The source remains complete and unchanged.
    assert_eq!(rows(&db), expected);
    drop(compact);
    drop(db);
    let db = Database::open(&path).unwrap();
    assert_eq!(rows(&db), expected);
    drop(db);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn recursive_ctes_iterate_with_union_all_and_union() {
    let counts = "WITH RECURSIVE nums(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM nums WHERE n < 5) SELECT n FROM nums ORDER BY n";
    let pairs = "WITH RECURSIVE r(x, y) AS (SELECT 1, 2 UNION ALL SELECT x + 1, y * 2 FROM r WHERE x < 3) SELECT x, y FROM r ORDER BY x";
    let mut db = MemoryDatabase::new();
    assert_eq!(
        memory_rows(&mut db, counts),
        vec![int(1), int(2), int(3), int(4), int(5)]
    );
    assert_eq!(
        memory_rows(&mut db, pairs),
        vec![
            vec![Value::Integer(1), Value::Integer(2)],
            vec![Value::Integer(2), Value::Integer(4)],
            vec![Value::Integer(3), Value::Integer(8)],
        ]
    );
    let mut v2 = rusql::v2::MemoryDatabase::new();
    assert_eq!(
        v2_rows(&mut v2, counts),
        vec![int(1), int(2), int(3), int(4), int(5)]
    );
    v2.execute_sql(
        "CREATE TABLE edges(a INT, b INT); INSERT INTO edges VALUES(1,2),(2,3),(3,1),(3,4)",
    )
    .unwrap();
    assert_eq!(
        v2_rows(
            &mut v2,
            "WITH RECURSIVE reach(n) AS (SELECT 1 UNION SELECT e.b FROM edges e JOIN reach r ON e.a = r.n) SELECT n FROM reach ORDER BY n"
        ),
        vec![int(1), int(2), int(3), int(4)]
    );
}

#[test]
fn recursive_ctes_reject_invalid_shapes_and_bound_iterations() {
    let mut db = MemoryDatabase::new();
    for (sql, needle) in [
        (
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT count(*) FROM r) SELECT * FROM r",
            "aggregate",
        ),
        (
            "WITH RECURSIVE r(n) AS (SELECT 1 INTERSECT SELECT n FROM r) SELECT * FROM r",
            "UNION",
        ),
        (
            "WITH RECURSIVE r(n) AS (SELECT n FROM r) SELECT * FROM r",
            "recursive CTE",
        ),
        (
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n FROM r) SELECT * FROM r",
            "iteration limit",
        ),
    ] {
        let error = db.execute_sql(sql).unwrap_err();
        assert!(error.to_string().contains(needle), "{sql}: {error}");
    }
    let mut v2 = rusql::v2::MemoryDatabase::new();
    let error = v2
        .execute_sql("WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n FROM r) SELECT * FROM r")
        .unwrap_err();
    assert!(error.to_string().contains("iteration limit"), "{error}");
}

#[cfg(unix)]
#[test]
fn recursive_ctes_run_on_the_disk_engine_and_in_with_dml() {
    use rusql::v2::disk::Database;
    let dir = std::env::temp_dir().join(format!("rusql-recursive-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("db.db");
    let mut db = Database::open(&path).unwrap();
    let rows = |db: &Database, sql: &str| -> Vec<Vec<Value>> {
        db.query(sql)
            .unwrap()
            .collect::<Vec<_>>()
            .into_iter()
            .map(|r| r.unwrap())
            .collect()
    };
    assert_eq!(
        rows(&db, "WITH RECURSIVE nums(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM nums WHERE n < 5) SELECT n FROM nums ORDER BY n"),
        vec![int(1), int(2), int(3), int(4), int(5)]
    );
    db.execute_sql(
        "CREATE TABLE edges(a INT, b INT); INSERT INTO edges VALUES(1,2),(2,3),(3,1),(3,4)",
    )
    .unwrap();
    assert_eq!(
        rows(&db, "WITH RECURSIVE reach(n) AS (SELECT 1 UNION SELECT e.b FROM edges e JOIN reach r ON e.a = r.n) SELECT n FROM reach ORDER BY n"),
        vec![int(1), int(2), int(3), int(4)]
    );
    db.execute_sql(
        "CREATE TABLE out(n INT);\
         WITH RECURSIVE nums(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM nums WHERE n < 4) INSERT INTO out SELECT n FROM nums;",
    )
    .unwrap();
    assert_eq!(
        rows(&db, "SELECT n FROM out ORDER BY n"),
        vec![int(1), int(2), int(3), int(4)]
    );
    let infinite = "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n FROM r) SELECT * FROM r";
    let message = match db.query(infinite) {
        Err(error) => error.to_string(),
        Ok(cursor) => cursor
            .filter_map(|row| row.err())
            .next()
            .expect("iteration error")
            .to_string(),
    };
    assert!(message.contains("iteration limit"), "{message}");
    drop(db);
    let db = Database::open(&path).unwrap();
    assert_eq!(
        rows(&db, "SELECT n FROM out ORDER BY n"),
        vec![int(1), int(2), int(3), int(4)]
    );
    drop(db);
    std::fs::remove_dir_all(&dir).unwrap();
}

fn window_seed(db: &mut MemoryDatabase) {
    db.execute_sql(
        "CREATE TABLE s(id INT PRIMARY KEY, team TEXT, score INT);\
         INSERT INTO s VALUES(1,'a',10),(2,'a',20),(3,'a',20),(4,'b',5),(5,'b',NULL),(6,'b',5);",
    )
    .unwrap();
}

#[test]
fn window_ranking_frames_and_validation_in_resident_engines() {
    let mut db = MemoryDatabase::new();
    window_seed(&mut db);
    assert_eq!(
        memory_rows(
            &mut db,
            "SELECT id, ROW_NUMBER() OVER (PARTITION BY team ORDER BY score DESC, id) AS rn,\
             RANK() OVER (PARTITION BY team ORDER BY score DESC) AS rk,\
             DENSE_RANK() OVER (PARTITION BY team ORDER BY score DESC) AS dr \
             FROM s ORDER BY id"
        ),
        vec![
            vec![
                Value::Integer(1),
                Value::Integer(3),
                Value::Integer(3),
                Value::Integer(2)
            ],
            vec![
                Value::Integer(2),
                Value::Integer(1),
                Value::Integer(1),
                Value::Integer(1)
            ],
            vec![
                Value::Integer(3),
                Value::Integer(2),
                Value::Integer(1),
                Value::Integer(1)
            ],
            vec![
                Value::Integer(4),
                Value::Integer(1),
                Value::Integer(1),
                Value::Integer(1)
            ],
            vec![
                Value::Integer(5),
                Value::Integer(3),
                Value::Integer(3),
                Value::Integer(2)
            ],
            vec![
                Value::Integer(6),
                Value::Integer(2),
                Value::Integer(1),
                Value::Integer(1)
            ],
        ]
    );
    // Running SUM includes peers in the current row's order group.
    assert_eq!(
        memory_rows(
            &mut db,
            "SELECT id, SUM(score) OVER (PARTITION BY team ORDER BY score) AS running FROM s ORDER BY id"
        ),
        vec![
            vec![Value::Integer(1), Value::Integer(10)],
            vec![Value::Integer(2), Value::Integer(50)],
            vec![Value::Integer(3), Value::Integer(50)],
            vec![Value::Integer(4), Value::Integer(10)],
            // NULL sorts before integers ascending, so its running frame is just that row.
            vec![Value::Integer(5), Value::Null],
            vec![Value::Integer(6), Value::Integer(10)],
        ]
    );
    // Without ORDER BY the whole partition is the frame; NULL input is skipped.
    assert_eq!(
        memory_rows(
            &mut db,
            "SELECT id, COUNT(*) OVER (PARTITION BY team) AS n, AVG(score) OVER (PARTITION BY team) AS a FROM s ORDER BY id"
        ),
        vec![
            vec![Value::Integer(1), Value::Integer(3), Value::Real(50.0 / 3.0)],
            vec![Value::Integer(2), Value::Integer(3), Value::Real(50.0 / 3.0)],
            vec![Value::Integer(3), Value::Integer(3), Value::Real(50.0 / 3.0)],
            vec![Value::Integer(4), Value::Integer(3), Value::Real(5.0)],
            vec![Value::Integer(5), Value::Integer(3), Value::Real(5.0)],
            vec![Value::Integer(6), Value::Integer(3), Value::Real(5.0)],
        ]
    );
    assert_eq!(
        memory_rows(
            &mut db,
            "SELECT id, ROW_NUMBER() OVER (ORDER BY id DESC) AS rn FROM s ORDER BY id"
        ),
        vec![
            vec![Value::Integer(1), Value::Integer(6)],
            vec![Value::Integer(2), Value::Integer(5)],
            vec![Value::Integer(3), Value::Integer(4)],
            vec![Value::Integer(4), Value::Integer(3)],
            vec![Value::Integer(5), Value::Integer(2)],
            vec![Value::Integer(6), Value::Integer(1)],
        ]
    );
    let mut v2 = rusql::v2::MemoryDatabase::new();
    v2.execute_sql(
        "CREATE TABLE s(id INT PRIMARY KEY, team TEXT, score INT);\
        INSERT INTO s VALUES(1,'a',10),(2,'a',20),(3,'a',20),(4,'b',5),(5,'b',NULL),(6,'b',5)",
    )
    .unwrap();
    let query = "SELECT id, ROW_NUMBER() OVER (PARTITION BY team ORDER BY score DESC, id) AS rn FROM s ORDER BY id";
    assert_eq!(
        v2_rows(&mut v2, query),
        vec![
            vec![Value::Integer(1), Value::Integer(3)],
            vec![Value::Integer(2), Value::Integer(1)],
            vec![Value::Integer(3), Value::Integer(2)],
            vec![Value::Integer(4), Value::Integer(1)],
            vec![Value::Integer(5), Value::Integer(3)],
            vec![Value::Integer(6), Value::Integer(2)],
        ]
    );
    for (sql, needle) in [
        (
            "SELECT id FROM s WHERE ROW_NUMBER() OVER () = 1",
            "not allowed here",
        ),
        (
            "SELECT team, COUNT(*) FROM s GROUP BY team HAVING ROW_NUMBER() OVER () = 1",
            "not allowed here",
        ),
        (
            "SELECT team, ROW_NUMBER() OVER () FROM s GROUP BY team",
            "cannot be combined",
        ),
        (
            "SELECT MEDIAN(score) OVER () FROM s",
            "unknown or unsupported",
        ),
        (
            "SELECT COUNT(DISTINCT score) OVER () FROM s",
            "DISTINCT is not supported",
        ),
        (
            "SELECT ROW_NUMBER(1) OVER () FROM s",
            "invalid argument count",
        ),
    ] {
        let error = db.execute_sql(sql).unwrap_err();
        assert!(error.to_string().contains(needle), "{sql}: {error}");
    }
}

#[cfg(unix)]
#[test]
fn window_functions_match_between_memory_and_disk() {
    use rusql::v2::disk::Database;
    let dir = std::env::temp_dir().join(format!("rusql-window-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    let mut db = Database::open(dir.join("db.db")).unwrap();
    db.execute_sql(
        "CREATE TABLE s(id INT PRIMARY KEY, team TEXT, score INT);\
        INSERT INTO s VALUES(1,'a',10),(2,'a',20),(3,'a',20),(4,'b',5),(5,'b',NULL),(6,'b',5)",
    )
    .unwrap();
    let mut memory = MemoryDatabase::new();
    window_seed(&mut memory);
    for sql in [
        "SELECT id, ROW_NUMBER() OVER (PARTITION BY team ORDER BY score DESC, id) AS rn FROM s ORDER BY id",
        "SELECT id, RANK() OVER (PARTITION BY team ORDER BY score DESC) AS rk, DENSE_RANK() OVER (PARTITION BY team ORDER BY score DESC) AS dr FROM s ORDER BY id",
        "SELECT id, SUM(score) OVER (PARTITION BY team ORDER BY score) AS running, COUNT(*) OVER (PARTITION BY team) AS n FROM s ORDER BY id",
        "SELECT id, ROW_NUMBER() OVER (ORDER BY id DESC) AS rn FROM s WHERE id <> 3 ORDER BY id",
    ] {
        let disk: Vec<Vec<Value>> = db
            .query(sql)
            .unwrap()
            .map(|row| row.unwrap())
            .collect();
        assert_eq!(disk, memory_rows(&mut memory, sql), "{sql}");
    }
    let error = db
        .query("SELECT id FROM s WHERE ROW_NUMBER() OVER () = 1")
        .err()
        .expect("window in WHERE rejected");
    assert!(error.to_string().contains("not allowed here"), "{error}");
    drop(db);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn intersect_all_except_all_ordinals_aliases_and_type_parameters() {
    let mut db = MemoryDatabase::new();
    db.execute_sql(
        "CREATE TABLE a(n INT); INSERT INTO a VALUES(1),(1),(2);\
         CREATE TABLE b(n INT); INSERT INTO b VALUES(1),(1),(1),(3);",
    )
    .unwrap();
    assert_eq!(
        memory_rows(
            &mut db,
            "SELECT n FROM a INTERSECT ALL SELECT n FROM b ORDER BY 1"
        ),
        vec![vec![Value::Integer(1)], vec![Value::Integer(1)]]
    );
    assert_eq!(
        memory_rows(
            &mut db,
            "SELECT n FROM a EXCEPT ALL SELECT n FROM b ORDER BY 1"
        ),
        vec![vec![Value::Integer(2)]]
    );
    assert_eq!(
        memory_rows(
            &mut db,
            "SELECT n FROM b EXCEPT ALL SELECT n FROM a ORDER BY 1"
        ),
        vec![vec![Value::Integer(1)], vec![Value::Integer(3)]]
    );
    assert_eq!(
        memory_rows(
            &mut db,
            "SELECT n FROM a INTERSECT SELECT n FROM b ORDER BY 1"
        ),
        vec![vec![Value::Integer(1)]]
    );
    // ORDER BY ordinal and alias in compound and plain SELECT.
    assert_eq!(
        memory_rows(&mut db, "SELECT n FROM b ORDER BY 1 DESC LIMIT 2"),
        vec![vec![Value::Integer(3)], vec![Value::Integer(1)]]
    );
    // GROUP BY ordinal and output alias.
    db.execute_sql("CREATE TABLE q(x INT, y TEXT); INSERT INTO q VALUES(1,'a'),(1,'b'),(2,'b')")
        .unwrap();
    let by_alias = memory_rows(
        &mut db,
        "SELECT y AS label, COUNT(*) AS c FROM q GROUP BY label ORDER BY 2 DESC, 1",
    );
    assert_eq!(
        by_alias,
        vec![
            vec![Value::Text("b".into()), Value::Integer(2)],
            vec![Value::Text("a".into()), Value::Integer(1)],
        ]
    );
    assert_eq!(
        memory_rows(
            &mut db,
            "SELECT y, COUNT(*) FROM q GROUP BY 1, y ORDER BY 1"
        ),
        vec![
            vec![Value::Text("a".into()), Value::Integer(1)],
            vec![Value::Text("b".into()), Value::Integer(2)],
        ]
    );
    for (sql, needle) in [
        ("SELECT n FROM b ORDER BY 0", "ORDER BY term out of range"),
        ("SELECT n FROM b ORDER BY 3", "ORDER BY term out of range"),
        (
            "SELECT n FROM b ORDER BY 1, 3",
            "ORDER BY term out of range",
        ),
        (
            "SELECT n FROM b UNION SELECT n FROM b ORDER BY 5",
            "out of range",
        ),
        (
            "SELECT y, COUNT(*) FROM q GROUP BY 0",
            "GROUP BY term out of range",
        ),
        (
            "SELECT y, COUNT(*) FROM q GROUP BY 3",
            "GROUP BY term out of range",
        ),
        (
            "SELECT COUNT(*) FROM q GROUP BY COUNT(*)",
            "is not allowed here",
        ),
    ] {
        let error = db.execute_sql(sql).unwrap_err();
        assert!(error.to_string().contains(needle), "{sql}: {error}");
    }
    // Type length/precision parameters parse and are ignored.
    db.execute_sql(
        "CREATE TABLE tp(id INTEGER(11) PRIMARY KEY, name VARCHAR(255) NOT NULL, price DECIMAL(10, 2), code CHAR(5));\
         INSERT INTO tp VALUES(1, 'ada', 1.5, 'x');",
    )
    .unwrap();
    assert_eq!(
        memory_rows(&mut db, "SELECT CAST(name AS VARCHAR(10)), price FROM tp"),
        vec![vec![Value::Text("ada".into()), Value::Real(1.5)]]
    );
    for sql in [
        "CREATE TABLE badc(x VARCHAR(-1))",
        "CREATE TABLE badc(x VARCHAR(abc))",
        "CREATE TABLE badc(x VARCHAR())",
        "CREATE TABLE badc(x VARCHAR(1, 2, 3))",
    ] {
        assert!(db.execute_sql(sql).is_err(), "{sql}");
    }
}

#[test]
fn window_frames_rows_and_range_in_resident_engines() {
    let mut db = MemoryDatabase::new();
    window_seed(&mut db);
    assert_eq!(
        memory_rows(
            &mut db,
            "SELECT id, SUM(score) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) AS r \
             FROM s WHERE team = 'a' ORDER BY id"
        ),
        vec![
            vec![Value::Integer(1), Value::Integer(10)],
            vec![Value::Integer(2), Value::Integer(30)],
            vec![Value::Integer(3), Value::Integer(40)],
        ]
    );
    // Shorthand `ROWS n PRECEDING` means BETWEEN n PRECEDING AND CURRENT ROW.
    assert_eq!(
        memory_rows(
            &mut db,
            "SELECT id, SUM(score) OVER (ORDER BY id ROWS 1 PRECEDING) AS r \
             FROM s WHERE team = 'a' ORDER BY id"
        ),
        vec![
            vec![Value::Integer(1), Value::Integer(10)],
            vec![Value::Integer(2), Value::Integer(30)],
            vec![Value::Integer(3), Value::Integer(40)],
        ]
    );
    assert_eq!(
        memory_rows(
            &mut db,
            "SELECT id, SUM(score) OVER (ORDER BY score ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) AS r \
             FROM s WHERE team = 'a' ORDER BY id"
        ),
        vec![
            vec![Value::Integer(1), Value::Integer(30)],
            vec![Value::Integer(2), Value::Integer(50)],
            vec![Value::Integer(3), Value::Integer(40)],
        ]
    );
    // Peers share the RANGE frame.
    assert_eq!(
        memory_rows(
            &mut db,
            "SELECT id, SUM(score) OVER (ORDER BY score RANGE BETWEEN 5 PRECEDING AND CURRENT ROW) AS r \
             FROM s WHERE team = 'a' ORDER BY id"
        ),
        vec![
            vec![Value::Integer(1), Value::Integer(10)],
            vec![Value::Integer(2), Value::Integer(40)],
            vec![Value::Integer(3), Value::Integer(40)],
        ]
    );
    // DESC order flips the offset direction; NULL order values are peers.
    assert_eq!(
        memory_rows(
            &mut db,
            "SELECT id, SUM(score) OVER (ORDER BY score DESC RANGE BETWEEN 5 PRECEDING AND CURRENT ROW) AS r \
             FROM s WHERE team = 'a' ORDER BY id"
        ),
        vec![
            vec![Value::Integer(1), Value::Integer(10)],
            vec![Value::Integer(2), Value::Integer(40)],
            vec![Value::Integer(3), Value::Integer(40)],
        ]
    );
    assert_eq!(
        memory_rows(
            &mut db,
            "SELECT id, SUM(score) OVER (ORDER BY score RANGE BETWEEN 1 PRECEDING AND CURRENT ROW) AS r \
             FROM s WHERE team = 'b' ORDER BY id"
        ),
        vec![
            vec![Value::Integer(4), Value::Integer(10)],
            vec![Value::Integer(5), Value::Null],
            vec![Value::Integer(6), Value::Integer(10)],
        ]
    );
    // Empty frame: no row precedes the first row.
    assert_eq!(
        memory_rows(
            &mut db,
            "SELECT id, COUNT(*) OVER (ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING) AS c \
             FROM s WHERE team = 'a' ORDER BY id"
        ),
        vec![
            vec![Value::Integer(1), Value::Integer(0)],
            vec![Value::Integer(2), Value::Integer(1)],
            vec![Value::Integer(3), Value::Integer(2)],
        ]
    );
    // ROWS without ORDER BY uses input order; window ORDER BY without frame is unchanged.
    assert_eq!(
        memory_rows(
            &mut db,
            "SELECT id, SUM(score) OVER (PARTITION BY team ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) AS r \
             FROM s ORDER BY id"
        ),
        vec![
            vec![Value::Integer(1), Value::Integer(50)],
            vec![Value::Integer(2), Value::Integer(50)],
            vec![Value::Integer(3), Value::Integer(50)],
            vec![Value::Integer(4), Value::Integer(10)],
            vec![Value::Integer(5), Value::Integer(10)],
            vec![Value::Integer(6), Value::Integer(10)],
        ]
    );
    for (sql, needle) in [
        (
            "SELECT SUM(score) OVER (ORDER BY id ROWS BETWEEN CURRENT ROW AND 1 PRECEDING) FROM s",
            "frame start must not come after frame end",
        ),
        (
            "SELECT SUM(score) OVER (ORDER BY id ROWS BETWEEN UNBOUNDED FOLLOWING AND UNBOUNDED FOLLOWING) FROM s",
            "frame start must not come after frame end",
        ),
        (
            "SELECT SUM(score) OVER (ORDER BY id ROWS BETWEEN 1 FOLLOWING AND 1 PRECEDING) FROM s",
            "frame start must not come after frame end",
        ),
        (
            "SELECT SUM(score) OVER (ORDER BY score, id RANGE BETWEEN 1 PRECEDING AND CURRENT ROW) FROM s",
            "exactly one ORDER BY term",
        ),
        (
            "SELECT SUM(score) OVER (ORDER BY id GROUPS BETWEEN 1 FOLLOWING AND 1 PRECEDING) FROM s",
            "frame start must not come after frame end",
        ),
        (
            "SELECT SUM(score) OVER (ORDER BY id ROWS BETWEEN -1 PRECEDING AND CURRENT ROW) FROM s",
            "expected window frame bound",
        ),
    ] {
        let error = db.execute_sql(sql).unwrap_err();
        assert!(error.to_string().contains(needle), "{sql}: {error}");
    }
    let mut v2 = rusql::v2::MemoryDatabase::new();
    v2.execute_sql(
        "CREATE TABLE s(id INT PRIMARY KEY, team TEXT, score INT);\
         INSERT INTO s VALUES(1,'a',10),(2,'a',20),(3,'a',20)",
    )
    .unwrap();
    assert_eq!(
        v2_rows(
            &mut v2,
            "SELECT id, SUM(score) OVER (ORDER BY score ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) AS r FROM s ORDER BY id"
        ),
        vec![
            vec![Value::Integer(1), Value::Integer(30)],
            vec![Value::Integer(2), Value::Integer(50)],
            vec![Value::Integer(3), Value::Integer(40)],
        ]
    );
}

#[cfg(unix)]
#[test]
fn disk_window_frames_ordinals_and_set_all_match_memory() {
    use rusql::v2::disk::Database;
    let dir = std::env::temp_dir().join(format!("rusql-step1-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    let mut db = Database::open(dir.join("db.db")).unwrap();
    db.execute_sql(
        "CREATE TABLE s(id INT PRIMARY KEY, team TEXT, score INT);\
         INSERT INTO s VALUES(1,'a',10),(2,'a',20),(3,'a',20),(4,'b',5),(5,'b',NULL),(6,'b',5);\
         CREATE TABLE a(n INT); INSERT INTO a VALUES(1),(1),(2);\
         CREATE TABLE b(n INT); INSERT INTO b VALUES(1),(1),(1),(3);",
    )
    .unwrap();
    let mut memory = MemoryDatabase::new();
    window_seed(&mut memory);
    memory
        .execute_sql("CREATE TABLE a(n INT); INSERT INTO a VALUES(1),(1),(2); CREATE TABLE b(n INT); INSERT INTO b VALUES(1),(1),(1),(3)")
        .unwrap();
    for sql in [
        "SELECT n FROM a INTERSECT ALL SELECT n FROM b ORDER BY 1",
        "SELECT n FROM a EXCEPT ALL SELECT n FROM b ORDER BY 1",
        "SELECT n FROM b EXCEPT ALL SELECT n FROM a ORDER BY 1",
        "SELECT n FROM b ORDER BY 1 DESC LIMIT 2",
        "SELECT team, COUNT(*) AS c FROM s GROUP BY 1 ORDER BY 2 DESC, 1",
        "SELECT team AS t, COUNT(*) AS c FROM s GROUP BY t ORDER BY c, t DESC",
        "SELECT id, SUM(score) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) AS r FROM s ORDER BY id",
        "SELECT id, SUM(score) OVER (PARTITION BY team ORDER BY score ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) AS r FROM s ORDER BY id",
        "SELECT id, SUM(score) OVER (ORDER BY score RANGE BETWEEN 5 PRECEDING AND CURRENT ROW) AS r FROM s ORDER BY id",
        "SELECT id, COUNT(*) OVER (ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING) AS c FROM s ORDER BY id",
        "SELECT id, ROW_NUMBER() OVER (PARTITION BY team ORDER BY score DESC, id ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS rn FROM s ORDER BY id",
    ] {
        let disk: Vec<Vec<Value>> = db
            .query(sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
            .map(|row| row.unwrap())
            .collect();
        assert_eq!(disk, memory_rows(&mut memory, sql), "{sql}");
    }
    db.execute_sql("CREATE TABLE tp(x VARCHAR(10), y DECIMAL(5, 2))")
        .unwrap();
    for sql in [
        "SELECT id FROM s ORDER BY 9",
        "SELECT SUM(score) OVER (ORDER BY id ROWS BETWEEN CURRENT ROW AND 1 PRECEDING) FROM s",
        "SELECT team, COUNT(*) FROM s GROUP BY COUNT(*)",
    ] {
        assert!(
            db.query(sql).is_err() || db.execute_sql(sql).is_err(),
            "{sql}"
        );
    }
    drop(db);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[cfg(unix)]
#[test]
fn disk_index_joins_match_scans_for_nulls_duplicates_and_numeric_types() {
    use rusql::v2::disk::Database;
    let dir = std::env::temp_dir().join(format!("rusql-index-join-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    let mut db = Database::open(dir.join("db.db")).unwrap();
    db.execute_sql(
        "CREATE TABLE l(id INT PRIMARY KEY, k INT);
         CREATE TABLE r(id INT PRIMARY KEY, k INT, v TEXT);
         CREATE TABLE r_flat(id INT PRIMARY KEY, k INT, v TEXT);
         INSERT INTO r VALUES(1, 10, 'a'), (2, 20, 'b'), (3, NULL, 'n'), (4, 10, 'c'), (5, 10, 'd');
         INSERT INTO r_flat VALUES(1, 10, 'a'), (2, 20, 'b'), (3, NULL, 'n'), (4, 10, 'c'), (5, 10, 'd');
         INSERT INTO l VALUES(1, 10), (2, 20), (3, 30), (4, NULL), (5, 10);
         CREATE INDEX r_k ON r(k);
         CREATE TABLE lr(k REAL);
         INSERT INTO lr VALUES(10.0), (20.0), (NULL);",
    )
    .unwrap();
    let rows = |db: &Database, sql: &str| -> Vec<Vec<Value>> {
        db.query(sql).unwrap().map(|row| row.unwrap()).collect()
    };
    let indexed = rows(
        &db,
        "SELECT l.id, r.id, r.v FROM l JOIN r ON l.k = r.k ORDER BY l.id, r.id",
    );
    let scanned = rows(
        &db,
        "SELECT l.id, r.id, r.v FROM l JOIN r_flat r ON l.k = r.k ORDER BY l.id, r.id",
    );
    assert_eq!(indexed, scanned);
    assert_eq!(indexed.len(), 7);
    let indexed_left = rows(
        &db,
        "SELECT l.id, r.id FROM l LEFT JOIN r ON r.k = l.k ORDER BY l.id, r.id",
    );
    let scanned_left = rows(
        &db,
        "SELECT l.id, r.id FROM l LEFT JOIN r_flat r ON r.k = l.k ORDER BY l.id, r.id",
    );
    assert_eq!(indexed_left, scanned_left);
    assert_eq!(indexed_left.len(), 9);
    // Cross-type numeric equality still finds integer keys through a REAL probe value.
    assert_eq!(
        rows(
            &db,
            "SELECT lr.k, r.v FROM lr JOIN r ON lr.k = r.k ORDER BY lr.k, r.id"
        )
        .len(),
        4
    );
    // A non-equality or composite condition falls back to a scan with equal results.
    assert_eq!(
        rows(
            &db,
            "SELECT l.id, r.id FROM l JOIN r ON l.k = r.k AND r.v <> 'a' ORDER BY l.id, r.id"
        ),
        rows(
            &db,
            "SELECT l.id, r.id FROM l JOIN r_flat r ON l.k = r.k AND r.v <> 'a' ORDER BY l.id, r.id"
        )
    );
    drop(db);
    std::fs::remove_dir_all(&dir).unwrap();
}
