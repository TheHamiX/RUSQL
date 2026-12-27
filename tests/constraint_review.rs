use rusql::ast::{BinaryOp, ColumnDef, Expr, Statement, TableConstraint};
use rusql::value::DataType;
use rusql::{MemoryDatabase as Database, QueryResult, Value};

fn constrained_ast(expr: Expr) -> Statement {
    Statement::CreateConstrainedTable {
        name: "t".into(),
        if_not_exists: false,
        columns: vec![ColumnDef {
            name: "n".into(),
            data_type: DataType::Integer,
            not_null: false,
            primary_key: false,
            unique: false,
            default: None,
            autoincrement: false,
            collation: None,
            hidden: false,
        }],
        constraints: vec![TableConstraint::Check { expr }],
        temporary: false,
    }
}

#[test]
fn unreplayable_direct_check_ast_is_rejected_before_publication() {
    let mut expr = Expr::Literal(Value::Integer(0));
    for _ in 0..90 {
        expr = Expr::Binary {
            left: Box::new(Expr::Literal(Value::Integer(1))),
            op: BinaryOp::Add,
            right: Box::new(expr),
        };
    }
    let mut db = Database::new();
    assert!(db.execute(constrained_ast(expr)).is_err());
    assert!(db.schema_text().is_empty());
    db.execute_sql("CREATE TABLE t(n INT)").unwrap();
}

#[test]
fn check_serialization_size_limit_is_enforced_before_publication() {
    // The AST payload fits in 16 MiB, but quoting doubles its SQL size.
    let expr = Expr::Binary {
        left: Box::new(Expr::Literal(Value::Text("'".repeat(8 * 1024 * 1024)))),
        op: BinaryOp::Neq,
        right: Box::new(Expr::Literal(Value::Text(String::new()))),
    };
    let mut db = Database::new();
    assert!(db.execute(constrained_ast(expr)).is_err());
    assert!(db.schema_text().is_empty());
    db.execute_sql("CREATE TABLE t(n INT)").unwrap();
}

fn check_roundtrip(name: &str, create: &str, accepted: &str, rejected: &str) {
    let dir = std::env::temp_dir().join(format!(
        "rusql_constraint_review_{name}_{}_{}",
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
        db.execute_sql(create).unwrap();
        db.execute_sql(accepted).unwrap();
        assert!(db.execute_sql(rejected).is_err());
        let mut restored = Database::new();
        restored.restore_sql(&db.dump_sql().unwrap()).unwrap();
        assert!(restored.execute_sql(rejected).is_err());
    }
    {
        let mut db = Database::open(&path).unwrap();
        db.execute_sql(accepted).unwrap();
        assert!(db.execute_sql(rejected).is_err());
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn accepted_check_larger_than_one_megabyte_survives_save_and_reopen() {
    let text = "x".repeat(1024 * 1024 + 1);
    check_roundtrip(
        "large",
        &format!("CREATE TABLE t(n INT, CHECK(n > LENGTH('{text}')))"),
        "INSERT INTO t VALUES(2000000)",
        "INSERT INTO t VALUES(1)",
    );
}

#[test]
fn long_operator_chain_check_survives_save_and_reopen() {
    let expression = format!("n{} > 0", " + 0".repeat(100));
    check_roundtrip(
        "chain",
        &format!("CREATE TABLE t(n INT, CHECK({expression}))"),
        "INSERT INTO t VALUES(1)",
        "INSERT INTO t VALUES(0)",
    );
}

#[test]
fn check_replay_preserves_operator_precedence_and_right_associativity() {
    for expression in [
        "n - (10 - 3) = 1",
        "(n + 1) * 2 = 18",
        "n / (10 / 2) = 1",
        "NOT (n = 7 OR n = 9)",
        "(n > 0) = TRUE",
        "(n BETWEEN 2 AND 10) = TRUE",
        "n BETWEEN (1 + 1) AND (11 - 1)",
        "NOT (n IN (8, 9) AND n IS NOT NULL)",
        "CASE WHEN n = 8 THEN n ELSE n - 1 END > 0",
        "CAST(n AS TEXT) || ('a' || 'b') NOT LIKE '8%'",
    ] {
        let mut original = Database::new();
        original
            .execute_sql(&format!("CREATE TABLE t(n INT, CHECK ({expression}))"))
            .unwrap();
        let mut restored = Database::new();
        restored.restore_sql(&original.dump_sql().unwrap()).unwrap();
        for n in -2..13 {
            let insert = format!("INSERT INTO t VALUES({n})");
            assert_eq!(
                original.execute_sql(&insert).is_ok(),
                restored.execute_sql(&insert).is_ok(),
                "CHECK {expression}, n={n}"
            );
        }
    }
}

#[test]
fn implicit_parent_key_does_not_depend_on_unrelated_parent_columns() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE parent(id INT PRIMARY KEY, unrelated TEXT); CREATE TABLE child(id INT REFERENCES parent); INSERT INTO parent VALUES(1,'discard'); INSERT INTO child VALUES(1)").unwrap();
    db.execute_sql("ALTER TABLE parent DROP COLUMN unrelated")
        .unwrap();
    assert!(db.execute_sql("ALTER TABLE parent DROP COLUMN id").is_err());
    assert!(db.execute_sql("INSERT INTO child VALUES(2)").is_err());
    let QueryResult::Select { rows, .. } = db
        .execute_sql("SELECT * FROM parent")
        .unwrap()
        .pop()
        .unwrap()
    else {
        panic!("expected query")
    };
    assert_eq!(rows, vec![vec![Value::Integer(1)]]);
    let mut copy = Database::new();
    copy.restore_sql(&db.dump_sql().unwrap()).unwrap();
    assert!(copy.execute_sql("DELETE FROM parent").is_err());
}
