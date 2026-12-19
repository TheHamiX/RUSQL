use rusql::{MemoryDatabase as Database, QueryResult, Value};

fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    let QueryResult::Select { rows, .. } = db.execute_sql(sql).unwrap().pop().unwrap() else {
        panic!("expected query")
    };
    rows
}

#[test]
fn ctes_reuse_prior_definitions_alias_columns_and_shadow_catalog_tables() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE valueset (n INT); INSERT INTO valueset VALUES (99)")
        .unwrap();
    assert_eq!(rows(&mut db, "WITH valueset(x) AS (SELECT 1 UNION ALL SELECT 2), doubled AS (SELECT x * 2 AS n FROM valueset) SELECT a.n, b.n FROM doubled a JOIN doubled b ON a.n = b.n ORDER BY a.n"), vec![vec![Value::Integer(2), Value::Integer(2)], vec![Value::Integer(4), Value::Integer(4)]]);
    assert_eq!(
        rows(&mut db, "SELECT n FROM valueset"),
        vec![vec![Value::Integer(99)]]
    );
    assert_eq!(
        rows(
            &mut db,
            "WITH c(n) AS (SELECT 1) SELECT n, (WITH c(n) AS (SELECT 2) SELECT n FROM c) FROM c"
        ),
        vec![vec![Value::Integer(1), Value::Integer(2)]]
    );
}

#[test]
fn invalid_ctes_are_rejected_even_when_unused_or_hidden_by_empty_inputs() {
    let mut db = Database::new();
    for sql in [
        "WITH RECURSIVE c AS (SELECT * FROM c) SELECT * FROM c",
        "WITH c AS (SELECT * FROM c) SELECT * FROM c",
        "WITH a AS (SELECT * FROM b), b AS (SELECT 1) SELECT * FROM a",
        "WITH c AS (SELECT 1), C AS (SELECT 2) SELECT * FROM c",
        "WITH c(a,b) AS (SELECT 1) SELECT * FROM c",
        "WITH c(a,A) AS (SELECT 1,2) SELECT * FROM c",
        "WITH bad AS (SELECT missing) SELECT 1",
        "WITH bad AS (DELETE FROM x) SELECT 1",
    ] {
        assert!(db.execute_sql(sql).is_err(), "{sql}");
    }
}

#[test]
fn cte_parameters_are_shared_and_read_transactions_see_pending_rows() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (n INT); BEGIN; INSERT INTO t VALUES (4)")
        .unwrap();
    assert_eq!(
        rows(
            &mut db,
            "WITH c AS (SELECT n FROM t) SELECT (SELECT n FROM c)"
        ),
        vec![vec![Value::Integer(4)]]
    );
    let statement = db
        .prepare("WITH c(n) AS (SELECT :x) SELECT n + (SELECT :x + :y) FROM c")
        .unwrap();
    let result = db
        .execute_prepared_named(
            &statement,
            &[(":x", Value::Integer(2)), (":y", Value::Integer(3))],
        )
        .unwrap();
    assert!(
        matches!(result, QueryResult::Select { rows, .. } if rows == vec![vec![Value::Integer(7)]])
    );
    db.rollback().unwrap();
    assert!(rows(&mut db, "WITH c AS (SELECT n FROM t) SELECT * FROM c").is_empty());
}
