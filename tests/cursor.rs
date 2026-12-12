use rusql::{ExecutionLimits, MemoryDatabase as Database, QueryLimits, Value};
fn collected(cursor: rusql::QueryCursor) -> Vec<Vec<Value>> {
    cursor.collect::<rusql::Result<Vec<_>>>().unwrap()
}
#[test]
fn simple_select_streams_and_owns_immutable_snapshot() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t(n INT);INSERT INTO t VALUES(1),(2),(3)")
        .unwrap();
    let mut cursor = db.query("SELECT n+1 AS next FROM t WHERE n>1").unwrap();
    assert!(cursor.is_streaming());
    assert_eq!(cursor.columns(), ["next"]);
    assert_eq!(cursor.next().unwrap().unwrap(), vec![Value::Integer(3)]);
    db.execute_sql("UPDATE t SET n=99;DROP TABLE t").unwrap();
    drop(db);
    assert_eq!(cursor.next().unwrap().unwrap(), vec![Value::Integer(4)]);
    assert!(cursor.next().is_none());
    assert!(cursor.next().is_none());
}
#[test]
fn stream_does_not_evaluate_later_projection_rows_until_next() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t(n INT);INSERT INTO t VALUES(1),(0)")
        .unwrap();
    let mut cursor = db.query("SELECT 10/n AS result FROM t").unwrap();
    assert!(cursor.is_streaming());
    assert_eq!(cursor.next().unwrap().unwrap(), vec![Value::Integer(10)]);
    assert!(cursor
        .next()
        .unwrap()
        .unwrap_err()
        .to_string()
        .contains("zero"));
    assert!(cursor.next().is_none());
    assert!(cursor.next().is_none());
}
#[test]
fn owned_prepared_parameters_rebind_and_names_survive_handles() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t(n INT);INSERT INTO t VALUES(1),(2)")
        .unwrap();
    let prepared = db
        .prepare("SELECT :add+n AS result FROM t WHERE n>:min LIMIT :limit")
        .unwrap();
    let values = [Value::Integer(10), Value::Integer(0), Value::Integer(1)];
    let cursor = db.query_prepared(&prepared, &values).unwrap();
    drop(prepared);
    drop(values);
    assert_eq!(collected(cursor), vec![vec![Value::Integer(11)]]);
    assert_eq!(
        collected(
            db.query_params(
                "SELECT ? AS a,? AS b",
                &[Value::Blob(vec![0, 255]), Value::Null]
            )
            .unwrap()
        ),
        vec![vec![Value::Blob(vec![0, 255]), Value::Null]]
    );
}
#[test]
fn invalid_empty_query_and_nonread_statements_fail_at_creation() {
    let db = Database::new();
    for sql in [
        "CREATE TABLE t(n INT)",
        "BEGIN",
        "SELECT 1;SELECT 2",
        "SELECT missing WHERE FALSE",
        "SELECT unknown(1) WHERE FALSE",
        "SELECT 1 LIMIT missing",
    ] {
        assert!(db.query(sql).is_err(), "{sql}");
    }
    let mut db = db;
    db.execute_sql("CREATE TABLE empty(n INT)").unwrap();
    assert!(db.query("SELECT missing FROM empty").is_err());
    let cursor = db.query("SELECT n FROM empty").unwrap();
    assert!(cursor.is_streaming());
    assert_eq!(cursor.columns(), ["n"]);
    assert!(collected(cursor).is_empty());
}
#[test]
fn complex_queries_report_bounded_materialized_mode() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t(n INT);INSERT INTO t VALUES(2),(1)")
        .unwrap();
    for (sql, expected) in [
        (
            "SELECT n FROM t ORDER BY n",
            vec![vec![Value::Integer(1)], vec![Value::Integer(2)]],
        ),
        (
            "SELECT SUM(n) AS total FROM t",
            vec![vec![Value::Integer(3)]],
        ),
        (
            "SELECT n FROM t UNION SELECT 3",
            vec![
                vec![Value::Integer(2)],
                vec![Value::Integer(1)],
                vec![Value::Integer(3)],
            ],
        ),
        (
            "WITH q AS (SELECT 5 AS n) SELECT n FROM q",
            vec![vec![Value::Integer(5)]],
        ),
        ("SELECT (SELECT 7)", vec![vec![Value::Integer(7)]]),
    ] {
        let cursor = db.query(sql).unwrap();
        assert!(!cursor.is_streaming(), "{sql}");
        assert_eq!(collected(cursor), expected);
    }
}
#[test]
fn cursor_work_budget_and_cancellation_span_the_entire_iteration() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t(n INT);INSERT INTO t VALUES(1),(2),(3)")
        .unwrap();
    let token = db.cancellation_token();
    let mut cursor = db.query("SELECT n FROM t").unwrap();
    assert!(cursor.next().unwrap().is_ok());
    token.cancel();
    assert!(cursor
        .next()
        .unwrap()
        .unwrap_err()
        .to_string()
        .contains("cancel"));
    assert!(cursor.next().is_none());
    token.reset();
    db.set_execution_limits(ExecutionLimits {
        max_work_steps: 5,
        ..Default::default()
    });
    let mut cursor = db.query("SELECT n FROM t").unwrap();
    assert!(cursor.next().unwrap().is_ok());
    assert!(cursor.any(|row| row.is_err()));
    assert!(cursor.next().is_none());
}
#[test]
fn streaming_output_and_source_byte_limits_fail_without_allocating_all_results() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t(n INT);INSERT INTO t VALUES(1),(2),(3)")
        .unwrap();
    db.set_execution_limits(ExecutionLimits {
        max_output_rows: 1,
        ..Default::default()
    });
    let mut cursor = db.query("SELECT n FROM t").unwrap();
    assert!(cursor.next().unwrap().is_ok());
    assert!(cursor.next().unwrap().is_err());
    assert!(cursor.next().is_none());
    db.set_execution_limits(ExecutionLimits {
        max_output_bytes: 3,
        ..Default::default()
    });
    let mut cursor = db.query("SELECT 'xx' FROM t").unwrap();
    assert!(cursor.next().unwrap().is_ok());
    assert!(cursor.next().unwrap().is_err());
    db.set_execution_limits(Default::default());
    db.set_query_limits(QueryLimits {
        max_intermediate_bytes: 8,
        ..Default::default()
    });
    let mut cursor = db.query("SELECT n FROM t").unwrap();
    assert!(cursor.next().unwrap().is_ok());
    assert!(cursor.next().unwrap().is_err());
}
#[test]
fn final_pages_match_eager_and_consuming_cursor_retains_late_errors() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t(n INT);INSERT INTO t VALUES(1),(2),(3)")
        .unwrap();
    assert_eq!(
        collected(db.query("SELECT n FROM t LIMIT 1 OFFSET 1").unwrap()),
        vec![vec![Value::Integer(2)]]
    );
    assert!(collected(db.query("SELECT n FROM t LIMIT 0").unwrap()).is_empty());
    db.execute_sql("INSERT INTO t VALUES(0)").unwrap();
    let mut cursor = db.query("SELECT 1/n FROM t LIMIT 1").unwrap();
    assert!(cursor.next().unwrap().is_ok());
    assert!(cursor.next().unwrap().is_err());
    assert!(cursor.next().is_none());
}
#[test]
fn cursor_sees_transaction_snapshot_and_survives_rollback() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t(n INT);INSERT INTO t VALUES(1);BEGIN;INSERT INTO t VALUES(2)")
        .unwrap();
    let cursor = db.query("SELECT n FROM t").unwrap();
    db.rollback().unwrap();
    assert_eq!(
        collected(cursor),
        vec![vec![Value::Integer(1)], vec![Value::Integer(2)]]
    );
}

#[test]
fn cursor_reuses_index_candidate_limits_and_empty_budget_rules() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t(n INT PRIMARY KEY);INSERT INTO t VALUES(1),(2),(3)")
        .unwrap();
    db.set_query_limits(QueryLimits {
        max_intermediate_rows: 1,
        ..Default::default()
    });
    assert_eq!(
        collected(db.query("SELECT n FROM t WHERE n=2").unwrap()),
        vec![vec![Value::Integer(2)]]
    );
    db.set_query_limits(QueryLimits {
        max_intermediate_rows: 0,
        ..Default::default()
    });
    assert!(collected(db.query("SELECT n FROM t WHERE n=99").unwrap()).is_empty());
    assert!(db.query("SELECT 1").is_err());
    let cursor = db.query("SELECT COUNT(*) FROM t WHERE n=99").unwrap();
    assert!(!cursor.is_streaming());
    assert_eq!(collected(cursor), vec![vec![Value::Integer(0)]]);
}
