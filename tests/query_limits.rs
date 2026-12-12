use rusql::{MemoryDatabase as Database, QueryLimits, QueryResult, Value};

fn rows(result: QueryResult) -> Vec<Vec<Value>> {
    match result {
        QueryResult::Select { rows, .. } => rows,
        other => panic!("expected SELECT result, got {other:?}"),
    }
}

fn query(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    rows(db.execute_sql(sql).unwrap().pop().unwrap())
}

#[test]
fn oversized_base_source_errors_and_connection_still_accepts_indexed_lookup() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (n INTEGER PRIMARY KEY); INSERT INTO t VALUES (1), (2), (3)")
        .unwrap();
    db.set_query_limits(QueryLimits {
        max_intermediate_rows: 2,
        max_join_pairs: 0,
        ..QueryLimits::default()
    });

    let error = db.execute_sql("SELECT * FROM t").unwrap_err();
    assert!(
        error.to_string().contains("intermediate row limit"),
        "{error}"
    );
    assert_eq!(
        query(&mut db, "SELECT n FROM t WHERE n = 2"),
        vec![vec![Value::Integer(2)]]
    );
}

#[test]
fn base_budget_checks_candidates_before_filtering_and_limiting() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (n INTEGER); INSERT INTO t VALUES (1), (2), (3)")
        .unwrap();
    db.set_query_limits(QueryLimits {
        max_intermediate_rows: 3,
        max_join_pairs: 0,
        ..QueryLimits::default()
    });
    assert_eq!(query(&mut db, "SELECT n FROM t").len(), 3);
    db.set_query_limits(QueryLimits {
        max_intermediate_rows: 2,
        max_join_pairs: 0,
        ..QueryLimits::default()
    });
    for sql in [
        "SELECT n FROM t WHERE n > 100",
        "SELECT n FROM t LIMIT 0",
        "SELECT COUNT(*) FROM t",
    ] {
        assert!(db.execute_sql(sql).is_err(), "{sql}");
    }
}

#[test]
fn indexed_candidate_counts_respect_exact_and_zero_row_budgets() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (n INTEGER); CREATE INDEX by_n ON t(n); INSERT INTO t VALUES (1), (1), (1), (2)")
        .unwrap();
    db.set_query_limits(QueryLimits {
        max_intermediate_rows: 2,
        max_join_pairs: 0,
        ..QueryLimits::default()
    });
    assert!(db.execute_sql("SELECT n FROM t WHERE n = 1").is_err());
    assert_eq!(query(&mut db, "SELECT n FROM t WHERE n = 2").len(), 1);
    db.set_query_limits(QueryLimits {
        max_intermediate_rows: 3,
        max_join_pairs: 0,
        ..QueryLimits::default()
    });
    assert_eq!(query(&mut db, "SELECT n FROM t WHERE n = 1").len(), 3);
    db.set_query_limits(QueryLimits {
        max_intermediate_rows: 0,
        max_join_pairs: 0,
        ..QueryLimits::default()
    });
    assert!(query(&mut db, "SELECT n FROM t WHERE n = 99").is_empty());
    assert!(db.execute_sql("SELECT n FROM t WHERE n = 2").is_err());
}

#[test]
fn zero_row_budget_allows_empty_sources_but_not_fromless_selects() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE empty (n INTEGER)").unwrap();
    db.set_query_limits(QueryLimits {
        max_intermediate_rows: 0,
        max_join_pairs: 0,
        ..QueryLimits::default()
    });
    assert!(query(&mut db, "SELECT * FROM empty").is_empty());
    assert_eq!(
        query(&mut db, "SELECT COUNT(*) FROM empty"),
        vec![vec![Value::Integer(0)]]
    );
    assert!(query(&mut db, "SELECT a.n FROM empty a CROSS JOIN empty b").is_empty());
    assert!(db.execute_sql("SELECT 1").is_err());
    db.set_query_limits(QueryLimits {
        max_intermediate_rows: 1,
        max_join_pairs: 0,
        ..QueryLimits::default()
    });
    assert_eq!(query(&mut db, "SELECT 1"), vec![vec![Value::Integer(1)]]);
}

fn joined_fixture() -> Database {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE a(n INTEGER); CREATE TABLE b(n INTEGER); CREATE TABLE c(n INTEGER); INSERT INTO a VALUES (1), (2); INSERT INTO b VALUES (10), (20); INSERT INTO c VALUES (100), (200)")
        .unwrap();
    db
}

#[test]
fn join_output_limit_rejects_growth_past_boundary() {
    let mut db = joined_fixture();
    db.set_query_limits(QueryLimits {
        max_intermediate_rows: 3,
        max_join_pairs: 4,
        ..QueryLimits::default()
    });
    let error = db
        .execute_sql("SELECT a.n FROM a CROSS JOIN b")
        .unwrap_err();
    assert!(
        error.to_string().contains("intermediate row limit"),
        "{error}"
    );
    db.set_query_limits(QueryLimits {
        max_intermediate_rows: 4,
        max_join_pairs: 4,
        ..QueryLimits::default()
    });
    assert_eq!(query(&mut db, "SELECT a.n FROM a CROSS JOIN b").len(), 4);
}

#[test]
fn rejected_on_pairs_count_toward_exact_and_zero_pair_budgets() {
    let mut db = joined_fixture();
    let sql = "SELECT a.n FROM a JOIN b ON a.n = b.n";
    for pairs in [0, 3] {
        db.set_query_limits(QueryLimits {
            max_intermediate_rows: 2,
            max_join_pairs: pairs,
            ..QueryLimits::default()
        });
        let error = db.execute_sql(sql).unwrap_err();
        assert!(error.to_string().contains("join pair limit"), "{error}");
    }
    db.set_query_limits(QueryLimits {
        max_intermediate_rows: 2,
        max_join_pairs: 4,
        ..QueryLimits::default()
    });
    assert!(query(&mut db, sql).is_empty());
    db.execute_sql("DELETE FROM b").unwrap();
    db.set_query_limits(QueryLimits {
        max_intermediate_rows: 2,
        max_join_pairs: 0,
        ..QueryLimits::default()
    });
    assert!(query(&mut db, sql).is_empty());
}

#[test]
fn chained_joins_share_pair_budget_and_check_each_output_stage() {
    let mut db = joined_fixture();
    let sql = "SELECT a.n FROM a CROSS JOIN b CROSS JOIN c";
    db.set_query_limits(QueryLimits {
        max_intermediate_rows: 8,
        max_join_pairs: 11,
        ..QueryLimits::default()
    });
    assert!(db.execute_sql(sql).is_err());
    db.set_query_limits(QueryLimits {
        max_intermediate_rows: 8,
        max_join_pairs: 12,
        ..QueryLimits::default()
    });
    assert_eq!(query(&mut db, sql).len(), 8);
    db.set_query_limits(QueryLimits {
        max_intermediate_rows: 4,
        max_join_pairs: 12,
        ..QueryLimits::default()
    });
    assert!(db.execute_sql(sql).is_err());
}

#[test]
fn left_null_extensions_count_as_output_rows_without_pair_attempts() {
    let mut db = joined_fixture();
    let sql = "SELECT a.n, b.n FROM a LEFT JOIN b ON a.n = 1";
    db.set_query_limits(QueryLimits {
        max_intermediate_rows: 2,
        max_join_pairs: 4,
        ..QueryLimits::default()
    });
    assert!(db.execute_sql(sql).is_err());
    db.set_query_limits(QueryLimits {
        max_intermediate_rows: 3,
        max_join_pairs: 4,
        ..QueryLimits::default()
    });
    assert_eq!(
        query(&mut db, sql),
        vec![
            vec![Value::Integer(1), Value::Integer(10)],
            vec![Value::Integer(1), Value::Integer(20)],
            vec![Value::Integer(2), Value::Null],
        ]
    );
    db.execute_sql("DELETE FROM b; DELETE FROM c").unwrap();
    db.set_query_limits(QueryLimits {
        max_intermediate_rows: 2,
        max_join_pairs: 0,
        ..QueryLimits::default()
    });
    assert_eq!(
        query(
            &mut db,
            "SELECT a.n, b.n, c.n FROM a LEFT JOIN b ON a.n = b.n LEFT JOIN c ON a.n = c.n"
        ),
        vec![
            vec![Value::Integer(1), Value::Null, Value::Null],
            vec![Value::Integer(2), Value::Null, Value::Null],
        ]
    );
}

#[test]
fn previously_prepared_positional_named_and_direct_ast_use_current_limits() {
    let mut db = joined_fixture();
    let positional = db.prepare("SELECT n + ? FROM a").unwrap();
    let named = db.prepare_cached("SELECT n + :increment FROM a").unwrap();
    db.set_query_limits(QueryLimits {
        max_intermediate_rows: 1,
        max_join_pairs: 0,
        ..QueryLimits::default()
    });
    assert!(db
        .execute_prepared(&positional, &[Value::Integer(1)])
        .is_err());
    assert!(db
        .execute_prepared_named(&named, &[(":increment", Value::Integer(1))])
        .is_err());
    assert!(db
        .execute_params("SELECT n + ? FROM a", &[Value::Integer(1)])
        .is_err());
    assert!(db
        .execute_named(
            "SELECT n + :increment FROM a",
            &[(":increment", Value::Integer(1))]
        )
        .is_err());
    let stmt = rusql::parser::parse_statements("SELECT n FROM a")
        .unwrap()
        .remove(0);
    assert!(db.execute(stmt).is_err());
    db.set_query_limits(QueryLimits {
        max_intermediate_rows: 2,
        max_join_pairs: 0,
        ..QueryLimits::default()
    });
    assert_eq!(
        rows(
            db.execute_prepared(&positional, &[Value::Integer(1)])
                .unwrap()
        ),
        vec![vec![Value::Integer(2)], vec![Value::Integer(3)]]
    );
    assert_eq!(
        rows(
            db.execute_prepared_named(&named, &[(":increment", Value::Integer(2))])
                .unwrap()
        ),
        vec![vec![Value::Integer(3)], vec![Value::Integer(4)]]
    );
}

#[test]
fn every_select_gets_fresh_budgets_in_sql_atomic_and_prepared_execution() {
    let mut db = joined_fixture();
    let sql = "SELECT a.n FROM a CROSS JOIN b";
    let prepared = db.prepare(sql).unwrap();
    db.set_query_limits(QueryLimits {
        max_intermediate_rows: 4,
        max_join_pairs: 4,
        ..QueryLimits::default()
    });
    for result in db.execute_sql(&format!("{sql}; {sql}")).unwrap() {
        assert_eq!(rows(result).len(), 4);
    }
    for result in db.execute_atomic(&format!("{sql}; {sql}")).unwrap() {
        assert_eq!(rows(result).len(), 4);
    }
    for result in db
        .execute_atomic(&format!("CREATE TABLE written(n INTEGER); {sql}; {sql}"))
        .unwrap()
        .into_iter()
        .skip(1)
    {
        assert_eq!(rows(result).len(), 4);
    }
    for _ in 0..2 {
        assert_eq!(rows(db.execute_prepared(&prepared, &[]).unwrap()).len(), 4);
    }
}

#[test]
fn limit_failure_in_active_transaction_preserves_prior_work() {
    let mut db = joined_fixture();
    db.begin().unwrap();
    db.execute_sql("INSERT INTO a VALUES (3)").unwrap();
    db.set_query_limits(QueryLimits {
        max_intermediate_rows: 2,
        max_join_pairs: 4,
        ..QueryLimits::default()
    });
    assert!(db.execute_sql("SELECT * FROM a").is_err());
    assert!(db.in_transaction());
    assert!(db
        .execute_atomic("INSERT INTO b VALUES (30); SELECT * FROM b")
        .is_err());
    assert!(db.in_transaction());
    db.set_query_limits(QueryLimits::default());
    assert_eq!(
        query(&mut db, "SELECT n FROM a"),
        vec![
            vec![Value::Integer(1)],
            vec![Value::Integer(2)],
            vec![Value::Integer(3)]
        ]
    );
    assert_eq!(
        query(&mut db, "SELECT n FROM b"),
        vec![vec![Value::Integer(10)], vec![Value::Integer(20)]]
    );
    db.rollback().unwrap();
    assert_eq!(query(&mut db, "SELECT n FROM a").len(), 2);
}

#[test]
fn atomic_limit_failure_leaves_file_and_committed_catalog_unchanged() {
    let dir = std::env::temp_dir().join(format!("rusql_query_limits_{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("test.db");
    let mut db = Database::open(&path).unwrap();
    db.execute_sql("CREATE TABLE t(n INTEGER); INSERT INTO t VALUES (1), (2)")
        .unwrap();
    let original = std::fs::read(&path).unwrap();
    db.set_query_limits(QueryLimits {
        max_intermediate_rows: 2,
        max_join_pairs: 0,
        ..QueryLimits::default()
    });
    let result = db.execute_atomic(
        "CREATE TABLE unpublished(n INTEGER); INSERT INTO t VALUES (3); SELECT * FROM t",
    );
    assert!(result.is_err());
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert_eq!(db.table_names(), vec!["t"]);
    assert!(!db.in_transaction());
    assert_eq!(
        query(&mut db, "SELECT n FROM t"),
        vec![vec![Value::Integer(1)], vec![Value::Integer(2)]]
    );
    drop(db);
    let mut reopened = Database::open(&path).unwrap();
    assert_eq!(query(&mut reopened, "SELECT n FROM t").len(), 2);
    drop(reopened);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn low_level_public_execution_applies_default_row_limit() {
    let mut cat = rusql::catalog::Catalog::default();
    let create = rusql::parser::parse_statements("CREATE TABLE t(n INTEGER)")
        .unwrap()
        .remove(0);
    rusql::exec::execute_stmt(&mut cat, create).unwrap();
    cat.get_table_mut("t").unwrap().rows = vec![vec![Value::Integer(1)]; 100_001];
    let select = rusql::parser::parse_statements("SELECT n FROM t")
        .unwrap()
        .remove(0);
    let error = rusql::exec::execute_stmt(&mut cat, select).unwrap_err();
    assert!(
        error.to_string().contains("intermediate row limit"),
        "{error}"
    );
}

#[test]
fn low_level_public_execution_applies_default_join_pair_limit() {
    let mut cat = rusql::catalog::Catalog::default();
    for stmt in
        rusql::parser::parse_statements("CREATE TABLE a(n INTEGER); CREATE TABLE b(n INTEGER)")
            .unwrap()
    {
        rusql::exec::execute_stmt(&mut cat, stmt).unwrap();
    }
    cat.get_table_mut("a").unwrap().rows = vec![vec![Value::Integer(1)]; 1001];
    cat.get_table_mut("b").unwrap().rows = vec![vec![Value::Integer(2)]; 1000];
    let select = rusql::parser::parse_statements("SELECT a.n FROM a JOIN b ON a.n = b.n")
        .unwrap()
        .remove(0);
    let error = rusql::exec::execute_stmt(&mut cat, select).unwrap_err();
    assert!(error.to_string().contains("join pair limit"), "{error}");
}

#[test]
fn byte_budget_counts_base_values_before_scopes_are_built() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (s TEXT); INSERT INTO t VALUES ('abcd'), ('efgh')")
        .unwrap();
    db.set_query_limits(QueryLimits {
        max_intermediate_bytes: 7,
        ..QueryLimits::default()
    });
    let error = db.execute_sql("SELECT s FROM t").unwrap_err();
    assert!(
        error.to_string().contains("intermediate byte limit"),
        "{error}"
    );
    // Both candidate rows total exactly 8 payload bytes.
    db.set_query_limits(QueryLimits {
        max_intermediate_bytes: 8,
        ..QueryLimits::default()
    });
    assert_eq!(query(&mut db, "SELECT s FROM t").len(), 2);
}

#[test]
fn byte_budget_tracks_joined_rows_and_left_null_extensions() {
    let mut db = joined_fixture();
    // Four CROSS JOIN rows of two integers: 4 x 16 = 64 bytes.
    db.set_query_limits(QueryLimits {
        max_intermediate_bytes: 63,
        ..QueryLimits::default()
    });
    let error = db
        .execute_sql("SELECT a.n FROM a CROSS JOIN b")
        .unwrap_err();
    assert!(
        error.to_string().contains("intermediate byte limit"),
        "{error}"
    );
    db.set_query_limits(QueryLimits {
        max_intermediate_bytes: 64,
        ..QueryLimits::default()
    });
    assert_eq!(query(&mut db, "SELECT a.n FROM a CROSS JOIN b").len(), 4);

    // A base of 16 bytes fits; one 16-byte match plus one NULL extension
    // (8 bytes) does not fit a 23-byte stage.
    db.execute_sql("DELETE FROM b; INSERT INTO b VALUES (1)")
        .unwrap();
    let sql = "SELECT a.n, b.n FROM a LEFT JOIN b ON a.n = b.n";
    db.set_query_limits(QueryLimits {
        max_intermediate_bytes: 23,
        ..QueryLimits::default()
    });
    let error = db.execute_sql(sql).unwrap_err();
    assert!(
        error.to_string().contains("intermediate byte limit"),
        "{error}"
    );
    db.set_query_limits(QueryLimits {
        max_intermediate_bytes: 24,
        ..QueryLimits::default()
    });
    assert_eq!(
        query(&mut db, sql),
        vec![
            vec![Value::Integer(1), Value::Integer(1)],
            vec![Value::Integer(2), Value::Null],
        ]
    );
}
