#![cfg(unix)]

use rusql::{DatabaseOptions, MemoryDatabase, QueryLimits, QueryResult, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rusql-planner-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn last_select(results: Vec<QueryResult>) -> (Vec<String>, Vec<Vec<Value>>) {
    match results.into_iter().last() {
        Some(QueryResult::Select { columns, rows }) => (columns, rows),
        other => panic!("expected select, got {other:?}"),
    }
}

fn details(results: Vec<QueryResult>) -> Vec<String> {
    let (columns, rows) = last_select(results);
    assert_eq!(columns, ["id", "parent", "notused", "detail"]);
    rows.into_iter()
        .map(|row| match row.into_iter().nth(3) {
            Some(Value::Text(text)) => match text.find(" (estimated rows=") {
                Some(position) => text[..position].to_string(),
                None => text,
            },
            other => panic!("expected plan detail, got {other:?}"),
        })
        .collect()
}

macro_rules! engine_helpers {
    ($module:ident, $db:ty) => {
        mod $module {
            use super::*;
            pub fn rows(db: &mut $db, sql: &str) -> Vec<Vec<Value>> {
                last_select(db.execute_sql(sql).unwrap()).1
            }
            pub fn plan(db: &mut $db, sql: &str) -> Vec<String> {
                details(
                    db.execute_sql(&format!("EXPLAIN QUERY PLAN {sql}"))
                        .unwrap(),
                )
            }
        }
    };
}

engine_helpers!(legacy, MemoryDatabase);
engine_helpers!(resident, rusql::v2::MemoryDatabase);
engine_helpers!(disk, rusql::v2::disk::Database);

const SETUP: &str = "
CREATE TABLE t(id INT, k INT, tag TEXT, r REAL);
CREATE INDEX ix_k ON t(k);
CREATE INDEX ix_tag ON t(tag);
CREATE INDEX ix_id ON t(id);
CREATE TABLE empty(id INT, k INT);
CREATE INDEX ix_empty_k ON empty(k);
INSERT INTO t VALUES
  (1, 1, 'a', 1.0), (2, 1, 'a', 2.0), (3, NULL, NULL, NULL),
  (4, 2, 'b', 1.0), (5, NULL, 'x', 2.0), (6, 2, 'b', 3.0),
  (7, 3, NULL, 4.0), (8, 1, 'x', 5.0);
";

fn setup_legacy(db: &mut MemoryDatabase) {
    db.execute_sql(SETUP).unwrap();
}
fn setup_resident(db: &mut rusql::v2::MemoryDatabase) {
    db.execute_sql(SETUP).unwrap();
}
fn setup_disk(db: &mut rusql::v2::disk::Database) {
    db.execute_sql(SETUP).unwrap();
}

#[test]
fn or_and_in_index_unions_match_reference_with_nulls_and_duplicates() {
    let temp = Temp::new();
    let mut legacy = MemoryDatabase::new();
    let mut resident = rusql::v2::MemoryDatabase::new();
    let mut disk = rusql::v2::disk::Database::open(temp.path("or-in.db")).unwrap();
    setup_legacy(&mut legacy);
    setup_resident(&mut resident);
    setup_disk(&mut disk);
    let queries = [
        "SELECT id FROM t WHERE k = 1 OR k = 2 ORDER BY id",
        "SELECT id FROM t WHERE k = 1 OR tag = 'x' ORDER BY id",
        "SELECT id FROM t WHERE k = NULL OR k = 1 ORDER BY id",
        "SELECT id FROM t WHERE k = 1 OR r = 2.0 ORDER BY id",
        "SELECT id FROM t WHERE id IN (1, 3, 5, 99) ORDER BY id",
        "SELECT id FROM t WHERE k IN (1, 2, NULL) ORDER BY id",
        "SELECT id FROM t WHERE id IN (2, 2.0, 1) ORDER BY id",
        "SELECT id FROM t WHERE tag IN ('a', 'x') ORDER BY id",
        "SELECT id FROM t WHERE k IN (1, 2) AND tag = 'a' ORDER BY id",
        "SELECT id FROM t WHERE k NOT IN (1, 2) ORDER BY id",
        "SELECT id FROM t WHERE id IN (1, 2, 3, 4, 5, 6, 7, 8, 9, 10) ORDER BY id",
        "SELECT id FROM empty WHERE k IN (1, 2) ORDER BY id",
        "SELECT id FROM empty WHERE k = 1 OR k = 2 ORDER BY id",
    ];
    for query in queries {
        let expected = legacy::rows(&mut legacy, query);
        assert_eq!(expected, resident::rows(&mut resident, query), "{query}");
        assert_eq!(expected, disk::rows(&mut disk, query), "{query}");
    }
    let i = |value: i64| vec![Value::Integer(value)];
    assert_eq!(
        legacy::rows(&mut legacy, queries[0]),
        vec![i(1), i(2), i(4), i(6), i(8)]
    );
    assert_eq!(
        legacy::rows(&mut legacy, queries[1]),
        vec![i(1), i(2), i(5), i(8)]
    );
    assert_eq!(
        legacy::rows(&mut legacy, queries[2]),
        vec![i(1), i(2), i(8)]
    );
    assert_eq!(
        legacy::rows(&mut legacy, queries[5]),
        vec![i(1), i(2), i(4), i(6), i(8)]
    );
    assert_eq!(legacy::rows(&mut legacy, queries[6]), vec![i(1), i(2)]);
    assert_eq!(
        legacy::rows(&mut legacy, queries[10]),
        vec![i(1), i(2), i(3), i(4), i(5), i(6), i(7), i(8)]
    );
    assert_eq!(
        legacy::rows(&mut legacy, queries[11]),
        Vec::<Vec<Value>>::new()
    );
    assert_eq!(
        legacy::rows(&mut legacy, queries[12]),
        Vec::<Vec<Value>>::new()
    );

    let or_query = "SELECT id FROM t WHERE k = 1 OR k = 2";
    for plan in [
        legacy::plan(&mut legacy, or_query),
        resident::plan(&mut resident, or_query),
        disk::plan(&mut disk, or_query),
    ] {
        assert_eq!(plan.len(), 1);
        assert!(plan[0].contains(" OR "), "{plan:?}");
        assert!(plan[0].contains("SEARCH t USING INDEX"), "{plan:?}");
    }
    let in_query = "SELECT id FROM t WHERE k IN (1, 2)";
    for plan in [
        legacy::plan(&mut legacy, in_query),
        resident::plan(&mut resident, in_query),
        disk::plan(&mut disk, in_query),
    ] {
        assert!(plan[0].contains(" OR "), "{plan:?}");
    }
    let range_query = "SELECT id FROM t WHERE id IN (1, 2, 3, 4, 5, 6, 7, 8, 9, 10)";
    for plan in [
        legacy::plan(&mut legacy, range_query),
        resident::plan(&mut resident, range_query),
        disk::plan(&mut disk, range_query),
    ] {
        assert!(
            plan[0].contains("id>=?") && plan[0].contains("id<=?"),
            "{plan:?}"
        );
    }
    let scan_query = "SELECT id FROM t WHERE k = 1 OR r = 2.0";
    for plan in [
        legacy::plan(&mut legacy, scan_query),
        resident::plan(&mut resident, scan_query),
        disk::plan(&mut disk, scan_query),
    ] {
        assert_eq!(plan, ["SCAN t"]);
    }
}

#[test]
fn covering_and_index_only_scans_match_reference() {
    let temp = Temp::new();
    let setup = "
CREATE TABLE c(a INT, b INT, d TEXT);
CREATE INDEX ix_ab ON c(a, b);
CREATE TABLE c0(a INT, b INT);
CREATE INDEX ix_c0 ON c0(a, b);
INSERT INTO c VALUES (1, 2, 'z'), (1, NULL, 'y'), (2, 2, 'x'),
                     (2, 2, 'w'), (NULL, 1, 'n');
CREATE TABLE s(a INT, v TEXT);
CREATE INDEX ix_av ON s(a, v);
INSERT INTO s VALUES (1, 'this is a long string value over thirty-two bytes long');
INSERT INTO s VALUES (1, 'short'), (2, 'another value');
";
    let mut legacy = MemoryDatabase::new();
    let mut resident = rusql::v2::MemoryDatabase::new();
    let mut disk = rusql::v2::disk::Database::open(temp.path("covering.db")).unwrap();
    legacy.execute_sql(setup).unwrap();
    resident.execute_sql(setup).unwrap();
    disk.execute_sql(setup).unwrap();
    let queries = [
        "SELECT a, b FROM c WHERE a = 1 ORDER BY b",
        "SELECT a, b FROM c WHERE a = 1 AND b > 0 ORDER BY b",
        "SELECT COUNT(*) FROM c WHERE a = 1",
        "SELECT d FROM c WHERE a = 1 ORDER BY d",
        "SELECT * FROM c WHERE a = 1 ORDER BY b, d",
        "SELECT a, b FROM c WHERE a = 1 AND d = 'z' ORDER BY b",
        "SELECT a, v FROM s WHERE a = 1 ORDER BY v",
        "SELECT a, b FROM c0 WHERE a = 1 ORDER BY b",
    ];
    for query in queries {
        let expected = legacy::rows(&mut legacy, query);
        assert_eq!(expected, resident::rows(&mut resident, query), "{query}");
        assert_eq!(expected, disk::rows(&mut disk, query), "{query}");
    }
    assert_eq!(
        disk::plan(&mut disk, "SELECT a, b FROM c WHERE a = 1"),
        ["SEARCH c USING COVERING INDEX ix_ab (a=?)"]
    );
    assert_eq!(
        disk::plan(&mut disk, "SELECT a, b FROM c WHERE a = 1 AND b > 0"),
        ["SEARCH c USING COVERING INDEX ix_ab (a=? AND b>?)"]
    );
    assert_eq!(
        disk::plan(&mut disk, "SELECT COUNT(*) FROM c WHERE a = 1"),
        ["SEARCH c USING COVERING INDEX ix_ab (a=?)"]
    );
    assert_eq!(
        disk::plan(&mut disk, "SELECT d FROM c WHERE a = 1"),
        ["SEARCH c USING INDEX ix_ab (a=?)"]
    );
    assert_eq!(
        disk::plan(&mut disk, "SELECT * FROM c WHERE a = 1"),
        ["SEARCH c USING INDEX ix_ab (a=?)"]
    );
}

#[test]
fn join_ordering_and_column_layout_match_reference_and_measure_cost() {
    let temp = Temp::new();
    let mut legacy = MemoryDatabase::new();
    let mut resident = rusql::v2::MemoryDatabase::new();
    let schema = "
CREATE TABLE a(k INT, id INT);
CREATE TABLE b(k INT);
CREATE INDEX ix_b ON b(k);
CREATE TABLE c(k INT, n INT);
";
    let mut inserts = String::from(schema);
    let a_values: Vec<String> = (1..=100).map(|n| format!("({n}, {})", n * 10)).collect();
    inserts.push_str(&format!("INSERT INTO a VALUES {};", a_values.join(",")));
    inserts.push_str("INSERT INTO b VALUES(1);");
    let c_values: Vec<String> = (1..=50).map(|n| format!("({n}, {})", n + 1000)).collect();
    inserts.push_str(&format!("INSERT INTO c VALUES {};", c_values.join(",")));
    legacy.execute_atomic(&inserts).unwrap();
    resident.execute_atomic(&inserts).unwrap();
    let path = temp.path("join.db");
    {
        let mut disk = rusql::v2::disk::Database::open(&path).unwrap();
        disk.execute_atomic(&inserts).unwrap();
    }
    let queries = [
        "SELECT a.k FROM a JOIN c ON c.k = a.k JOIN b ON b.k = a.k ORDER BY a.k",
        "SELECT * FROM a JOIN c ON c.k = a.k JOIN b ON b.k = a.k ORDER BY a.k, c.k",
        "SELECT a.k FROM a LEFT JOIN c ON c.k = a.k LEFT JOIN b ON b.k = a.k ORDER BY a.k LIMIT 10",
        "SELECT a.k FROM a JOIN b ON b.k = a.k ORDER BY a.k",
    ];
    let expected_star_columns = ["k", "id", "k", "n", "k"];
    let mut disk = rusql::v2::disk::Database::open(&path).unwrap();
    for query in queries {
        let expected = legacy::rows(&mut legacy, query);
        assert_eq!(expected, resident::rows(&mut resident, query), "{query}");
        let (columns, rows) = last_select(disk.execute_sql(query).unwrap());
        if query.starts_with("SELECT *") {
            assert_eq!(columns, expected_star_columns);
        }
        assert_eq!(rows, expected, "{query}");
    }
    let measured_query = "SELECT a.k FROM a JOIN c ON c.k = a.k JOIN b ON b.k = a.k ORDER BY a.k";
    assert_eq!(
        legacy::rows(&mut legacy, measured_query),
        vec![vec![Value::Integer(1)]]
    );
    let limited = temp.path("limited.db");
    let options = DatabaseOptions {
        query_limits: QueryLimits {
            max_join_pairs: 200,
            ..Default::default()
        },
        ..Default::default()
    };
    {
        let mut disk = rusql::v2::disk::Database::open_with_options(&limited, options).unwrap();
        disk.execute_atomic(&inserts).unwrap();
        assert_eq!(
            disk::rows(&mut disk, measured_query),
            vec![vec![Value::Integer(1)]]
        );
    }
    let tight = temp.path("tight.db");
    let options = DatabaseOptions {
        query_limits: QueryLimits {
            max_join_pairs: 40,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut disk = rusql::v2::disk::Database::open_with_options(&tight, options).unwrap();
    disk.execute_atomic(&inserts).unwrap();
    let error = disk.execute_sql(measured_query).unwrap_err();
    assert!(error.to_string().contains("join pair limit"), "{error}");
    legacy.set_query_limits(QueryLimits {
        max_join_pairs: 40,
        ..Default::default()
    });
    let reference_error = legacy.execute_sql(measured_query).unwrap_err();
    assert!(
        reference_error.to_string().contains("join pair limit"),
        "{reference_error}"
    );
}

#[test]
fn selective_right_input_can_drive_an_inner_join_without_swapping_sql_columns() {
    let temp = Temp::new();
    let path = temp.path("driving.db");
    let mut options = rusql::Database::default_options();
    options.query_limits.max_join_pairs = 3;
    let mut db = rusql::Database::open_with_options(path, options).unwrap();
    db.execute_atomic("CREATE TABLE items(id INT PRIMARY KEY, owner INT); CREATE INDEX item_owner ON items(owner); CREATE TABLE owners(id INT PRIMARY KEY, team INT); CREATE INDEX owner_team ON owners(team)").unwrap();
    db.bulk_insert(
        "owners",
        &[],
        (0..100).map(|i| Ok(vec![Value::Integer(i), Value::Integer(i % 50)])),
    )
    .unwrap();
    db.bulk_insert(
        "items",
        &[],
        (0..100).map(|i| Ok(vec![Value::Integer(i + 100), Value::Integer(i)])),
    )
    .unwrap();
    db.execute_sql("ANALYZE").unwrap();
    let sql = "SELECT * FROM items i JOIN owners o ON o.id=i.owner WHERE o.team=2 ORDER BY i.id";
    let explain = disk::plan(&mut db, sql);
    assert!(explain[0].starts_with("SEARCH o "), "{explain:?}");
    assert!(explain[1].starts_with("SEARCH i "), "{explain:?}");
    let (names, rows) = last_select(db.execute_sql(sql).unwrap());
    assert_eq!(names, ["id", "owner", "id", "team"]);
    assert_eq!(
        rows,
        [[102, 2, 2, 2], [152, 52, 52, 2]].map(|r| r.map(Value::Integer).to_vec())
    );
    assert!(db
        .execute_sql("SELECT * FROM items i LEFT JOIN owners o ON o.id=i.owner WHERE o.team=2")
        .is_err());
    assert_eq!(
        disk::rows(
            &mut db,
            "SELECT COUNT(*) FROM items i JOIN owners o ON i.owner=o.id WHERE o.team=222"
        ),
        vec![vec![Value::Integer(0)]]
    );
}
