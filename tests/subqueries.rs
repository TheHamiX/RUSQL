use rusql::{MemoryDatabase as Database, QueryResult, Value};

fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    let QueryResult::Select { rows, .. } = db.execute_sql(sql).unwrap().pop().unwrap() else {
        panic!("expected query")
    };
    rows
}

#[test]
fn scalar_exists_and_in_queries_have_sql_null_and_cardinality_semantics() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (n INT); INSERT INTO t VALUES (1), (2), (NULL)")
        .unwrap();
    assert_eq!(rows(&mut db, "SELECT (SELECT n FROM t WHERE n = 1), (SELECT n FROM t WHERE FALSE), EXISTS(SELECT n FROM t), NOT EXISTS(SELECT n FROM t WHERE FALSE)"), vec![vec![Value::Integer(1), Value::Null, Value::Boolean(true), Value::Boolean(true)]]);
    assert_eq!(rows(&mut db, "SELECT 1 IN (SELECT n FROM t), 3 IN (SELECT n FROM t), 3 NOT IN (SELECT n FROM t), NULL IN (SELECT n FROM t WHERE FALSE), NULL NOT IN (SELECT n FROM t WHERE FALSE)"), vec![vec![Value::Boolean(true), Value::Null, Value::Null, Value::Boolean(false), Value::Boolean(true)]]);
    for sql in [
        "SELECT (SELECT n FROM t)",
        "SELECT (SELECT 1, 2)",
        "SELECT 1 IN (SELECT 1, 2)",
    ] {
        assert!(db.execute_sql(sql).is_err(), "{sql}");
    }
}

#[test]
fn correlated_queries_resolve_nearest_scope_and_work_in_nested_queries() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE parents (id INT); CREATE TABLE children (parent INT, n INT); INSERT INTO parents VALUES (1), (2), (3); INSERT INTO children VALUES (1, 10), (1, 20), (2, 30)").unwrap();
    assert_eq!(rows(&mut db, "SELECT p.id, (SELECT SUM(c.n) FROM children c WHERE c.parent = p.id) AS total FROM parents p WHERE EXISTS(SELECT 1 FROM children c WHERE c.parent = p.id) ORDER BY p.id"), vec![vec![Value::Integer(1), Value::Integer(30)], vec![Value::Integer(2), Value::Integer(30)]]);
    assert_eq!(rows(&mut db, "SELECT p.id FROM parents p WHERE p.id IN (SELECT c.parent FROM children c WHERE EXISTS(SELECT 1 WHERE c.parent = p.id)) ORDER BY p.id"), vec![vec![Value::Integer(1)], vec![Value::Integer(2)]]);
    assert_eq!(
        rows(
            &mut db,
            "SELECT p.id, (SELECT id FROM parents p WHERE id = 3) FROM parents p ORDER BY p.id"
        ),
        vec![
            vec![Value::Integer(1), Value::Integer(3)],
            vec![Value::Integer(2), Value::Integer(3)],
            vec![Value::Integer(3), Value::Integer(3)]
        ]
    );
}

#[test]
fn empty_sources_still_validate_nested_names_width_and_parameter_slots() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE empty (n INT); CREATE TABLE t (n INT)")
        .unwrap();
    for sql in [
        "SELECT (SELECT missing FROM t) FROM empty",
        "SELECT n FROM empty WHERE EXISTS(SELECT missing FROM t)",
        "SELECT (SELECT 1, 2) FROM empty",
        "SELECT n FROM empty WHERE n IN (SELECT 1, 2)",
        "SELECT (SELECT e.missing FROM t) FROM empty e",
        "SELECT (SELECT n FROM t a JOIN t b ON TRUE) FROM empty",
    ] {
        assert!(db.execute_sql(sql).is_err(), "{sql}");
    }
    let prepared = db
        .prepare("SELECT ?1 + (SELECT ?2) AS n WHERE EXISTS(SELECT ?3)")
        .unwrap();
    let result = db
        .execute_prepared(
            &prepared,
            &[Value::Integer(2), Value::Integer(3), Value::Integer(1)],
        )
        .unwrap();
    assert!(
        matches!(result, QueryResult::Select { rows, .. } if rows == vec![vec![Value::Integer(5)]])
    );
    assert!(db
        .execute_prepared(&prepared, &[Value::Integer(2)])
        .is_err());
}

#[test]
fn derived_tables_require_aliases_support_joins_and_preserve_mixed_values() {
    let mut db = Database::new();
    assert_eq!(rows(&mut db, "SELECT d.n, r.b FROM (SELECT 1 AS n UNION ALL SELECT 'text') d LEFT JOIN (SELECT 1 AS n, X'00FF' AS b) r ON d.n = r.n ORDER BY d.n"), vec![vec![Value::Integer(1), Value::Blob(vec![0, 255])], vec![Value::Text("text".into()), Value::Null]]);
    for sql in [
        "SELECT * FROM (SELECT 1)",
        "SELECT * FROM (SELECT missing) d",
        "SELECT * FROM (SELECT 1 AS n) d JOIN (SELECT 2 AS n) d ON TRUE",
    ] {
        assert!(db.execute_sql(sql).is_err(), "{sql}");
    }
}

#[test]
fn nested_query_errors_roll_back_atomic_batches_and_parser_depth_is_bounded() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (n INT); INSERT INTO t VALUES (1), (2)")
        .unwrap();
    let before = db.dump_sql().unwrap();
    assert!(db
        .execute_atomic("INSERT INTO t VALUES (3); SELECT (SELECT n FROM t)")
        .is_err());
    assert_eq!(db.dump_sql().unwrap(), before);
    let deep = format!("SELECT {}1{}", "(SELECT ".repeat(200), ")".repeat(200));
    assert!(db.execute_sql(&deep).unwrap_err().message.contains("limit"));
}

#[test]
fn exists_ignores_projection_values_but_preserves_aggregate_empty_input_and_pages() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (n INT); INSERT INTO t VALUES (1), (2)")
        .unwrap();
    assert_eq!(rows(&mut db, "SELECT EXISTS(SELECT 1 / 0 FROM t), EXISTS(SELECT SUM(n) FROM t WHERE FALSE), EXISTS(SELECT n FROM t LIMIT 0), EXISTS(SELECT n FROM t LIMIT 1 OFFSET 2)"), vec![vec![Value::Boolean(true), Value::Boolean(true), Value::Boolean(false), Value::Boolean(false)]]);
    assert!(db
        .execute_sql("SELECT EXISTS(SELECT missing FROM t)")
        .is_err());
}

#[test]
fn query_materialization_and_correlated_work_obey_configured_limits() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (n INT); INSERT INTO t VALUES (1), (2), (3)")
        .unwrap();
    db.set_query_limits(rusql::QueryLimits {
        max_intermediate_rows: 2,
        ..Default::default()
    });
    assert!(db
        .execute_sql("WITH c AS (SELECT n FROM t) SELECT * FROM c")
        .is_err());
    db.set_query_limits(Default::default());
    db.set_execution_limits(rusql::ExecutionLimits {
        max_work_steps: 10,
        ..Default::default()
    });
    assert!(db.execute_sql("SELECT (SELECT SUM(inner_t.n) FROM t inner_t WHERE inner_t.n <= outer_t.n) FROM t outer_t").is_err());
    db.set_execution_limits(rusql::ExecutionLimits {
        max_output_rows: 1,
        ..Default::default()
    });
    assert!(db.execute_sql("SELECT * FROM (SELECT n FROM t) d").is_err());
}

#[test]
fn direct_ast_nested_queries_have_depth_guards_before_execution() {
    use rusql::ast::{Expr, SelectItem, Statement};
    let mut statement = rusql::parser::parse_statements("SELECT 1")
        .unwrap()
        .pop()
        .unwrap();
    for _ in 0..140 {
        let Statement::Select(mut select) = rusql::parser::parse_statements("SELECT 1")
            .unwrap()
            .pop()
            .unwrap()
        else {
            unreachable!()
        };
        select.projections = vec![SelectItem::Expr {
            expr: Expr::ScalarSubquery(Box::new(statement)),
            alias: None,
        }];
        statement = Statement::Select(select);
    }
    let mut db = Database::new();
    assert!(db.execute(statement).unwrap_err().message.contains("limit"));
}

#[test]
fn grouped_queries_validate_outer_columns_used_inside_subqueries() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (n INT, g INT); INSERT INTO t VALUES (1, 1), (2, 1)")
        .unwrap();
    for sql in [
        "SELECT (SELECT t.n) FROM t GROUP BY g",
        "SELECT COUNT(*) FROM t HAVING EXISTS(SELECT 1 WHERE t.n = 1)",
        "SELECT g FROM t GROUP BY g ORDER BY (SELECT t.n)",
        "SELECT (SELECT (SELECT t.n)) FROM t GROUP BY g",
    ] {
        assert!(db.execute_sql(sql).is_err(), "{sql}");
    }
    assert_eq!(
        rows(&mut db, "SELECT g, (SELECT t.g) FROM t GROUP BY g"),
        vec![vec![Value::Integer(1), Value::Integer(1)]]
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT g, (SELECT n FROM t WHERE n = 2) FROM t GROUP BY g"
        ),
        vec![vec![Value::Integer(1), Value::Integer(2)]]
    );
    assert_eq!(
        rows(&mut db, "SELECT SUM((SELECT t.n)) FROM t"),
        vec![vec![Value::Integer(3)]]
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT (WITH c AS (SELECT t.g AS n) SELECT n FROM c) FROM t GROUP BY g"
        ),
        vec![vec![Value::Integer(1)]]
    );
}

#[test]
fn short_circuit_and_empty_outer_rows_skip_runtime_cardinality_but_keep_binding() {
    let mut db = Database::new();
    db.execute_sql(
        "CREATE TABLE t (n INT); CREATE TABLE empty (n INT); INSERT INTO t VALUES (1), (2)",
    )
    .unwrap();
    assert_eq!(rows(&mut db, "SELECT CASE WHEN FALSE THEN (SELECT n FROM t) ELSE 7 END, FALSE AND EXISTS(SELECT 1 / 0), TRUE OR (SELECT n FROM t)"), vec![vec![Value::Integer(7), Value::Boolean(false), Value::Boolean(true)]]);
    assert!(rows(&mut db, "SELECT (SELECT n FROM t) FROM empty").is_empty());
    assert!(db
        .execute_sql("SELECT CASE WHEN FALSE THEN (SELECT missing FROM t) ELSE 7 END")
        .is_err());
    assert_eq!(
        rows(&mut db, "SELECT SUM(n) IN (SELECT 3), COUNT(*) FROM t"),
        vec![vec![Value::Boolean(true), Value::Integer(2)]]
    );
}

#[test]
fn nested_limit_and_offset_keep_constant_only_scope_rules() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (n INT); INSERT INTO t VALUES (1)")
        .unwrap();
    for sql in [
        "SELECT (SELECT 1 LIMIT t.n) FROM t",
        "SELECT EXISTS(SELECT 1 OFFSET (SELECT t.n)) FROM t",
        "SELECT (SELECT 1 UNION SELECT 2 LIMIT t.n) FROM t",
    ] {
        assert!(db.execute_sql(sql).is_err(), "{sql}");
    }
    assert_eq!(
        rows(
            &mut db,
            "WITH c(n) AS (SELECT 1) SELECT (SELECT 7 LIMIT (SELECT n FROM c)) FROM t"
        ),
        vec![vec![Value::Integer(7)]]
    );
}

#[test]
fn dml_subqueries_use_statement_snapshot_and_errors_publish_no_rows() {
    let mut db = Database::new();
    db.execute_sql(
        "CREATE TABLE t (id INT PRIMARY KEY, n INT); INSERT INTO t VALUES (1, 10), (2, 20)",
    )
    .unwrap();
    db.execute_sql(
        "INSERT INTO t VALUES (3, (SELECT SUM(n) FROM t)), (4, (SELECT COUNT(*) FROM t))",
    )
    .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT n FROM t ORDER BY id"),
        vec![
            vec![Value::Integer(10)],
            vec![Value::Integer(20)],
            vec![Value::Integer(30)],
            vec![Value::Integer(2)]
        ]
    );
    db.execute_sql(
        "UPDATE t SET n = (SELECT SUM(inner_t.n) FROM t inner_t WHERE inner_t.id <= t.id)",
    )
    .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT n FROM t ORDER BY id"),
        vec![
            vec![Value::Integer(10)],
            vec![Value::Integer(30)],
            vec![Value::Integer(60)],
            vec![Value::Integer(62)]
        ]
    );
    let before = db.dump_sql().unwrap();
    assert!(db
        .execute_sql("UPDATE t SET n = (SELECT inner_t.n FROM t inner_t WHERE inner_t.id <= t.id)")
        .is_err());
    assert_eq!(db.dump_sql().unwrap(), before);
    db.execute_sql("DELETE FROM t WHERE EXISTS(SELECT 1 FROM t inner_t WHERE inner_t.id = t.id AND inner_t.n > 50)").unwrap();
    assert_eq!(
        rows(&mut db, "SELECT id FROM t ORDER BY id"),
        vec![vec![Value::Integer(1)], vec![Value::Integer(2)]]
    );
    db.execute_sql("CREATE TABLE empty (n INT)").unwrap();
    assert!(db
        .execute_sql("UPDATE empty SET n = (SELECT missing FROM t)")
        .is_err());
    assert!(db
        .execute_sql("DELETE FROM empty WHERE EXISTS(SELECT missing FROM t)")
        .is_err());
}

#[test]
fn insert_select_and_with_dml_share_parameters_constraints_and_atomicity() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE source (id INT, n INT); CREATE TABLE target (id INT PRIMARY KEY, n INT CHECK(n > 0)); INSERT INTO source VALUES (1, 10), (2, 20)").unwrap();
    db.execute_sql("INSERT INTO target SELECT id, n FROM source")
        .unwrap();
    let prepared = db.prepare("WITH c(n) AS (SELECT ?1) UPDATE target SET n = (SELECT n FROM c) WHERE id IN (SELECT ?2)").unwrap();
    db.execute_prepared(&prepared, &[Value::Integer(7), Value::Integer(1)])
        .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT n FROM target ORDER BY id"),
        vec![vec![Value::Integer(7)], vec![Value::Integer(20)]]
    );
    let before = db.dump_sql().unwrap();
    assert!(db
        .execute_sql("WITH c AS (SELECT 3 AS id, -1 AS n) INSERT INTO target SELECT id, n FROM c")
        .is_err());
    assert!(db.execute_atomic("WITH c AS (SELECT 3 AS id, 30 AS n) INSERT INTO target SELECT * FROM c; SELECT (SELECT n FROM target)").is_err());
    assert_eq!(db.dump_sql().unwrap(), before);
    db.execute_sql("WITH c AS (SELECT id FROM target WHERE n = 7) DELETE FROM target WHERE id IN (SELECT id FROM c)").unwrap();
    assert_eq!(
        rows(&mut db, "SELECT id FROM target"),
        vec![vec![Value::Integer(2)]]
    );
    for sql in [
        "CREATE TABLE bad (n INT CHECK (n IN (SELECT n FROM source)))",
        "ALTER TABLE target ADD CHECK (EXISTS(SELECT 1))",
    ] {
        assert!(db.execute_sql(sql).is_err(), "{sql}");
    }
}
