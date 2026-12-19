use rusql::lexer::{tokenize, Token};
use rusql::parser::parse_statements;

#[test]
fn statements_require_separators_but_not_a_final_semicolon() {
    assert_eq!(parse_statements("; SELECT 1; ; SELECT 2").unwrap().len(), 2);
    for sql in [
        "SELECT 1 SELECT 2",
        "SELECT 1 SELECT",
        "BEGIN COMMIT",
        "CREATE TABLE t (v INT) INSERT INTO t VALUES (1)",
    ] {
        assert!(parse_statements(sql).is_err(), "accepted {sql}");
    }
}

#[test]
fn comments_are_nested_and_must_be_terminated() {
    assert_eq!(
        parse_statements("/* outer /* inner */ ; ' */ SELECT 1; -- ; ignored")
            .unwrap()
            .len(),
        1
    );
    for sql in ["/*", "/* unfinished", "SELECT 1; /* outer /* inner */"] {
        let error = tokenize(sql).unwrap_err();
        assert!(error.message.contains("unterminated block comment"));
    }
    assert_eq!(tokenize("-- no newline").unwrap(), vec![Token::Eof]);
}

#[test]
fn identifiers_can_be_quoted_but_cannot_be_empty() {
    assert!(parse_statements("CREATE TABLE \"select\" (\"from\" TEXT)").is_ok());
    assert!(parse_statements("CREATE TABLE select (v TEXT)").is_err());
    for sql in [
        "SELECT \"\"",
        "CREATE TABLE `` (v TEXT)",
        "SELECT 1 AS \"\"",
    ] {
        assert!(parse_statements(sql).is_err(), "accepted {sql}");
    }
    assert!(parse_statements("SELECT \"a\"\"b\" FROM \"with space\"").is_ok());
}

#[test]
fn malformed_and_out_of_range_real_literals_are_rejected() {
    for sql in ["SELECT 1e", "SELECT 1e+", "SELECT .1e-", "SELECT 1e999"] {
        assert!(tokenize(sql).is_err(), "accepted {sql}");
    }
    assert!(parse_statements("SELECT 1e-3, .5, 42.0").is_ok());
}

#[test]
fn type_parameters_accept_integers_and_reject_other_tokens() {
    for sql in [
        "CREATE TABLE t (v VARCHAR(4))",
        "CREATE TABLE t (v DECIMAL(9, 2))",
        "CREATE TABLE t (v INTEGER(11))",
        "SELECT CAST('x' AS VARCHAR(10))",
    ] {
        assert!(parse_statements(sql).is_ok(), "{sql}");
    }
    for sql in [
        "CREATE TABLE t (v VARCHAR(anything))",
        "CREATE TABLE t (v CHAR(-1))",
    ] {
        let error = parse_statements(sql).unwrap_err();
        assert!(error.message.contains("type parameter"), "{error}");
    }
    for sql in [
        "CREATE TABLE t (v VARCHAR())",
        "CREATE TABLE t (v DECIMAL(9, 2, 3))",
    ] {
        assert!(parse_statements(sql).is_err(), "{sql}");
    }
    assert!(parse_statements("CREATE TABLE t (a VARCHAR, b DECIMAL)").is_ok());
}

#[test]
fn joins_require_an_explicit_predicate_except_cross_joins() {
    for sql in [
        "SELECT * FROM a JOIN b",
        "SELECT * FROM a LEFT JOIN b WHERE a.id = b.id",
        "SELECT * FROM a INNER JOIN b",
    ] {
        assert!(parse_statements(sql).is_err(), "accepted {sql}");
    }
    assert!(parse_statements("SELECT * FROM a CROSS JOIN b").is_ok());
    assert!(parse_statements("SELECT * FROM a LEFT JOIN b ON a.id = b.id").is_ok());
}

#[test]
fn incomplete_constraints_cases_and_duplicate_assignments_are_rejected() {
    for sql in [
        "CREATE TABLE t (v INTEGER PRIMARY)",
        "UPDATE t SET v = 1, V = 2",
        "SELECT CASE 1 END",
        "SELECT CASE ELSE 2 END",
    ] {
        assert!(parse_statements(sql).is_err(), "accepted {sql}");
    }
    assert!(parse_statements("SELECT CASE WHEN TRUE THEN 1 ELSE 2 END").is_ok());
}

#[test]
fn the_entire_signed_integer_range_is_parseable() {
    use rusql::{MemoryDatabase as Database, QueryResult, Value};
    let results = Database::new()
        .execute_sql("SELECT -9223372036854775808, 9223372036854775807")
        .unwrap();
    assert!(matches!(
        &results[0],
        QueryResult::Select { rows, .. }
            if rows == &vec![vec![Value::Integer(i64::MIN), Value::Integer(i64::MAX)]]
    ));
    for sql in [
        "SELECT 9223372036854775808",
        "SELECT -9223372036854775809",
        "SELECT 18446744073709551616",
        "SELECT +9223372036854775808",
    ] {
        assert!(parse_statements(sql).is_err(), "accepted {sql}");
    }
}

#[test]
fn deeply_nested_and_long_expressions_fail_gracefully() {
    for expr in [
        format!("{}1{}", "(".repeat(2000), ")".repeat(2000)),
        format!("{}TRUE", "NOT ".repeat(2000)),
        format!("{}1", "+".repeat(2000)),
        vec!["1"; 3000].join("+"),
        format!("1{}", " IS NULL".repeat(3000)),
    ] {
        let error = parse_statements(&format!("SELECT {expr}")).unwrap_err();
        assert!(error.message.contains("limit"), "{error}");
    }
    // Limits apply to expression depth, not to batch size or number of rows.
    let sql = format!(
        "INSERT INTO t VALUES {}",
        vec!["(1, 'value', 2, 3)"; 1000].join(",")
    );
    assert!(parse_statements(&sql).is_ok());
    assert!(parse_statements(&"SELECT 1;".repeat(2000)).is_ok());
}
