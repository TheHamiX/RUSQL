use rusql::{ExecutionLimits, MemoryDatabase as Database, QueryResult, Value};

fn limits(bytes: usize) -> ExecutionLimits {
    ExecutionLimits {
        max_output_bytes: bytes,
        ..ExecutionLimits::default()
    }
}

#[test]
fn projection_limits_apply_before_final_limit_and_connection_remains_usable() {
    let mut db = Database::new();
    db.set_execution_limits(limits(5));
    let err = db.execute_sql("SELECT 'abcdef' LIMIT 0").unwrap_err();
    assert!(err.message.contains("output byte limit"), "{err}");
    assert!(db.execute_sql("SELECT 1").is_err()); // eight payload bytes
    db.set_execution_limits(limits(8));
    assert_eq!(
        db.execute_sql("SELECT 1").unwrap(),
        vec![QueryResult::Select {
            columns: vec!["1".into()],
            rows: vec![vec![Value::Integer(1)]]
        }]
    );
}

#[test]
fn group_and_order_key_growth_are_bounded_separately_from_source_values() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t(s TEXT); INSERT INTO t VALUES ('a')")
        .unwrap();
    db.set_execution_limits(limits(10));
    for sql in [
        "SELECT COUNT(*) FROM t GROUP BY REPLACE(s, 'a', 'abcdefghijklmnop')",
        "SELECT s FROM t ORDER BY REPLACE(s, 'a', 'abcdefghijklmnop')",
    ] {
        let err = db.execute_sql(sql).unwrap_err();
        assert!(err.message.contains("byte limit"), "{sql}: {err}");
    }
}

#[test]
fn hash_build_keys_are_bounded_but_empty_left_sources_do_not_build_them() {
    let mut db = Database::new();
    db.execute_sql(
        "CREATE TABLE a(k TEXT); CREATE TABLE b(k TEXT);
        INSERT INTO b VALUES ('abcdefghijklmnop');",
    )
    .unwrap();
    db.set_execution_limits(limits(4));
    assert!(
        matches!(db.execute_sql("SELECT a.k FROM a JOIN b ON a.k=b.k").unwrap()[0],
        QueryResult::Select { ref rows, .. } if rows.is_empty())
    );
    db.execute_sql("INSERT INTO a VALUES ('x')").unwrap();
    let err = db
        .execute_sql("SELECT a.k FROM a JOIN b ON a.k=b.k")
        .unwrap_err();
    assert!(err.message.contains("hash build byte limit"), "{err}");
}

#[test]
fn cancellation_rejects_writes_before_mutation_and_can_be_reset() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t(n INTEGER)").unwrap();
    let cancellation = db.cancellation_token();
    cancellation.cancel();
    let err = db.execute_sql("INSERT INTO t VALUES (1)").unwrap_err();
    assert!(err.message.contains("cancelled"));
    cancellation.reset();
    let rows = db.execute_sql("SELECT n FROM t").unwrap();
    assert!(matches!(&rows[0], QueryResult::Select { rows, .. } if rows.is_empty()));
}

#[test]
fn work_exhaustion_rolls_back_atomic_batches_and_prepared_statements_use_current_limits() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t(n INTEGER); INSERT INTO t VALUES (1),(2),(3)")
        .unwrap();
    let statement = db.prepare("SELECT n*n+n FROM t").unwrap();
    db.set_execution_limits(ExecutionLimits {
        max_work_steps: 2,
        ..ExecutionLimits::default()
    });
    assert!(db
        .execute_prepared(&statement, &[])
        .unwrap_err()
        .message
        .contains("work limit"));
    assert!(db
        .execute_atomic("INSERT INTO t VALUES (4); SELECT n*n+n FROM t")
        .is_err());
    db.set_execution_limits(ExecutionLimits::default());
    assert!(
        matches!(&db.execute_sql("SELECT COUNT(*) FROM t").unwrap()[0],
        QueryResult::Select { rows, .. } if rows == &vec![vec![Value::Integer(3)]])
    );
}

#[test]
fn compound_results_obey_execution_limits_across_arms_before_slicing() {
    let mut db = Database::new();
    db.set_execution_limits(ExecutionLimits {
        max_output_rows: 1,
        ..ExecutionLimits::default()
    });
    assert!(db
        .execute_sql("SELECT 1 UNION ALL SELECT 2 LIMIT 0")
        .unwrap_err()
        .message
        .contains("row limit"));
    db.set_execution_limits(limits(8));
    assert!(db
        .execute_sql("SELECT 1 UNION SELECT 2 LIMIT 1")
        .unwrap_err()
        .message
        .contains("byte limit"));
}

#[test]
fn distinct_aggregate_keys_and_scalar_expansion_are_bounded_before_discard() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t(s TEXT); INSERT INTO t VALUES ('a'),('b')")
        .unwrap();
    db.set_execution_limits(limits(20));
    let error = db
        .execute_sql("SELECT COUNT(DISTINCT CONCAT(s, 'abcdefghijklmnop')) FROM t")
        .unwrap_err();
    assert!(
        error.message.contains("aggregate DISTINCT byte limit"),
        "{error}"
    );
    for sql in [
        "SELECT 1 WHERE LENGTH(REPLACE('aaaa', 'a', 'abcdefghijklmnop'))=0",
        "SELECT 1 WHERE LENGTH(CONCAT('abcdefghijklmnop', 'abcdefghijklmnop'))=0",
        "SELECT 1 WHERE LENGTH('abcdefghijklmnop' || 'abcdefghijklmnop')=0",
    ] {
        assert!(
            db.execute_sql(sql)
                .unwrap_err()
                .message
                .contains("byte limit"),
            "{sql}"
        );
    }
}

#[test]
fn like_work_is_charged_even_when_the_result_is_false() {
    let mut db = Database::new();
    db.set_execution_limits(ExecutionLimits {
        max_work_steps: 30,
        ..ExecutionLimits::default()
    });
    let error = db
        .execute_sql("SELECT 'abcdefghij' LIKE 'zzzzzzzzzz'")
        .unwrap_err();
    assert!(error.message.contains("work limit"), "{error}");
}

#[test]
fn unconditional_delete_and_index_build_charge_rows_before_mutation() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t(n INTEGER); INSERT INTO t VALUES (1),(2),(3)")
        .unwrap();
    db.set_execution_limits(ExecutionLimits {
        max_work_steps: 2,
        ..ExecutionLimits::default()
    });
    for sql in ["DELETE FROM t", "CREATE INDEX bounded ON t(n)"] {
        assert!(
            db.execute_sql(sql)
                .unwrap_err()
                .message
                .contains("work limit"),
            "{sql}"
        );
    }
    db.set_execution_limits(ExecutionLimits::default());
    assert!(!db.schema_text().contains("bounded"));
    assert!(
        matches!(&db.execute_sql("SELECT COUNT(*) FROM t").unwrap()[0],
        QueryResult::Select {rows, ..} if rows==&vec![vec![Value::Integer(3)]])
    );
}

#[test]
fn atomic_final_foreign_key_validation_obeys_work_limit_before_publication() {
    let mut db = Database::new();
    db.execute_sql(
        "CREATE TABLE p(n INTEGER PRIMARY KEY); CREATE TABLE c(n INTEGER REFERENCES p(n));",
    )
    .unwrap();
    for n in 0..50 {
        db.execute_sql(&format!(
            "INSERT INTO p VALUES({n}); INSERT INTO c VALUES({n})"
        ))
        .unwrap();
    }
    db.set_execution_limits(ExecutionLimits {
        max_work_steps: 10,
        ..ExecutionLimits::default()
    });
    let error = db
        .execute_atomic("CREATE TABLE extra(n INTEGER)")
        .unwrap_err();
    assert!(error.message.contains("work limit"), "{error}");
    assert!(!db.table_names().contains(&"extra".to_string()));
}
