use rusql::{MemoryDatabase as Database, QueryLimits, QueryResult, Value};

fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    match db.execute_sql(sql).unwrap().pop().unwrap() {
        QueryResult::Select { mut rows, .. } => {
            // SQL without ORDER BY does not promise encounter order.
            rows.sort();
            rows
        }
        other => panic!("expected SELECT, got {other:?}"),
    }
}

fn ids(pairs: &[(i64, Option<i64>)]) -> Vec<Vec<Value>> {
    pairs
        .iter()
        .map(|&(left, right)| {
            vec![
                Value::Integer(left),
                right.map_or(Value::Null, Value::Integer),
            ]
        })
        .collect()
}

// The literal expectations also check the reference path: equality hashing
// must preserve the evaluator's exact numeric, NULL and duplicate semantics.
fn check_paths(db: &mut Database, sql: &str, expected: &[Vec<Value>]) {
    assert_eq!(rows(db, sql), expected, "equality join: {sql}");
    assert_eq!(
        rows(db, &format!("{sql} AND TRUE")),
        expected,
        "general ON predicate: {sql}"
    );
}

#[test]
fn equality_joins_preserve_exact_numeric_keys_nulls_and_duplicate_rows() {
    let mut db = Database::new();
    db.execute_sql(
        "CREATE TABLE a(id INTEGER, k INTEGER);
         CREATE TABLE b(id INTEGER, k REAL);
         INSERT INTO a VALUES (1, 0), (2, 1), (3, 9007199254740992),
                              (4, 9007199254740993), (5, NULL);
         INSERT INTO b VALUES (10, -0.0), (11, 1.0),
                              (12, 9007199254740992.0), (13, NULL), (14, 1.0);",
    )
    .unwrap();

    let inner = ids(&[(1, Some(10)), (2, Some(11)), (2, Some(14)), (3, Some(12))]);
    let left = ids(&[
        (1, Some(10)),
        (2, Some(11)),
        (2, Some(14)),
        (3, Some(12)),
        (4, None),
        (5, None),
    ]);
    for on in ["a.k = b.k", "b.k = a.k"] {
        check_paths(
            &mut db,
            &format!("SELECT a.id, b.id FROM a JOIN b ON {on}"),
            &inner,
        );
        check_paths(
            &mut db,
            &format!("SELECT a.id, b.id FROM a LEFT JOIN b ON {on}"),
            &left,
        );
    }
}

#[test]
fn composite_binary_keys_preserve_aliases_multiplicity_and_null_extensions() {
    let mut db = Database::new();
    db.execute_sql(
        "CREATE TABLE a(id INTEGER, k INTEGER, tag BLOB);
         CREATE TABLE b(id INTEGER, k INTEGER, tag BLOB);
         INSERT INTO a VALUES (1, 7, X'00FF'), (2, 7, X''),
                              (3, 7, NULL), (4, 8, X'00FF');
         INSERT INTO b VALUES (10, 7, X'00FF'), (11, 7, X'00FF'),
                              (12, 7, X''), (13, 7, NULL), (14, 9, X'00FF');",
    )
    .unwrap();
    check_paths(
        &mut db,
        "SELECT l.id, r.id FROM a l LEFT JOIN b r ON r.k = l.k AND l.tag = r.tag",
        &ids(&[
            (1, Some(10)),
            (1, Some(11)),
            (2, Some(12)),
            (3, None),
            (4, None),
        ]),
    );
}

#[test]
fn equality_join_keys_keep_booleans_distinct_from_numeric_values() {
    let mut db = Database::new();
    db.execute_sql(
        "CREATE TABLE a(id INTEGER, k BOOLEAN);
         CREATE TABLE b(id INTEGER, k INTEGER);
         INSERT INTO a VALUES (1, TRUE), (2, FALSE), (3, NULL);
         INSERT INTO b VALUES (10, 1), (11, 0), (12, NULL);",
    )
    .unwrap();
    check_paths(
        &mut db,
        "SELECT a.id, b.id FROM a LEFT JOIN b ON a.k = b.k",
        &ids(&[(1, None), (2, None), (3, None)]),
    );
}

#[test]
fn equality_and_general_join_paths_enforce_pair_budgets_even_without_matches() {
    let mut db = Database::new();
    db.execute_sql(
        "CREATE TABLE a(id INTEGER, k INTEGER);
         CREATE TABLE b(id INTEGER, k INTEGER);
         INSERT INTO a VALUES (1, 1), (2, NULL);
         INSERT INTO b VALUES (10, 9), (11, NULL);",
    )
    .unwrap();
    for suffix in ["", " AND TRUE"] {
        let sql = format!("SELECT a.id, b.id FROM a LEFT JOIN b ON a.k = b.k{suffix}");
        db.set_query_limits(QueryLimits {
            max_join_pairs: 3,
            ..QueryLimits::default()
        });
        let error = db.execute_sql(&sql).unwrap_err();
        assert!(error.to_string().contains("join pair limit"), "{error}");
        db.set_query_limits(QueryLimits {
            max_join_pairs: 4,
            ..QueryLimits::default()
        });
        assert_eq!(rows(&mut db, &sql), ids(&[(1, None), (2, None)]));
    }
}
