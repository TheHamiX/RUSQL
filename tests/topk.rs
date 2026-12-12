use rusql::{MemoryDatabase as Database, QueryResult, Value};

fn select(db: &mut Database, sql: &str) -> (Vec<String>, Vec<Vec<Value>>) {
    match db.execute_sql(sql).unwrap().pop().unwrap() {
        QueryResult::Select { columns, rows } => (columns, rows),
        other => panic!("expected SELECT, got {other:?}"),
    }
}

fn integers(values: &[i64]) -> Vec<Vec<Value>> {
    values.iter().map(|&n| vec![Value::Integer(n)]).collect()
}

fn fixture() -> Database {
    let mut db = Database::new();
    db.execute_atomic(
        "CREATE TABLE items (id INTEGER, key_a INTEGER, key_b INTEGER, label TEXT, bin BLOB)",
    )
    .unwrap();
    let mut sql = String::from("INSERT INTO items VALUES ");
    for encounter in 0..211 {
        let id = (encounter * 73 + 19) % 211;
        let key_a = if id % 7 == 0 {
            "NULL".into()
        } else {
            ((id % 9) as i64 - 4).to_string()
        };
        if encounter != 0 {
            sql.push(',');
        }
        sql.push_str(&format!(
            "({id}, {key_a}, {}, 'label{}', X'{:02x}')",
            id % 5,
            id % 6,
            id % 11
        ));
    }
    db.execute_atomic(&sql).unwrap();
    db
}

// The unlimited query deliberately keeps the stable full-sort path as an oracle.
// Compare metadata as well as every value in the requested page.
fn assert_pages_match_full_sort(db: &mut Database, sql: &str) {
    let (columns, full) = select(db, sql);
    for limit in [0, 1, 2, 7, 19, 300] {
        for offset in [0, 1, 4, 73, 210, 211, 999] {
            let limited_sql = format!("{sql} LIMIT {limit} OFFSET {offset}");
            let (actual_columns, actual) = select(db, &limited_sql);
            let expected: Vec<_> = full.iter().skip(offset).take(limit).cloned().collect();
            assert_eq!(actual_columns, columns, "{limited_sql}");
            assert_eq!(actual, expected, "{limited_sql}");
        }
    }
}

#[test]
fn limited_ordering_matches_full_sort_for_aliases_and_multiple_directions() {
    let mut db = fixture();
    for sql in [
        "SELECT id, key_a FROM items ORDER BY key_a ASC",
        "SELECT id, key_a FROM items ORDER BY key_a DESC",
        "SELECT id, key_a, key_b FROM items ORDER BY key_a ASC, key_b DESC",
        "SELECT id, key_a, key_b FROM items ORDER BY key_a DESC, key_b ASC",
        "SELECT id, key_a + key_b AS score, label FROM items ORDER BY score DESC, label ASC",
        "SELECT id AS key_a, key_a AS original_key FROM items ORDER BY key_a DESC",
        "SELECT id FROM items WHERE key_b > 1 ORDER BY key_a ASC, bin DESC",
    ] {
        assert_pages_match_full_sort(&mut db, sql);
    }
}

#[test]
fn equal_keys_keep_encounter_order_at_the_limit_boundary() {
    let mut db = Database::new();
    db.execute_atomic(
        "CREATE TABLE ties (id INTEGER, a INTEGER, b INTEGER);
         INSERT INTO ties VALUES (40,2,1),(10,1,2),(60,2,1),(20,1,1),(50,2,3),(30,1,2)",
    )
    .unwrap();
    for (order, expected) in [
        ("a ASC", vec![10, 20, 30, 40, 60, 50]),
        ("a DESC", vec![40, 60, 50, 10, 20, 30]),
        ("a ASC, b DESC", vec![10, 30, 20, 50, 40, 60]),
        ("a DESC, b ASC", vec![40, 60, 50, 20, 10, 30]),
    ] {
        let sql = format!("SELECT id FROM ties ORDER BY {order}");
        // These literal expectations also independently check the oracle.
        assert_eq!(select(&mut db, &sql).1, integers(&expected));
        for limit in 0..=7 {
            for offset in 0..=7 {
                let expected: Vec<_> = expected.iter().skip(offset).take(limit).copied().collect();
                assert_eq!(
                    select(&mut db, &format!("{sql} LIMIT {limit} OFFSET {offset}")).1,
                    integers(&expected),
                    "order={order}, limit={limit}, offset={offset}"
                );
            }
        }
    }
}

#[test]
fn null_mixed_numeric_and_blob_keys_have_hand_checked_order() {
    let mut db = Database::new();
    db.execute_atomic(
        "CREATE TABLE mixed (id INTEGER);
         INSERT INTO mixed VALUES (9),(3),(1),(10),(5),(2),(8),(4),(6),(7),(11)",
    )
    .unwrap();
    let projection = "SELECT id, CASE id WHEN 1 THEN NULL WHEN 2 THEN 1 \
        WHEN 3 THEN 1.0 WHEN 4 THEN -2.5 WHEN 5 THEN 2 WHEN 6 THEN X'' \
        WHEN 7 THEN X'00' WHEN 8 THEN X'0000' WHEN 9 THEN X'ff' \
        WHEN 10 THEN X'00' ELSE NULL END AS sort_key FROM mixed";
    for (direction, expected) in [
        ("ASC", vec![1, 11, 4, 3, 2, 5, 6, 10, 7, 8, 9]),
        ("DESC", vec![9, 8, 10, 7, 6, 5, 3, 2, 4, 1, 11]),
    ] {
        let sql = format!("{projection} ORDER BY sort_key {direction}");
        let ids: Vec<_> = select(&mut db, &sql)
            .1
            .into_iter()
            .map(|row| vec![row[0].clone()])
            .collect();
        assert_eq!(ids, integers(&expected));
        assert_pages_match_full_sort(&mut db, &sql);
    }
}

#[test]
fn mixed_numeric_keys_preserve_integer_precision_near_float_boundaries() {
    let mut db = Database::new();
    db.execute_atomic(
        "CREATE TABLE precise (id INTEGER);
         INSERT INTO precise VALUES (4),(2),(5),(1),(3)",
    )
    .unwrap();
    let sql = "SELECT id, CASE id WHEN 1 THEN 9007199254740992 \
        WHEN 2 THEN 9007199254740992.0 WHEN 3 THEN 9007199254740993 \
        WHEN 4 THEN 9223372036854775807 ELSE 9223372036854775808.0 \
        END AS sort_key FROM precise ORDER BY sort_key ASC";
    let ids: Vec<_> = select(&mut db, sql)
        .1
        .into_iter()
        .map(|row| vec![row[0].clone()])
        .collect();
    assert_eq!(ids, integers(&[2, 1, 3, 4, 5]));
    assert_pages_match_full_sort(&mut db, sql);
}

#[test]
fn distinct_happens_before_ordering_and_limiting() {
    let mut db = fixture();
    for sql in [
        "SELECT DISTINCT key_a AS bucket, key_b FROM items ORDER BY bucket DESC, key_b ASC",
        "SELECT DISTINCT key_a, key_b FROM items ORDER BY key_a ASC",
        "SELECT DISTINCT bin FROM items ORDER BY bin DESC",
    ] {
        assert_pages_match_full_sort(&mut db, sql);
    }
}

#[test]
fn grouped_and_having_results_match_full_sort() {
    let mut db = fixture();
    for sql in [
        "SELECT key_a AS bucket, SUM(key_b) AS total, COUNT(*) AS n FROM items \
         GROUP BY key_a HAVING COUNT(*) >= 4 ORDER BY total DESC, bucket ASC",
        "SELECT key_a, key_b, COUNT(*) AS n FROM items GROUP BY key_a, key_b \
         HAVING COUNT(*) > 1 ORDER BY n DESC",
        "SELECT key_b FROM items GROUP BY key_b HAVING SUM(key_a) IS NOT NULL \
         ORDER BY SUM(key_a) ASC, key_b DESC",
    ] {
        assert_pages_match_full_sort(&mut db, sql);
    }
}

#[test]
fn joined_results_match_full_sort_with_stable_ties_and_null_extensions() {
    let mut db = fixture();
    db.execute_atomic(
        "CREATE TABLE labels (key_b INTEGER, name TEXT);
         INSERT INTO labels VALUES (0,'zero-a'),(2,'two-a'),(0,'zero-b'),(1,'one'),(2,'two-b')",
    )
    .unwrap();
    for sql in [
        "SELECT i.id, l.name FROM items AS i INNER JOIN labels AS l ON i.key_b = l.key_b \
         ORDER BY i.key_a ASC, l.name DESC",
        "SELECT i.id, l.name FROM items AS i LEFT JOIN labels AS l ON i.key_b = l.key_b \
         ORDER BY l.name DESC, i.key_a ASC",
    ] {
        assert_pages_match_full_sort(&mut db, sql);
    }
}

#[test]
fn prepared_limit_and_offset_rebind_without_changing_other_parameter_slots() {
    let mut db = fixture();
    let full_sql = "SELECT id, key_a + ?1 AS shifted FROM items WHERE key_b >= ?2 \
        ORDER BY shifted DESC, key_b ASC";
    let limited = db
        .prepare(&format!("{full_sql} LIMIT ?3 OFFSET ?4"))
        .unwrap();
    for (shift, minimum) in [(3, 1), (-8, 3), (0, 0), (1, 9)] {
        let QueryResult::Select { columns, rows } = db
            .execute_params(full_sql, &[Value::Integer(shift), Value::Integer(minimum)])
            .unwrap()
        else {
            panic!("expected SELECT");
        };
        for (limit, offset) in [(0, 0), (1, 0), (7, 3), (99, 200), (2, 999)] {
            let actual = db
                .execute_prepared(
                    &limited,
                    &[
                        Value::Integer(shift),
                        Value::Integer(minimum),
                        Value::Integer(limit),
                        Value::Integer(offset),
                    ],
                )
                .unwrap();
            assert_eq!(
                actual,
                QueryResult::Select {
                    columns: columns.clone(),
                    rows: rows
                        .iter()
                        .skip(offset as usize)
                        .take(limit as usize)
                        .cloned()
                        .collect(),
                },
                "shift={shift}, minimum={minimum}, limit={limit}, offset={offset}"
            );
        }
    }
}

#[test]
fn zero_and_huge_pages_work_for_small_empty_and_no_from_sources() {
    let mut db = fixture();
    // Use the largest SQL integer representable by usize on this platform.
    let huge = usize::try_from(i64::MAX).unwrap_or(usize::MAX);
    for sql in [
        "SELECT id, key_a FROM items ORDER BY key_a ASC, id DESC",
        "SELECT id FROM items WHERE id < 0 ORDER BY key_a DESC",
        "SELECT 42 AS answer ORDER BY answer",
        "SELECT COUNT(*) AS n FROM items WHERE id < 0 ORDER BY n",
    ] {
        let (columns, rows) = select(&mut db, sql);
        for (limit, offset) in [(0, huge), (huge, 0), (huge, huge), (1, huge)] {
            let (actual_columns, actual) =
                select(&mut db, &format!("{sql} LIMIT {limit} OFFSET {offset}"));
            let expected: Vec<_> = rows.iter().skip(offset).take(limit).cloned().collect();
            assert_eq!(actual_columns, columns);
            assert_eq!(actual, expected, "{sql}, limit={limit}, offset={offset}");
        }
    }
}

#[test]
fn late_projection_and_order_errors_remain_visible_even_on_discarded_rows() {
    let mut db = Database::new();
    db.execute_atomic(
        "CREATE TABLE faults (id INTEGER, divisor INTEGER);
         INSERT INTO faults VALUES (1,2),(2,4),(3,5),(99,0)",
    )
    .unwrap();
    for sql in [
        "SELECT id, 100 / divisor AS quotient FROM faults ORDER BY id ASC",
        "SELECT id FROM faults ORDER BY id ASC, 100 / divisor DESC",
        "SELECT id, 100 / SUM(divisor) AS quotient FROM faults GROUP BY id ORDER BY id ASC",
        "SELECT id FROM faults GROUP BY id ORDER BY id ASC, 100 / SUM(divisor) DESC",
    ] {
        for suffix in [
            "",
            " LIMIT 0",
            " LIMIT 1",
            " LIMIT 2 OFFSET 1",
            " LIMIT 1 OFFSET 999",
        ] {
            let query = format!("{sql}{suffix}");
            let error = db.execute_sql(&query).unwrap_err();
            assert!(
                error.to_string().contains("division by zero"),
                "{query}: {error}"
            );
        }
    }
    assert_eq!(
        select(&mut db, "SELECT COUNT(*) FROM faults").1,
        integers(&[4])
    );
}

#[test]
fn limiting_does_not_hide_ordering_or_page_validation_errors() {
    let mut db = fixture();
    for sql in [
        "SELECT id FROM items ORDER BY missing LIMIT 0",
        "SELECT id FROM items ORDER BY 1 LIMIT 0",
        "SELECT id AS a, key_a AS a FROM items ORDER BY a LIMIT 0",
        "SELECT id FROM items ORDER BY key_a LIMIT -1",
        "SELECT id FROM items ORDER BY key_a LIMIT NULL",
        "SELECT id FROM items ORDER BY key_a LIMIT 1.5",
        "SELECT id FROM items ORDER BY key_a LIMIT 0 OFFSET -1",
        "SELECT id FROM items WHERE id < 0 ORDER BY missing LIMIT 0",
    ] {
        assert!(db.execute_sql(sql).is_err(), "{sql}");
    }
}
