use std::cmp::Ordering;
use std::collections::{hash_map::DefaultHasher, BTreeSet, HashSet};
use std::hash::{Hash, Hasher};

use rusql::{DataType, MemoryDatabase as Database, QueryResult, Value};

fn query(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    match db.execute_sql(sql).unwrap().pop().unwrap() {
        QueryResult::Select { rows, .. } => rows,
        other => panic!("expected SELECT, got {other:?}"),
    }
}

fn hash(value: &Value) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

#[test]
fn boolean_operators_follow_three_valued_logic() {
    let mut db = Database::new();
    let operands = [("TRUE", Some(true)), ("FALSE", Some(false)), ("NULL", None)];
    for (left_sql, left) in operands {
        for (right_sql, right) in operands {
            let and = match (left, right) {
                (Some(false), _) | (_, Some(false)) => Value::Boolean(false),
                (Some(true), Some(true)) => Value::Boolean(true),
                _ => Value::Null,
            };
            let or = match (left, right) {
                (Some(true), _) | (_, Some(true)) => Value::Boolean(true),
                (Some(false), Some(false)) => Value::Boolean(false),
                _ => Value::Null,
            };
            assert_eq!(
                query(
                    &mut db,
                    &format!("SELECT {left_sql} AND {right_sql}, {left_sql} OR {right_sql};")
                ),
                vec![vec![and, or]],
                "left={left_sql}, right={right_sql}"
            );
        }
    }
    assert_eq!(
        query(&mut db, "SELECT NOT NULL, NOT TRUE, NOT FALSE;"),
        vec![vec![
            Value::Null,
            Value::Boolean(false),
            Value::Boolean(true)
        ]]
    );
}

#[test]
fn boolean_short_circuit_avoids_unneeded_errors() {
    let mut db = Database::new();
    assert_eq!(
        query(&mut db, "SELECT FALSE AND 1 / 0, TRUE OR 1 / 0;"),
        vec![vec![Value::Boolean(false), Value::Boolean(true)]]
    );
    assert!(db.execute_sql("SELECT NULL AND 1 / 0;").is_err());
    assert!(db.execute_sql("SELECT NULL OR 1 / 0;").is_err());
}

#[test]
fn in_list_preserves_unknown_until_a_match_is_found() {
    let mut db = Database::new();
    assert_eq!(
        query(
            &mut db,
            "SELECT 1 IN (2, NULL), 1 NOT IN (2, NULL), 1 IN (NULL, 1), \
             1 NOT IN (NULL, 1), NULL IN (1), 1 IN (2), 1 NOT IN (2);"
        ),
        vec![vec![
            Value::Null,
            Value::Null,
            Value::Boolean(true),
            Value::Boolean(false),
            Value::Null,
            Value::Boolean(false),
            Value::Boolean(true),
        ]]
    );
    assert_eq!(
        query(&mut db, "SELECT NULL IN (), NULL NOT IN ();"),
        vec![vec![Value::Boolean(false), Value::Boolean(true)]]
    );
}

#[test]
fn between_combines_sql_comparisons_with_unknown() {
    let mut db = Database::new();
    assert_eq!(
        query(
            &mut db,
            "SELECT 1 BETWEEN 2 AND NULL, 1 BETWEEN NULL AND 0, \
             3 BETWEEN 2 AND NULL, 1 NOT BETWEEN 2 AND NULL;"
        ),
        vec![vec![
            Value::Boolean(false),
            Value::Boolean(false),
            Value::Null,
            Value::Boolean(true),
        ]]
    );
}

#[test]
fn null_selection_functions_evaluate_only_needed_arguments() {
    let mut db = Database::new();
    assert_eq!(
        query(
            &mut db,
            "SELECT COALESCE(NULL, 7, 1 / 0), IFNULL(8, 1 / 0), \
             IFNULL(NULL, 9), COALESCE(NULL, NULL);"
        ),
        vec![vec![
            Value::Integer(7),
            Value::Integer(8),
            Value::Integer(9),
            Value::Null
        ]]
    );
    for sql in [
        "SELECT COALESCE();",
        "SELECT IFNULL(1);",
        "SELECT IFNULL(1, 2, 3);",
    ] {
        assert!(db.execute_sql(sql).is_err(), "{sql}");
    }
}

#[test]
fn sum_validates_even_a_single_value_and_count_rejects_distinct_star() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (s TEXT, b BOOLEAN); INSERT INTO t VALUES ('x', TRUE);")
        .unwrap();
    assert!(db.execute_sql("SELECT SUM(s) FROM t;").is_err());
    assert_eq!(
        query(&mut db, "SELECT SUM(b) FROM t;"),
        vec![vec![Value::Integer(1)]]
    );
    assert!(db.execute_sql("SELECT COUNT(DISTINCT *) FROM t;").is_err());
    assert!(db.execute_sql("SELECT LOWER(DISTINCT s) FROM t;").is_err());
    assert_eq!(
        query(&mut db, "SELECT SUM(b) FROM t WHERE FALSE;"),
        vec![vec![Value::Null]]
    );
}

#[test]
fn integer_real_comparison_preserves_large_integer_precision() {
    let mut db = Database::new();
    assert_eq!(
        query(
            &mut db,
            "SELECT 9007199254740993 = 9007199254740992.0, \
             9007199254740993 > 9007199254740992.0, \
             9223372036854775807 < 9223372036854775808.0, -1 < -0.5, 0 > -0.5;"
        ),
        vec![vec![
            Value::Boolean(false),
            Value::Boolean(true),
            Value::Boolean(true),
            Value::Boolean(true),
            Value::Boolean(true),
        ]]
    );
}

#[test]
fn numeric_ordering_and_hashing_obey_collection_contracts() {
    let values = vec![
        Value::Null,
        Value::Boolean(false),
        Value::Boolean(true),
        Value::Real(f64::NEG_INFINITY),
        Value::Integer(i64::MIN),
        Value::Real(i64::MIN as f64),
        Value::Integer(-1),
        Value::Real(-0.5),
        Value::Integer(0),
        Value::Real(-0.0),
        Value::Real(0.0),
        Value::Real(0.5),
        Value::Integer(1),
        Value::Real(1.0),
        Value::Integer(9_007_199_254_740_992),
        Value::Integer(9_007_199_254_740_993),
        Value::Real(9_007_199_254_740_992.0),
        Value::Integer(i64::MAX),
        Value::Real(i64::MAX as f64),
        Value::Real(f64::INFINITY),
        Value::Real(f64::NAN),
        Value::Real(f64::from_bits(0xfff8_0000_0000_0123)),
        Value::Text(String::new()),
    ];
    for left in &values {
        for right in &values {
            assert_eq!(left.cmp(right), right.cmp(left).reverse());
            if left == right {
                assert_eq!(hash(left), hash(right), "{left:?} != {right:?} by hash");
            }
            for third in &values {
                if left <= right && right <= third {
                    assert!(
                        left <= third,
                        "nontransitive: {left:?} <= {right:?} <= {third:?}"
                    );
                }
            }
        }
    }
    let ordered: BTreeSet<_> = values.iter().cloned().collect();
    let hashed: HashSet<_> = values.iter().cloned().collect();
    assert_eq!(ordered.len(), hashed.len());
    for value in ordered {
        assert!(hashed.contains(&value));
    }
    assert_eq!(Value::Real(-0.0).cmp(&Value::Integer(0)), Ordering::Equal);
}

#[test]
fn signed_zero_is_consistent_in_grouping_distinct_and_unique_indexes() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (x REAL); INSERT INTO t VALUES (0.0), (-0.0);")
        .unwrap();
    assert_eq!(
        query(&mut db, "SELECT COUNT(DISTINCT x) FROM t;"),
        vec![vec![Value::Integer(1)]]
    );
    assert_eq!(
        query(&mut db, "SELECT x, COUNT(*) FROM t GROUP BY x;"),
        vec![vec![Value::Real(0.0), Value::Integer(2)]]
    );
    assert!(db.execute_sql("CREATE UNIQUE INDEX idx ON t (x);").is_err());
    db.execute_sql("CREATE TABLE u (x REAL UNIQUE); INSERT INTO u VALUES (-0.0);")
        .unwrap();
    assert!(db.execute_sql("INSERT INTO u VALUES (0.0);").is_err());
    assert_eq!(
        query(&mut db, "SELECT x FROM u WHERE x = 0;"),
        vec![vec![Value::Real(0.0)]]
    );
}

#[test]
fn real_to_integer_conversions_reject_saturation() {
    for f in [
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        9_223_372_036_854_775_808.0,
        -1e20,
    ] {
        let value = Value::Real(f);
        assert_eq!(value.as_i64(), None, "{f:?}");
        assert!(value.coerce_to(DataType::Integer).is_err(), "{f:?}");
    }
    assert_eq!(Value::Real(i64::MIN as f64).as_i64(), Some(i64::MIN));
    assert_eq!(Value::Real(1.75).as_i64(), None);
    assert_eq!(
        Value::Real(-1.75).coerce_to(DataType::Integer).unwrap(),
        Value::Integer(-1)
    );

    let mut db = Database::new();
    assert!(db
        .execute_sql("SELECT CAST(9223372036854775808.0 AS INTEGER);")
        .is_err());
    assert!(db
        .execute_sql("SELECT FLOOR(9223372036854775808.0);")
        .is_err());
    assert_eq!(
        query(
            &mut db,
            "SELECT FLOOR(9223372036854775807), CEIL(9223372036854775807);"
        ),
        vec![vec![Value::Integer(i64::MAX), Value::Integer(i64::MAX)]]
    );
}

#[test]
fn value_decoder_rejects_corrupt_values_and_roundtrips_valid_values() {
    for encoded in [
        "",
        "~x",
        "b",
        "b2",
        "btrue",
        "i",
        "i9223372036854775808",
        "r0",
        "r+000000000000000",
        "r000000000000000g",
        "tbad\\q",
        "tbad\\",
        "traw\ttext",
        "traw\ntext",
    ] {
        assert!(Value::decode(encoded).is_err(), "accepted {encoded:?}");
    }
    for value in [
        Value::Null,
        Value::Boolean(true),
        Value::Boolean(false),
        Value::Integer(i64::MIN),
        Value::Integer(i64::MAX),
        Value::Real(-0.0),
        Value::Real(f64::INFINITY),
        Value::Real(f64::from_bits(0xfff8_0000_0000_0123)),
        Value::Text("سلام\tnewline\nreturn\rbackslash\\".to_string()),
    ] {
        assert_eq!(Value::decode(&value.encode()).unwrap(), value);
    }
}

#[test]
fn like_wildcards_match_unicode_empty_and_repeated_patterns() {
    let mut db = Database::new();
    assert_eq!(
        query(
            &mut db,
            "SELECT 'سلام' LIKE 'س__م', 'سلام' LIKE 'س%م', 'سلام' LIKE 'س_م', \
             '' LIKE '%%', '' LIKE '_', 'abc' LIKE 'a%%_c', NULL LIKE '%';"
        ),
        vec![vec![
            Value::Boolean(true),
            Value::Boolean(true),
            Value::Boolean(false),
            Value::Boolean(true),
            Value::Boolean(false),
            Value::Boolean(true),
            Value::Null,
        ]]
    );
}

#[test]
fn round_preserves_null_and_checks_precision_without_integer_wrapping() {
    let mut db = Database::new();
    assert_eq!(
        query(
            &mut db,
            "SELECT ROUND(1.25, NULL), ROUND(NULL, 2), ROUND(1.25, 1), \
             ROUND(1e308, 308), FLOOR(NULL), CEIL(NULL), SQRT(NULL), POW(1, NULL);"
        ),
        vec![vec![
            Value::Null,
            Value::Null,
            Value::Real(1.3),
            Value::Real(1e308),
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
        ]]
    );
    for sql in [
        "SELECT ROUND(1.25, 'oops');",
        "SELECT ROUND(1.25, 1.5);",
        "SELECT ROUND(1.25, 9223372036854775807);",
        "SELECT ROUND(1.25, -9223372036854775807);",
        "SELECT ROUND(1.25, 309);",
        "SELECT ROUND(1.25, -309);",
        "SELECT ROUND('oops', 1);",
        "SELECT FLOOR('oops');",
        "SELECT CEIL('oops');",
        "SELECT SQRT('oops');",
        "SELECT POW(1, 'oops');",
    ] {
        assert!(db.execute_sql(sql).is_err(), "{sql}");
    }
}

#[test]
fn aggregates_accumulate_without_materializing_values() {
    let mut db = Database::new();
    db.execute_sql(
        "CREATE TABLE t (g INTEGER, v INTEGER, n REAL); \
         INSERT INTO t VALUES (1, 10, 1.5),(1, 20, 2.5),(1, NULL, NULL), \
         (2, 5, 0.5),(2, 5, 0.5),(3, NULL, 3.0);",
    )
    .unwrap();

    // Basic aggregates over a group with a NULL.
    assert_eq!(
        query(
            &mut db,
            "SELECT COUNT(*), COUNT(v), SUM(v), MIN(v), MAX(v), AVG(v) FROM t WHERE g = 1"
        ),
        vec![vec![
            Value::Integer(3),
            Value::Integer(2),
            Value::Integer(30),
            Value::Integer(10),
            Value::Integer(20),
            Value::Real(15.0),
        ]]
    );

    // DISTINCT aggregates deduplicate before accumulating.
    assert_eq!(
        query(
            &mut db,
            "SELECT COUNT(DISTINCT v), SUM(DISTINCT v), AVG(DISTINCT v) FROM t WHERE g = 2"
        ),
        vec![vec![Value::Integer(1), Value::Integer(5), Value::Real(5.0),]]
    );

    // Empty input: COUNT(*) is 0, the rest are NULL.
    assert_eq!(
        query(
            &mut db,
            "SELECT COUNT(*), COUNT(v), SUM(v), MIN(v), MAX(v), AVG(v) FROM t WHERE g = 99"
        ),
        vec![vec![
            Value::Integer(0),
            Value::Integer(0),
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
        ]]
    );

    // GROUP BY keeps per-group counts and a NULL-only group.
    assert_eq!(
        query(
            &mut db,
            "SELECT g, COUNT(*), COUNT(v), SUM(v) FROM t GROUP BY g ORDER BY g"
        ),
        vec![
            vec![
                Value::Integer(1),
                Value::Integer(3),
                Value::Integer(2),
                Value::Integer(30)
            ],
            vec![
                Value::Integer(2),
                Value::Integer(2),
                Value::Integer(2),
                Value::Integer(10)
            ],
            vec![
                Value::Integer(3),
                Value::Integer(1),
                Value::Integer(0),
                Value::Null
            ],
        ]
    );

    // Integer overflow in SUM is still reported.
    db.execute_sql("CREATE TABLE big (n INTEGER); INSERT INTO big VALUES (9223372036854775807)")
        .unwrap();
    assert!(db.execute_sql("SELECT SUM(n) + 1 FROM big").is_err());
    assert!(db.execute_sql("SELECT SUM(n) FROM big").is_ok());
    // Adding two maxima overflows.
    db.execute_sql("INSERT INTO big VALUES (1)").unwrap();
    assert!(db.execute_sql("SELECT SUM(n) FROM big").is_err());

    // BLOBs are still rejected by numeric aggregates.
    db.execute_sql("CREATE TABLE blobt (b BLOB); INSERT INTO blobt VALUES (X'01')")
        .unwrap();
    assert!(db.execute_sql("SELECT SUM(b) FROM blobt").is_err());
    assert!(db.execute_sql("SELECT AVG(b) FROM blobt").is_err());
}
