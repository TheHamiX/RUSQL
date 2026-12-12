use rusql::{MemoryDatabase as Database, QueryResult, Value};

fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    let QueryResult::Select { rows, .. } = db.execute_sql(sql).unwrap().pop().unwrap() else {
        panic!("expected SELECT")
    };
    rows
}

#[test]
fn derived_binding_rejects_all_inherited_row_scopes_before_execution() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t(n INT); CREATE TABLE empty(n INT); INSERT INTO t VALUES(7)")
        .unwrap();
    for sql in [
        "SELECT (SELECT d.n FROM (SELECT t.n AS n) d) FROM t",
        "SELECT (SELECT d.n FROM (SELECT t.n AS n) d) FROM empty t",
        "SELECT (SELECT d.n FROM (SELECT n AS n) d) FROM t",
        "SELECT (SELECT (SELECT d.n FROM (SELECT t.n AS n) d)) FROM t",
        "SELECT (SELECT d.n FROM (WITH c AS (SELECT t.n AS n) SELECT n FROM c) d) FROM t",
        "SELECT (SELECT d.n FROM (SELECT (SELECT t.n) AS n) d) FROM t",
        "SELECT (SELECT d.n FROM (SELECT 1 AS n UNION ALL SELECT t.n) d) FROM t",
        "SELECT (SELECT d.n FROM (SELECT 1 AS n) d JOIN (SELECT t.n AS n) e ON TRUE) FROM t",
    ] {
        let result = db.execute_sql(sql);
        assert!(
            result.is_err(),
            "accepted outer reference: {sql}: {result:?}"
        );
    }
}

#[test]
fn derived_boundaries_preserve_lexical_ctes_and_internal_correlation() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t(n INT); INSERT INTO t VALUES(7)")
        .unwrap();
    for sql in [
        "WITH c(n) AS (SELECT 11) SELECT (SELECT d.n FROM (SELECT n FROM c) d) FROM t",
        "WITH c(n) AS (SELECT 11) SELECT (SELECT d.n FROM (SELECT (SELECT c.n) AS n FROM c) d) FROM t",
        "SELECT (SELECT d.n FROM (WITH c(n) AS (SELECT 11) SELECT n FROM c) d) FROM t",
        "SELECT (SELECT d.n FROM (SELECT 11 AS n) d WHERE EXISTS(SELECT 1 WHERE d.n=11)) FROM t",
        "SELECT (SELECT d.n FROM (SELECT 11 AS n UNION SELECT 11) d) FROM t",
    ] {
        assert_eq!(rows(&mut db, sql), vec![vec![Value::Integer(11)]], "{sql}");
    }
    // Explicit CTEs retain the existing correlated-query contract.
    assert_eq!(
        rows(
            &mut db,
            "SELECT (WITH c(n) AS (SELECT t.n) SELECT n FROM c) FROM t"
        ),
        vec![vec![Value::Integer(7)]]
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT (WITH c(n) AS (SELECT t.n) SELECT d.n FROM (SELECT n FROM c) d) FROM t"
        ),
        vec![vec![Value::Integer(7)]]
    );
}

#[test]
fn prepared_and_direct_execution_share_derived_binding_rejection() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t(n INT); INSERT INTO t VALUES(7)")
        .unwrap();
    let sql = "SELECT (SELECT d.n FROM (SELECT t.n + :delta AS n) d) FROM t";
    let p = db.prepare(sql).unwrap();
    assert_eq!(p.parameter_count(), 1);
    assert!(db
        .execute_prepared_named(&p, &[(":delta", Value::Integer(1))])
        .is_err());
    let statement =
        rusql::parser::parse_statements("SELECT (SELECT d.n FROM (SELECT t.n AS n) d) FROM t")
            .unwrap()
            .pop()
            .unwrap();
    assert!(db.execute(statement).is_err());
    // Repeated execution still sees the same parameter slots through wrappers.
    let p = db.prepare("WITH c(n) AS (SELECT :x) SELECT d.n AS n FROM (SELECT n + :x AS n FROM c UNION ALL SELECT ?3) d ORDER BY n").unwrap();
    assert_eq!(p.parameter_count(), 3);
    assert_eq!(
        db.execute_prepared(&p, &[Value::Integer(2), Value::Null, Value::Integer(8)])
            .unwrap(),
        QueryResult::Select {
            columns: vec!["n".into()],
            rows: vec![vec![Value::Integer(4)], vec![Value::Integer(8)]]
        }
    );
    assert_eq!(
        db.execute_prepared(&p, &[Value::Integer(3), Value::Null, Value::Integer(9)])
            .unwrap(),
        QueryResult::Select {
            columns: vec!["n".into()],
            rows: vec![vec![Value::Integer(6)], vec![Value::Integer(9)]]
        }
    );
}

#[test]
fn rejected_derived_binding_rolls_back_atomic_dml() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t(n INT); INSERT INTO t VALUES(7)")
        .unwrap();
    assert!(db
        .execute_atomic(
            "INSERT INTO t VALUES(8); SELECT (SELECT d.n FROM (SELECT t.n AS n) d) FROM t"
        )
        .is_err());
    assert_eq!(
        rows(&mut db, "SELECT n FROM t"),
        vec![vec![Value::Integer(7)]]
    );
}

#[test]
fn derived_wrappers_preserve_direct_ast_and_cursor_read_routing() {
    use rusql::ast::{CommonTableExpr, Statement};
    let mut db = Database::new();
    let body = rusql::parser::parse_statements("SELECT n FROM c")
        .unwrap()
        .pop()
        .unwrap();
    let source = rusql::parser::parse_statements("SELECT 13 AS n")
        .unwrap()
        .pop()
        .unwrap();
    // Existing CommonTableExpr literals need no new field to mark a source.
    let query = Statement::With {
        ctes: vec![CommonTableExpr {
            name: "c".into(),
            columns: vec![],
            query: Box::new(Statement::Derived(Box::new(source))),
        }],
        body: Box::new(body),
    };
    let expected = QueryResult::Select {
        columns: vec!["n".into()],
        rows: vec![vec![Value::Integer(13)]],
    };
    assert_eq!(db.execute(query.clone()).unwrap(), expected);
    assert_eq!(
        rusql::exec::execute_stmt(&mut rusql::catalog::Catalog::default(), query).unwrap(),
        expected
    );
    assert_eq!(
        db.query("WITH c(n) AS (SELECT 13) SELECT d.n FROM (SELECT n FROM c) d")
            .unwrap()
            .collect::<rusql::Result<Vec<_>>>()
            .unwrap(),
        vec![vec![Value::Integer(13)]]
    );
    let result =
        db.execute_sql("CREATE TABLE should_not_exist(n INT); SELECT d.n FROM (SELECT ? AS n) d");
    assert!(result.is_err());
    assert!(!db.table_names().contains(&"should_not_exist".into()));
}

#[test]
fn derived_queries_remain_reads_on_read_only_connections() {
    let dir = std::env::temp_dir().join(format!(
        "rusql_derived_read_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("db");
    {
        let mut db = Database::open(&path).unwrap();
        db.execute_sql("CREATE TABLE t(n INT); INSERT INTO t VALUES(17)")
            .unwrap();
    }
    {
        let mut db = Database::open_with_options(
            &path,
            rusql::OpenOptions {
                read_only: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            rows(&mut db, "SELECT d.n FROM (SELECT n FROM t) d"),
            vec![vec![Value::Integer(17)]]
        );
        assert!(db
            .execute_atomic("SELECT d.n FROM (SELECT n FROM t) d")
            .is_ok());
        assert_eq!(
            db.query("SELECT d.n FROM (SELECT n FROM t) d")
                .unwrap()
                .collect::<rusql::Result<Vec<_>>>()
                .unwrap(),
            vec![vec![Value::Integer(17)]]
        );
        db.begin().unwrap();
        rows(&mut db, "SELECT d.n FROM (SELECT n FROM t) d");
        db.commit().unwrap();
    }
    std::fs::remove_dir_all(dir).unwrap();
}
