use rusql::{MemoryDatabase as Database, QueryResult, Value};

fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    match db.execute_sql(sql).unwrap().pop().unwrap() {
        QueryResult::Select { rows, .. } => rows,
        r => panic!("{r:?}"),
    }
}

#[test]
fn invalid_columns_and_functions_fail_even_on_empty_sources() {
    let mut db = Database::new();
    db.execute_sql(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER); CREATE TABLE u (id INTEGER)",
    )
    .unwrap();
    for sql in [
        "SELECT missing FROM t",
        "SELECT id FROM t WHERE missing = 1",
        "SELECT wrong.id FROM t",
        "SELECT absent(id) FROM t",
        "SELECT ABS(id, n) FROM t",
        "SELECT SUM(DISTINCT *) FROM t",
        "SELECT id FROM t ORDER BY missing",
        "SELECT id FROM t WHERE id = NULL AND missing = 0",
        "SELECT id FROM t GROUP BY missing",
        "SELECT id FROM t JOIN u ON missing = 1",
        "SELECT id FROM t JOIN u ON t.id = u.id",
        "SELECT t.id FROM t AS x",
        "SELECT x.id FROM t AS x JOIN u AS x ON x.id = x.id",
        "UPDATE t SET n = missing",
        "UPDATE t SET n = 1 WHERE missing = 2",
        "DELETE FROM t WHERE missing = NULL",
    ] {
        assert!(db.execute_sql(sql).is_err(), "unexpected success: {sql}");
    }
}

#[test]
fn aggregates_must_be_placed_and_grouped_correctly() {
    let mut db = Database::new();
    db.execute_sql(
        "CREATE TABLE t (id INTEGER, n INTEGER); INSERT INTO t VALUES (1, 2), (1, 3), (2, 4)",
    )
    .unwrap();
    for sql in [
        "SELECT id, SUM(n) FROM t",
        "SELECT id FROM t WHERE COUNT(*) > 0",
        "SELECT id FROM t GROUP BY SUM(n)",
        "SELECT SUM(SUM(n)) FROM t",
        "SELECT COUNT(*) FROM t HAVING id > 0",
        "SELECT SUM(n) FROM t ORDER BY id",
        "SELECT n FROM t GROUP BY id",
        "UPDATE t SET n = SUM(n)",
        "DELETE FROM t WHERE COUNT(*) > 0",
        "SELECT n FROM t HAVING n > 1",
    ] {
        assert!(db.execute_sql(sql).is_err(), "unexpected success: {sql}");
    }
    assert_eq!(
        rows(
            &mut db,
            "SELECT id, SUM(n) AS total FROM t GROUP BY t.id HAVING SUM(n) > 4 ORDER BY total"
        ),
        vec![vec![Value::Integer(1), Value::Integer(5)]]
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT id + 1, SUM(n) FROM t GROUP BY id ORDER BY SUM(n)"
        ),
        vec![
            vec![Value::Integer(3), Value::Integer(4)],
            vec![Value::Integer(2), Value::Integer(5)]
        ]
    );
}

#[test]
fn indexed_and_unindexed_predicates_agree_for_all_mutations() {
    let mut db = Database::new();
    for table in ["scan", "indexed"] {
        db.execute_sql(&format!("CREATE TABLE {table} (a INTEGER, b INTEGER, label TEXT); INSERT INTO {table} VALUES (1, 2, 'keep'), (1, 3, 'other'), (2, 2, 'keep'), (NULL, 2, 'null'), (1, 2, 'other')")).unwrap();
    }
    db.execute_sql("CREATE INDEX ab ON indexed (a, b); CREATE INDEX a ON indexed (a); CREATE INDEX b ON indexed (b)").unwrap();
    for predicate in [
        "a = 1 AND b = 2",
        "a = 1 AND label = 'keep'",
        "a = 1 OR b = 2",
        "a = 1 OR label = 'keep'",
        "a = NULL OR b = 3",
        "(a = 1 OR b = 3) AND label = 'other'",
        "a = 1 AND a = 2",
    ] {
        let expected = rows(
            &mut db,
            &format!("SELECT a,b,label FROM scan WHERE {predicate} ORDER BY a,b,label"),
        );
        assert_eq!(
            rows(
                &mut db,
                &format!("SELECT a,b,label FROM indexed WHERE {predicate} ORDER BY a,b,label")
            ),
            expected,
            "{predicate}"
        );
    }
    for sql in [
        "UPDATE {table} SET label = 'changed' WHERE a = 1 AND b = 2 AND label = 'keep'",
        "DELETE FROM {table} WHERE a = 1 AND label = 'other'",
    ] {
        db.execute_sql(&sql.replace("{table}", "scan")).unwrap();
        db.execute_sql(&sql.replace("{table}", "indexed")).unwrap();
        let expected = rows(&mut db, "SELECT a,b,label FROM scan ORDER BY a,b,label");
        assert_eq!(
            rows(&mut db, "SELECT a,b,label FROM indexed ORDER BY a,b,label"),
            expected
        );
    }
}

#[test]
fn invalid_defaults_and_statement_failures_leave_tables_unchanged() {
    let mut db = Database::new();
    assert!(db
        .execute_sql("CREATE TABLE bad (n INTEGER DEFAULT 'no')")
        .is_err());
    assert!(db.table_names().is_empty());
    db.execute_sql("CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER NOT NULL DEFAULT '7'); INSERT INTO t (id) VALUES (1), (2)").unwrap();
    let before = rows(&mut db, "SELECT id,n FROM t ORDER BY id");
    for sql in [
        "INSERT INTO t VALUES (3, 3), (4, NULL)",
        "UPDATE t SET n = CASE WHEN id = 1 THEN 9 ELSE NULL END",
        "UPDATE t SET id = 1",
        "CREATE UNIQUE INDEX n ON t (n)",
    ] {
        assert!(db.execute_sql(sql).is_err(), "{sql}");
        assert_eq!(rows(&mut db, "SELECT id,n FROM t ORDER BY id"), before);
    }
}

#[test]
fn grouping_compares_bound_expressions_despite_optional_qualification() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (id INTEGER); INSERT INTO t VALUES (1), (1), (2)")
        .unwrap();
    let expected = vec![
        vec![Value::Integer(2), Value::Integer(2)],
        vec![Value::Integer(3), Value::Integer(1)],
    ];
    for sql in [
        "SELECT t.id + 1, COUNT(*) FROM t GROUP BY id + 1 ORDER BY t.id + 1",
        "SELECT id + 1, COUNT(*) FROM t GROUP BY t.id + 1 ORDER BY id + 1",
    ] {
        assert_eq!(rows(&mut db, sql), expected);
    }
}

#[test]
fn ordinal_ordering_is_resolved_and_empty_ast_index_names_are_rejected() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (n INTEGER); INSERT INTO t VALUES (2), (1)")
        .unwrap();
    assert!(db.execute_sql("SELECT n FROM t ORDER BY 1").is_ok());
    assert!(db.execute_sql("SELECT n FROM t ORDER BY 0").is_err());
    assert!(db.execute_sql("SELECT n FROM t ORDER BY 2").is_err());
    assert!(db
        .execute(rusql::ast::Statement::CreateIndex {
            name: String::new(),
            table: "t".into(),
            columns: vec!["n".into()],
            keys: Vec::new(),
            where_clause: None,
            unique: false,
            if_not_exists: false,
        })
        .is_err());
    db.execute_sql("CREATE INDEX good ON t (n)").unwrap();
    assert_eq!(
        rows(&mut db, "SELECT n FROM t ORDER BY n"),
        vec![vec![Value::Integer(1)], vec![Value::Integer(2)]]
    );
}

#[test]
fn repeated_identical_order_by_names_are_not_ambiguous() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (a INTEGER, b INTEGER); INSERT INTO t VALUES (2, 10), (1, 20)")
        .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT a, a FROM t ORDER BY a"),
        vec![
            vec![Value::Integer(1), Value::Integer(1)],
            vec![Value::Integer(2), Value::Integer(2)]
        ]
    );
    assert!(db
        .execute_sql("SELECT a AS x, b AS x FROM t ORDER BY x")
        .is_err());
    // `a` and `t.a` are one expression once unqualified names are resolved.
    assert_eq!(
        rows(&mut db, "SELECT a, t.a FROM t ORDER BY a"),
        vec![
            vec![Value::Integer(1), Value::Integer(1)],
            vec![Value::Integer(2), Value::Integer(2)]
        ]
    );
}

#[test]
fn range_predicates_use_index_candidates_consistently() {
    let mut db = Database::new();
    db.execute_sql(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER);
         INSERT INTO t VALUES (1, 10), (2, 20), (3, 30), (4, 40);
         CREATE INDEX v_idx ON t (v)",
    )
    .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT id FROM t WHERE v > 20 ORDER BY id"),
        vec![vec![Value::Integer(3)], vec![Value::Integer(4)]]
    );
    assert_eq!(
        rows(&mut db, "SELECT id FROM t WHERE 20 < v ORDER BY id"),
        vec![vec![Value::Integer(3)], vec![Value::Integer(4)]]
    );
    assert_eq!(
        rows(&mut db, "SELECT id FROM t WHERE v >= 20 ORDER BY id"),
        vec![
            vec![Value::Integer(2)],
            vec![Value::Integer(3)],
            vec![Value::Integer(4)]
        ]
    );
    assert_eq!(
        rows(&mut db, "SELECT id FROM t WHERE v < 30 ORDER BY id"),
        vec![vec![Value::Integer(1)], vec![Value::Integer(2)]]
    );
    assert_eq!(
        rows(&mut db, "SELECT id FROM t WHERE 30 >= v ORDER BY id"),
        vec![
            vec![Value::Integer(1)],
            vec![Value::Integer(2)],
            vec![Value::Integer(3)]
        ]
    );
    assert!(rows(&mut db, "SELECT id FROM t WHERE v > 100").is_empty());
    assert!(rows(&mut db, "SELECT id FROM t WHERE v > NULL").is_empty());
    db.execute_sql("UPDATE t SET v = v + 1 WHERE v <= 20")
        .unwrap();
    db.execute_sql("DELETE FROM t WHERE v < 20").unwrap();
    assert_eq!(
        rows(&mut db, "SELECT v FROM t ORDER BY id"),
        vec![
            vec![Value::Integer(21)],
            vec![Value::Integer(30)],
            vec![Value::Integer(40)]
        ]
    );
}

#[test]
fn distinct_ordering_must_reference_a_selected_expression() {
    let mut db = Database::new();
    db.execute_sql(
        "CREATE TABLE t (a INTEGER, b INTEGER); INSERT INTO t VALUES (1, 10), (1, 20), (2, 30)",
    )
    .unwrap();
    for sql in [
        "SELECT DISTINCT a FROM t ORDER BY b",
        "SELECT DISTINCT a FROM t ORDER BY b + 0",
        "SELECT DISTINCT a FROM t ORDER BY a + 1",
    ] {
        assert!(db.execute_sql(sql).is_err(), "unexpected success: {sql}");
    }
    assert_eq!(
        rows(&mut db, "SELECT DISTINCT a FROM t ORDER BY a DESC"),
        vec![vec![Value::Integer(2)], vec![Value::Integer(1)]]
    );
    assert_eq!(
        rows(&mut db, "SELECT DISTINCT a AS x FROM t ORDER BY x"),
        vec![vec![Value::Integer(1)], vec![Value::Integer(2)]]
    );
    assert_eq!(
        rows(&mut db, "SELECT DISTINCT t.a FROM t ORDER BY a"),
        vec![vec![Value::Integer(1)], vec![Value::Integer(2)]]
    );
}
