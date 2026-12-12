#[test]
fn placeholders_parse_outside_quotes_and_comments() {
    assert!(rusql::parser::parse_statements("SELECT ?1, :name, @name, $name, '?'; -- ?").is_ok());
}

use rusql::{MemoryDatabase as Database, QueryResult, Value};
fn rows(result: QueryResult) -> Vec<Vec<Value>> {
    match result {
        QueryResult::Select { rows, .. } => rows,
        _ => panic!("expected select"),
    }
}
#[test]
fn slots_names_gaps_and_alias_identity() {
    let mut db = Database::new();
    let p = db.prepare("SELECT ?3, ?, :x, :x, @x, $x, :X, ?1").unwrap();
    assert_eq!(p.parameter_count(), 8);
    assert_eq!(p.parameter_name(5), Some(":x"));
    assert_eq!(p.parameter_name(1), None);
    assert_eq!(p.parameter_name(0), None);
    assert_eq!(p.parameter_index(":X"), Some(8));
    assert_eq!(p.parameter_index(":x"), Some(5));
    assert!(db.execute_prepared(&p, &[Value::Null]).is_err());
    let p = db.prepare("SELECT :x, ?1").unwrap();
    assert_eq!(p.parameter_count(), 1);
    assert_eq!(p.parameter_name(1), Some(":x"));
    assert_eq!(
        rows(
            db.execute_prepared_named(&p, &[(":x", Value::Null)])
                .unwrap()
        ),
        vec![vec![Value::Null, Value::Null]]
    );
    let p = db.prepare("SELECT ?1, ?01").unwrap();
    assert_eq!(p.parameter_name(1), None);
    assert!(db.execute_prepared_named(&p, &[]).is_err());
    db.execute_sql("CREATE TABLE t(n INTEGER); INSERT INTO t VALUES(1)")
        .unwrap();
    assert!(db
        .execute_params(
            "SELECT n + ?1 FROM t GROUP BY n + ?01",
            &[Value::Integer(2)]
        )
        .is_ok());
}
#[test]
fn named_keys_are_exact_and_complete() {
    let mut db = Database::new();
    let p = db.prepare("SELECT :نام, @x, $x, :X").unwrap();
    let v = Value::Integer(4);
    let valid = [
        (":نام", v.clone()),
        ("@x", v.clone()),
        ("$x", v.clone()),
        (":X", v.clone()),
    ];
    assert_eq!(
        rows(db.execute_prepared_named(&p, &valid).unwrap()),
        vec![vec![v; 4]]
    );
    assert!(db.execute_prepared_named(&p, &valid[..3]).is_err());
    let mut extra = valid.to_vec();
    extra.push((":x", Value::Null));
    assert!(db.execute_prepared_named(&p, &extra).is_err());
    extra.pop();
    extra.push((":X", Value::Null));
    assert!(db.execute_prepared_named(&p, &extra).is_err());
}
#[test]
fn invalid_slots_and_nonvalue_positions() {
    let db = Database::new();
    for sql in [
        "SELECT ?0",
        "SELECT ?32767",
        "SELECT ?99999999999999999999999999999",
        "SELECT :",
        "SELECT @",
        "SELECT $",
        "CREATE TABLE ?(n INTEGER)",
        "CREATE TABLE t(n ?)",
        "CREATE TABLE t(n INTEGER DEFAULT ?)",
    ] {
        assert!(db.prepare(sql).is_err(), "{sql}");
    }
    assert_eq!(
        db.prepare("SELECT ?32766").unwrap().parameter_count(),
        32766
    );
}
#[test]
fn all_missing_bindings_fail_before_batches_or_lazy_execution() {
    let mut db = Database::new();
    assert!(db
        .execute_sql("CREATE TABLE t(n INTEGER); SELECT false AND ?")
        .is_err());
    assert!(db.execute_sql("SELECT * FROM t").is_err());
    assert!(db.execute_sql("BEGIN; SELECT ?").is_err());
    assert!(!db.in_transaction());
    assert!(db
        .execute_atomic("CREATE TABLE t(n INTEGER); SELECT ?")
        .is_err());
    db.execute_sql("CREATE TABLE t(n INTEGER)").unwrap();
    for sql in [
        "SELECT ? FROM t",
        "SELECT CASE WHEN true THEN 1 ELSE ? END",
        "SELECT coalesce(1, ?)",
        "UPDATE t SET n=?",
        "DELETE FROM t WHERE ?",
        "SELECT 1 FROM t LIMIT ?",
    ] {
        assert!(db.execute_sql(sql).is_err(), "{sql}");
    }
    let stmt = rusql::parser::parse_statements("SELECT false AND ?")
        .unwrap()
        .pop()
        .unwrap();
    assert!(db.execute(stmt.clone()).is_err());
    assert!(rusql::exec::execute_stmt(&mut rusql::catalog::Catalog::default(), stmt).is_err());
    if let rusql::ast::Statement::Select(s) =
        rusql::parser::parse_statements("SELECT coalesce(1, ?)")
            .unwrap()
            .pop()
            .unwrap()
    {
        if let rusql::ast::SelectItem::Expr { expr, .. } = &s.projections[0] {
            assert!(rusql::eval::eval_expr(expr, &Default::default(), None).is_err());
        }
    }
}
#[test]
fn bound_dml_join_aggregate_limit_order_and_labels() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t(id INTEGER PRIMARY KEY, s TEXT)")
        .unwrap();
    let p = db.prepare("INSERT INTO t VALUES(?, ?)").unwrap();
    let injection = "'); DROP TABLE t; -- ? :x";
    for (id, text) in [(1, injection), (2, "hello")] {
        db.execute_prepared(&p, &[Value::Integer(id), Value::Text(text.into())])
            .unwrap();
    }
    let p = db
        .prepare("SELECT ?, coalesce(?, 1) FROM t ORDER BY ? LIMIT ? OFFSET ?")
        .unwrap();
    for n in [1, 9] {
        let result = db
            .execute_prepared(
                &p,
                &[
                    Value::Integer(n),
                    Value::Null,
                    Value::Integer(1),
                    Value::Integer(1),
                    Value::Integer(1),
                ],
            )
            .unwrap();
        if let QueryResult::Select { columns, rows } = result {
            assert_eq!(columns, vec!["?", "coalesce(?, 1)"]);
            assert_eq!(rows, vec![vec![Value::Integer(n), Value::Integer(1)]]);
        }
    }
    assert_eq!(
        rows(
            db.execute_params("SELECT s FROM t WHERE id=?", &[Value::Integer(1)])
                .unwrap()
        )[0][0],
        Value::Text(injection.into())
    );
    assert_eq!(rows(db.execute_params("SELECT sum(a.id + ?) FROM t a JOIN t b ON a.id = b.id + ? WHERE a.id > ? HAVING count(?) > ?", &[Value::Integer(2),Value::Integer(0),Value::Integer(0),Value::Integer(1),Value::Integer(0)]).unwrap()),vec![vec![Value::Integer(7)]]);
    db.execute_params(
        "UPDATE t SET s=? WHERE ?=id",
        &[Value::Text("changed".into()), Value::Integer(1)],
    )
    .unwrap();
    db.execute_params("DELETE FROM t WHERE id=?", &[Value::Integer(2)])
        .unwrap();
    assert_eq!(
        rows(db.execute_sql("SELECT s FROM t").unwrap().pop().unwrap()),
        vec![vec![Value::Text("changed".into())]]
    );
}
#[test]
fn bound_indexes_agree_with_scans_for_exact_value_types() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE a(n INTEGER, b BLOB); CREATE TABLE b(n INTEGER, b BLOB); CREATE INDEX idx ON a(n,b)").unwrap();
    for n in [1, 9007199254740993, i64::MAX] {
        for table in ["a", "b"] {
            db.execute_params(
                &format!("INSERT INTO {table} VALUES(?,?)"),
                &[Value::Integer(n), Value::Blob(vec![0, 255])],
            )
            .unwrap();
        }
    }
    for n in [
        Value::Null,
        Value::Integer(1),
        Value::Real(9007199254740992.0),
        Value::Integer(9007199254740993),
        Value::Real(i64::MAX as f64),
    ] {
        let values = [n, Value::Blob(vec![0, 255])];
        let a = rows(
            db.execute_params("SELECT n FROM a x WHERE ?=x.n AND b=?", &values)
                .unwrap(),
        );
        let b = rows(
            db.execute_params("SELECT n FROM b x WHERE ?=x.n AND b=?", &values)
                .unwrap(),
        );
        assert_eq!(a, b);
    }
}

#[test]
fn sparse_values_mixed_slots_and_all_expression_roots_are_preflighted() {
    let mut db = Database::new();
    let p = db.prepare("SELECT ?3, ?, :x, ?1, :x").unwrap();
    let values = (1..=5).map(Value::Integer).collect::<Vec<_>>();
    assert_eq!(
        rows(db.execute_prepared(&p, &values).unwrap()),
        vec![vec![
            Value::Integer(3),
            Value::Integer(4),
            Value::Integer(5),
            Value::Integer(1),
            Value::Integer(5)
        ]]
    );
    assert!(db.execute_prepared(&p, &values[..4]).is_err());
    let mut extra = values;
    extra.push(Value::Null);
    assert!(db.execute_prepared(&p, &extra).is_err());
    db.execute_sql("CREATE TABLE t(n INTEGER)").unwrap();
    for sql in [
        "SELECT 1 FROM t a LEFT JOIN t b ON ?",
        "SELECT count(*) FROM t GROUP BY ?",
        "SELECT count(*) FROM t HAVING ?",
        "SELECT 1 FROM t ORDER BY ?",
        "SELECT 1 FROM t OFFSET ?",
        "SELECT 1 WHERE false AND ?",
        "SELECT CASE ? WHEN 1 THEN ? ELSE ? END",
    ] {
        assert!(db.execute_sql(sql).is_err(), "{sql}");
    }
    assert_eq!(
        db.prepare("SELECT '?', \"?\" /* :x /* @x */ $x */ FROM t -- ?")
            .unwrap()
            .parameter_count(),
        0
    );
}

#[test]
fn direct_expression_depth_is_checked_before_recursive_evaluation() {
    use rusql::ast::{Expr, UnaryOp};
    let mut expr = Expr::Literal(Value::Integer(1));
    for _ in 0..129 {
        expr = Expr::Unary {
            op: UnaryOp::Neg,
            expr: Box::new(expr),
        };
    }
    assert!(rusql::eval::eval_expr(&expr, &Default::default(), None).is_err());
}
