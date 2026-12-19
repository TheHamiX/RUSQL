use rusql::{MemoryDatabase as Database, QueryResult, Value};

fn query(db: &mut Database, sql: &str) -> (Vec<String>, Vec<Vec<Value>>) {
    match db.execute_sql(sql).unwrap().pop().unwrap() {
        QueryResult::Select { columns, rows } => (columns, rows),
        other => panic!("expected SELECT, got {other:?}"),
    }
}

#[test]
fn union_uses_value_equality_and_global_output_order() {
    let mut db = Database::new();
    assert_eq!(
        query(
            &mut db,
            "SELECT 1 AS n UNION SELECT 1.0 UNION ALL SELECT NULL ORDER BY n"
        ),
        (
            vec!["n".into()],
            vec![vec![Value::Null], vec![Value::Integer(1)]]
        )
    );
}

#[test]
fn unequal_width_is_rejected_even_when_empty() {
    let error = Database::new()
        .execute_sql("SELECT 1 WHERE FALSE UNION SELECT 1, 2")
        .unwrap_err();
    assert!(error.to_string().contains("width"), "{error}");
}

#[test]
fn mixed_chains_fold_left_to_right_and_keep_first_names_and_types() {
    let mut db = Database::new();
    assert_eq!(
        query(
            &mut db,
            "SELECT 1 AS first UNION ALL SELECT 1.0 AS later UNION SELECT 2 UNION ALL SELECT 2"
        )
        .0,
        vec!["first"]
    );
    assert_eq!(
        query(
            &mut db,
            "SELECT 1 AS n UNION ALL SELECT 1.0 UNION SELECT 2 UNION ALL SELECT 2"
        )
        .1,
        vec![
            vec![Value::Integer(1)],
            vec![Value::Integer(2)],
            vec![Value::Integer(2)]
        ]
    );
    assert_eq!(
        query(
            &mut db,
            "SELECT 1 AS n UNION ALL SELECT 1.0 UNION ALL SELECT '1' UNION ALL SELECT NULL"
        )
        .1,
        vec![
            vec![Value::Integer(1)],
            vec![Value::Real(1.0)],
            vec![Value::Text("1".into())],
            vec![Value::Null]
        ]
    );
    assert_eq!(
        query(
            &mut db,
            "SELECT NULL AS n UNION ALL SELECT NULL UNION SELECT NULL"
        )
        .1,
        vec![vec![Value::Null]]
    );
    assert_eq!(
        query(
            &mut db,
            "SELECT 9007199254740993 AS n UNION SELECT 9007199254740992.0"
        )
        .1
        .len(),
        2
    );
}

#[test]
fn global_order_and_slicing_use_only_first_output_names() {
    let mut db = Database::new();
    assert_eq!(
        query(
            &mut db,
            "SELECT 3 AS n UNION ALL SELECT 1 UNION ALL SELECT 2 ORDER BY n DESC LIMIT 1 OFFSET 1"
        )
        .1,
        vec![vec![Value::Integer(2)]]
    );
    assert_eq!(
        query(
            &mut db,
            "SELECT 1 AS n UNION ALL SELECT 2 ORDER BY N LIMIT 1, 2"
        )
        .1,
        vec![vec![Value::Integer(2)]]
    );
    assert!(query(&mut db, "SELECT 1 AS n UNION SELECT 2 LIMIT 0")
        .1
        .is_empty());
    assert!(
        query(&mut db, "SELECT 1 AS n UNION SELECT 2 LIMIT 1 OFFSET 99")
            .1
            .is_empty()
    );
    for sql in [
        "SELECT 1 AS n UNION SELECT 2 ORDER BY n + 1",
        "SELECT 1 AS n UNION SELECT 2 ORDER BY t.n",
        "SELECT 1 AS n UNION SELECT 2 AS other ORDER BY other",
        "SELECT 1 AS n, 2 AS n UNION SELECT 3, 4 ORDER BY n",
        "SELECT 1 AS n UNION SELECT 2 LIMIT -1",
        "SELECT 1 AS n UNION SELECT 2 LIMIT n",
    ] {
        assert!(db.execute_sql(sql).is_err(), "accepted {sql}");
    }
}

#[test]
fn invalid_compound_syntax_is_rejected() {
    for sql in [
        "SELECT 1 LIMIT 1 UNION SELECT 2",
        "SELECT 1 ORDER BY 1 UNION SELECT 2",
        "SELECT 1 UNION SELECT 2 LIMIT 1 UNION SELECT 3",
        "(SELECT 1) UNION SELECT 2",
        "SELECT 1 UNION (SELECT 2)",
        "SELECT 1 INTERSECT DISTINCT SELECT 2",
        "SELECT 1 EXCEPT DISTINCT SELECT 2",
        "SELECT 1 INTERSECT",
        "SELECT 1 EXCEPT",
        "SELECT 1 UNION",
        "SELECT 1 UNION ALL ALL SELECT 2",
    ] {
        assert!(
            rusql::parser::parse_statements(sql).is_err(),
            "accepted {sql}"
        );
    }
}

#[test]
fn empty_sources_expand_stars_validate_width_and_keep_headers() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE a (id INT, label TEXT); CREATE TABLE b (id INT)")
        .unwrap();
    assert_eq!(
        query(&mut db, "SELECT a.* FROM a UNION ALL SELECT id, 'x' FROM b"),
        (vec!["id".into(), "label".into()], vec![])
    );
    let error = db
        .execute_sql("SELECT * FROM a UNION SELECT * FROM b")
        .unwrap_err();
    assert!(error.to_string().contains("width"));
    assert!(db
        .execute_sql("SELECT id FROM b UNION SELECT missing FROM b")
        .is_err());
    assert!(db
        .execute_sql("SELECT id AS n FROM b UNION SELECT id FROM b ORDER BY missing")
        .is_err());
    assert_eq!(
        query(
            &mut db,
            "SELECT COUNT(*) AS n FROM b UNION ALL SELECT SUM(id) FROM b ORDER BY n"
        )
        .1,
        vec![vec![Value::Null], vec![Value::Integer(0)]]
    );
}

#[test]
fn all_metadata_is_validated_before_runtime_errors() {
    let mut db = Database::new();
    for (sql, expected) in [
        ("SELECT 1 / 0 UNION SELECT missing", "column"),
        ("SELECT 1 / 0 UNION SELECT 1, 2", "width"),
        (
            "SELECT 1 / 0 AS n UNION SELECT 2 ORDER BY missing",
            "ORDER BY",
        ),
        ("SELECT 1 / 0 UNION SELECT unknown_function(1)", "function"),
    ] {
        let error = db.execute_sql(sql).unwrap_err().to_string();
        assert!(error.contains(expected), "{sql}: {error}");
    }
    assert!(db
        .execute_sql("SELECT 1 / 0 AS n UNION SELECT 2 LIMIT 0")
        .is_err());
}

#[test]
fn parameters_span_operands_and_tail_without_mutating_prepared_syntax() {
    let mut db = Database::new();
    let sql = "SELECT ? AS n UNION ALL SELECT ? UNION ALL SELECT ? ORDER BY n LIMIT ?, ?";
    let prepared = db.prepare(sql).unwrap();
    assert_eq!(prepared.parameter_count(), 5);
    let first = [3, 1, 2, 1, 1].map(Value::Integer);
    assert_eq!(
        db.execute_prepared(&prepared, &first).unwrap(),
        QueryResult::Select {
            columns: vec!["n".into()],
            rows: vec![vec![Value::Integer(2)]],
        }
    );
    let second = [8, 9, 7, 0, 1].map(Value::Integer);
    assert_eq!(
        db.execute_prepared(&prepared, &second).unwrap(),
        QueryResult::Select {
            columns: vec!["n".into()],
            rows: vec![vec![Value::Integer(7)]],
        }
    );
    let named = db
        .prepare("SELECT :v AS n UNION ALL SELECT :v UNION ALL SELECT @v LIMIT :limit")
        .unwrap();
    assert_eq!(named.parameter_count(), 3);
    assert_eq!(named.parameter_index(":v"), Some(1));
    assert_eq!(named.parameter_index("@v"), Some(2));
    assert_eq!(named.parameter_name(3), Some(":limit"));
    assert_eq!(
        db.execute_prepared_named(
            &named,
            &[
                (":v", Value::Blob(vec![0, 255])),
                ("@v", Value::Null),
                (":limit", Value::Integer(3))
            ]
        )
        .unwrap(),
        QueryResult::Select {
            columns: vec!["n".into()],
            rows: vec![
                vec![Value::Blob(vec![0, 255])],
                vec![Value::Blob(vec![0, 255])],
                vec![Value::Null]
            ],
        }
    );
    assert!(db
        .execute_prepared_named(&named, &[(":v", Value::Null)])
        .is_err());
    assert!(db
        .execute_params(
            "SELECT 1 AS n UNION SELECT 2 ORDER BY ?",
            &[Value::Integer(1)]
        )
        .is_err());
    for atomic in [false, true] {
        let sql = "CREATE TABLE fresh (n INT); SELECT 1 UNION SELECT ? WHERE FALSE";
        let error = if atomic {
            db.execute_atomic(sql)
        } else {
            db.execute_sql(sql)
        }
        .unwrap_err();
        assert!(error.to_string().contains("unbound parameter"), "{error}");
        assert!(!db.table_names().contains(&"fresh".into()));
    }
    let statement = rusql::parser::parse_statements("SELECT 1 UNION SELECT ? WHERE FALSE")
        .unwrap()
        .pop()
        .unwrap();
    assert!(db
        .execute(statement)
        .unwrap_err()
        .to_string()
        .contains("unbound parameter"));
}

#[test]
fn long_compound_chains_parse_bind_execute_and_drop_iteratively() {
    let sql = std::iter::repeat_n("SELECT ? AS n", 2048)
        .collect::<Vec<_>>()
        .join(" UNION ALL ");
    let params = (0..2048).map(Value::Integer).collect::<Vec<_>>();
    let result = Database::new().execute_params(&sql, &params).unwrap();
    let QueryResult::Select { rows, .. } = result else {
        panic!("expected rows")
    };
    assert_eq!(rows.len(), 2048);
    assert_eq!(rows.last(), Some(&vec![Value::Integer(2047)]));
}

#[test]
fn compounds_are_read_only_in_both_execution_paths_and_transactions() {
    let root = std::env::temp_dir().join(format!("rusql_compound_{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let path = root.join("db");
    let mut db = Database::open(&path).unwrap();
    db.execute_sql("CREATE TABLE t (id INT); INSERT INTO t VALUES (1)")
        .unwrap();
    let before = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap(); // Any accidental persistence now fails.
    for atomic in [false, true] {
        let sql = "SELECT id AS n FROM t UNION ALL SELECT 2 ORDER BY n";
        let results = if atomic {
            db.execute_atomic(sql)
        } else {
            db.execute_sql(sql)
        }
        .unwrap();
        assert_eq!(
            results[0],
            QueryResult::Select {
                columns: vec!["n".into()],
                rows: vec![vec![Value::Integer(1)], vec![Value::Integer(2)]]
            }
        );
    }
    db.begin().unwrap();
    query(&mut db, "SELECT id FROM t UNION SELECT 2");
    db.execute_atomic("SELECT id FROM t UNION SELECT 2")
        .unwrap();
    db.commit().unwrap(); // Read-only transaction must not attempt to save.
    std::fs::remove_dir(&path).unwrap();
    std::fs::write(&path, &before).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), before);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn final_slice_validation_rejects_invalid_lazy_expressions() {
    let mut db = Database::new();
    for tail in [
        "LIMIT CASE WHEN TRUE THEN 1 ELSE missing END",
        "LIMIT COALESCE(1, unknown_function(1))",
        "LIMIT CASE WHEN TRUE THEN 1 ELSE COUNT(*) END",
        "LIMIT 1 OFFSET CASE WHEN TRUE THEN 0 ELSE missing END",
    ] {
        let sql = format!("SELECT 1 AS n UNION SELECT 2 {tail}");
        assert!(db.execute_sql(&sql).is_err(), "accepted {sql}");
    }
}

#[test]
fn union_preserves_exact_blob_and_scalar_equality() {
    let mut db = Database::new();
    assert_eq!(
        query(
            &mut db,
            "SELECT X'00ff' AS n UNION SELECT X'00FF' UNION ALL SELECT X'00fe' UNION SELECT '00ff'"
        )
        .1,
        vec![
            vec![Value::Blob(vec![0, 255])],
            vec![Value::Blob(vec![0, 254])],
            vec![Value::Text("00ff".into())]
        ]
    );
    assert_eq!(
        query(
            &mut db,
            "SELECT TRUE AS n UNION SELECT 1 UNION SELECT 1.0 UNION SELECT NULL UNION SELECT NULL"
        )
        .1,
        vec![
            vec![Value::Boolean(true)],
            vec![Value::Integer(1)],
            vec![Value::Null]
        ]
    );
}

#[test]
fn compound_output_budgets_apply_before_final_page_and_across_all_arms() {
    let mut db = Database::new();
    db.set_query_limits(rusql::QueryLimits {
        max_intermediate_rows: 2,
        ..Default::default()
    });
    for sql in [
        "SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3",
        "SELECT 1 AS n UNION ALL SELECT 2 UNION ALL SELECT 3 LIMIT 0",
    ] {
        let error = db.execute_sql(sql).unwrap_err().to_string();
        assert!(
            error.contains("compound") && error.contains("row limit"),
            "{error}"
        );
    }
    assert_eq!(
        query(&mut db, "SELECT 1 UNION SELECT 1 UNION SELECT 1")
            .1
            .len(),
        1
    );
    db.set_query_limits(rusql::QueryLimits {
        max_intermediate_bytes: 5,
        ..Default::default()
    });
    for sql in [
        "SELECT 'abc' UNION ALL SELECT 'def'",
        "SELECT X'000102' UNION ALL SELECT X'030405' LIMIT 0",
    ] {
        let error = db.execute_sql(sql).unwrap_err().to_string();
        assert!(
            error.contains("compound") && error.contains("byte limit"),
            "{error}"
        );
    }
    assert_eq!(query(&mut db, "SELECT 'abc' UNION SELECT 'abc'").1.len(), 1);
}

#[test]
fn direct_ast_execution_rejects_invalid_shapes_and_local_tails() {
    use rusql::ast::{CompoundSelect, Expr, Statement};
    let statement = rusql::parser::parse_statements("SELECT 2 AS n UNION ALL SELECT 1 ORDER BY n")
        .unwrap()
        .pop()
        .unwrap();
    let expected = QueryResult::Select {
        columns: vec!["n".into()],
        rows: vec![vec![Value::Integer(1)], vec![Value::Integer(2)]],
    };
    assert_eq!(
        Database::new().execute(statement.clone()).unwrap(),
        expected
    );
    assert_eq!(
        rusql::exec::execute_stmt(&mut rusql::catalog::Catalog::default(), statement.clone())
            .unwrap(),
        expected
    );
    let Statement::CompoundSelect(query) = statement else {
        panic!("expected compound AST")
    };
    let mut malformed = (*query).clone();
    malformed.operators.clear();
    assert!(Database::new()
        .execute(Statement::CompoundSelect(Box::new(malformed)))
        .is_err());
    let mut local = (*query).clone();
    local.operands[0].limit = Some(Expr::Literal(Value::Integer(0)));
    assert!(Database::new()
        .execute(Statement::CompoundSelect(Box::new(local)))
        .unwrap_err()
        .to_string()
        .contains("local tails"));
    assert!(Database::new()
        .execute(Statement::CompoundSelect(Box::new(CompoundSelect {
            operands: vec![],
            operators: vec![],
            order_by: vec![],
            limit: None,
            offset: None,
        })))
        .is_err());
}

#[test]
fn prepared_compounds_revalidate_schema_and_keep_parameter_labels() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE a (n INT); CREATE TABLE b (n INT)")
        .unwrap();
    let prepared = db.prepare("SELECT * FROM a UNION SELECT * FROM b").unwrap();
    assert_eq!(
        db.execute_prepared(&prepared, &[]).unwrap(),
        QueryResult::Select {
            columns: vec!["n".into()],
            rows: vec![]
        }
    );
    db.execute_sql("ALTER TABLE b ADD COLUMN extra TEXT")
        .unwrap();
    assert!(db
        .execute_prepared(&prepared, &[])
        .unwrap_err()
        .to_string()
        .contains("width"));
    let prepared = db
        .prepare("SELECT :first UNION ALL SELECT ?3 UNION ALL SELECT ?")
        .unwrap();
    assert_eq!(prepared.parameter_count(), 4);
    assert_eq!(
        db.execute_prepared(
            &prepared,
            &[
                Value::Integer(1),
                Value::Null,
                Value::Integer(3),
                Value::Integer(4)
            ]
        )
        .unwrap(),
        QueryResult::Select {
            columns: vec![":first".into()],
            rows: vec![
                vec![Value::Integer(1)],
                vec![Value::Integer(3)],
                vec![Value::Integer(4)]
            ],
        }
    );
}

#[test]
fn atomic_compound_failure_rolls_back_and_reads_transaction_snapshot() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (n INT); INSERT INTO t VALUES (1)")
        .unwrap();
    assert!(db
        .execute_atomic("INSERT INTO t VALUES (2); SELECT n FROM t UNION SELECT 1, 2")
        .is_err());
    assert_eq!(
        query(&mut db, "SELECT n FROM t UNION ALL SELECT 3").1,
        vec![vec![Value::Integer(1)], vec![Value::Integer(3)]]
    );
    db.begin().unwrap();
    db.execute_sql("INSERT INTO t VALUES (2)").unwrap();
    assert_eq!(
        query(&mut db, "SELECT n FROM t UNION ALL SELECT 3 ORDER BY n").1,
        vec![
            vec![Value::Integer(1)],
            vec![Value::Integer(2)],
            vec![Value::Integer(3)]
        ]
    );
    db.rollback().unwrap();
    assert_eq!(
        query(&mut db, "SELECT n FROM t UNION ALL SELECT 3").1,
        vec![vec![Value::Integer(1)], vec![Value::Integer(3)]]
    );
}
