#![cfg(unix)]

use rusql::catalog::Catalog;
use rusql::{MemoryDatabase, QueryResult, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rusql-analyze-{}-{}",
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
        other => panic!("expected select rows, got {other:?}"),
    }
}

fn without_covering(plan: Vec<String>) -> Vec<String> {
    plan.into_iter()
        .map(|detail| detail.replace("USING COVERING INDEX", "USING INDEX"))
        .collect()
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
            other => panic!("expected text plan detail, got {other:?}"),
        })
        .collect()
}

macro_rules! engine_helpers {
    ($module:ident, $db:ty) => {
        mod $module {
            use super::*;
            pub fn query_plan(db: &mut $db, sql: &str) -> Vec<String> {
                details(
                    db.execute_sql(&format!("EXPLAIN QUERY PLAN {sql}"))
                        .unwrap(),
                )
            }
            pub fn explain(db: &mut $db, sql: &str) -> Vec<Vec<Value>> {
                let (columns, rows) =
                    last_select(db.execute_sql(&format!("EXPLAIN {sql}")).unwrap());
                assert_eq!(
                    columns,
                    ["addr", "opcode", "p1", "p2", "p3", "p4", "p5", "comment"]
                );
                rows
            }
            pub fn rows(db: &mut $db, sql: &str) -> Vec<Vec<Value>> {
                match db.execute_sql(sql).unwrap().pop() {
                    Some(QueryResult::Select { rows, .. }) => rows,
                    Some(QueryResult::Command { .. }) | None => Vec::new(),
                }
            }
            pub fn tag(db: &mut $db, sql: &str) -> String {
                match db.execute_sql(sql).unwrap().pop() {
                    Some(QueryResult::Command { tag, .. }) => tag,
                    other => panic!("expected command result, got {other:?}"),
                }
            }
        }
    };
}

engine_helpers!(legacy, MemoryDatabase);
engine_helpers!(resident, rusql::v2::MemoryDatabase);
engine_helpers!(disk, rusql::v2::disk::Database);

macro_rules! engine_setup {
    ($name:ident, $db:ty) => {
        fn $name(db: &mut $db) {
            db.execute_sql(
                "CREATE TABLE t(a INT, b INT);
                 CREATE INDEX ix_a ON t(b);
                 CREATE INDEX ix_b ON t(a);
                 CREATE TABLE r(a INT, b INT);
                 CREATE INDEX ix_ab ON r(a, b);",
            )
            .unwrap();
            for n in 1..=20 {
                db.execute_sql(&format!("INSERT INTO t VALUES({n}, 1)"))
                    .unwrap();
                db.execute_sql(&format!("INSERT INTO r VALUES({n}, {n})"))
                    .unwrap();
            }
        }
    };
}

engine_setup!(setup_legacy, MemoryDatabase);
engine_setup!(setup_resident, rusql::v2::MemoryDatabase);
engine_setup!(setup_disk, rusql::v2::disk::Database);

#[test]
fn explain_plans_cover_searches_ranges_scans_and_dml_without_executing() {
    let mut db = MemoryDatabase::new();
    db.execute_sql(
        "CREATE TABLE t(a INT, b INT, c TEXT);
         CREATE INDEX ix_a ON t(a);
         CREATE INDEX ix_ab ON t(a, b);",
    )
    .unwrap();
    assert_eq!(legacy::query_plan(&mut db, "SELECT * FROM t"), ["SCAN t"]);
    assert_eq!(
        legacy::query_plan(&mut db, "SELECT 1"),
        ["SCAN CONSTANT ROW"]
    );
    assert_eq!(
        legacy::query_plan(&mut db, "SELECT * FROM t WHERE a = 1"),
        ["SEARCH t USING INDEX ix_a (a=?)"]
    );
    assert_eq!(
        legacy::query_plan(&mut db, "SELECT * FROM t WHERE a = 1 AND b = 2"),
        ["SEARCH t USING INDEX ix_ab (a=? AND b=?)"]
    );
    assert_eq!(
        legacy::query_plan(
            &mut db,
            "SELECT * FROM t WHERE a = 1 AND b > 2 AND b <= 9 AND c = 'x'"
        ),
        ["SEARCH t USING INDEX ix_ab (a=? AND b>? AND b<=?)"]
    );
    assert_eq!(
        legacy::query_plan(&mut db, "SELECT * FROM t WHERE c = 'x'"),
        ["SCAN t"]
    );
    assert_eq!(
        legacy::query_plan(&mut db, "UPDATE t SET c = 'x' WHERE a = 1"),
        ["SEARCH t USING INDEX ix_a (a=?)"]
    );
    assert_eq!(
        legacy::query_plan(&mut db, "DELETE FROM t WHERE a = 1 AND b > 2"),
        ["SEARCH t USING INDEX ix_ab (a=? AND b>?)"]
    );
    assert_eq!(
        legacy::query_plan(&mut db, "INSERT INTO t VALUES(1, 2, 'x')"),
        ["INSERT INTO t"]
    );
    assert_eq!(legacy::query_plan(&mut db, "ANALYZE t"), ["ANALYZE t"]);

    let rows = legacy::explain(&mut db, "INSERT INTO t VALUES(1, 2, 'x')");
    assert_eq!(rows[0][1], Value::Text("Init".into()));
    assert!(rows.iter().any(|row| row[1] == Value::Text("Result".into())
        && row[7] == Value::Text("INSERT INTO t".into())));
    assert_eq!(rows.last().unwrap()[1], Value::Text("Halt".into()));
    assert_eq!(
        legacy::rows(&mut db, "SELECT COUNT(*) FROM t"),
        vec![vec![Value::Integer(0)]]
    );

    let rows = legacy::explain(&mut db, "SELECT * FROM t WHERE a = 1");
    assert_eq!(rows[0][1], Value::Text("Init".into()));
    assert!(rows.iter().any(|row| {
        row[1] == Value::Text("SeekGE".into())
            && row[5] == Value::Text("t".into())
            && row[7] == Value::Text("SEARCH t USING INDEX ix_a (a=?)".into())
    }));
    let rows = legacy::explain(&mut db, "SELECT * FROM t");
    assert!(rows.iter().any(
        |row| row[1] == Value::Text("Rewind".into()) && row[7] == Value::Text("SCAN t".into())
    ));
    assert_eq!(rows.last().unwrap()[1], Value::Text("Halt".into()));

    assert!(rusql::parser::parse_statements("EXPLAIN EXPLAIN SELECT 1").is_err());
    assert!(rusql::parser::parse_statements("EXPLAIN QUERY SELECT 1").is_err());
    assert!(rusql::parser::parse_statements("EXPLAIN").is_err());
    assert!(rusql::parser::parse_statements("ANALYZE t extra").is_err());
    assert!(db
        .execute_sql("EXPLAIN QUERY PLAN SELECT * FROM missing")
        .unwrap_err()
        .to_string()
        .contains("no such table: missing"));
    assert!(db
        .execute_sql("EXPLAIN SELECT * FROM t WHERE missing = 1")
        .is_err());
}

#[test]
fn analyze_controls_planner_choice_and_invalidation_in_memory() {
    let mut db = MemoryDatabase::new();
    setup_legacy(&mut db);
    let query = "SELECT * FROM t WHERE a = 1 AND b = 1";
    assert_eq!(
        legacy::query_plan(&mut db, query),
        ["SEARCH t USING INDEX ix_a (b=?)"]
    );
    assert_eq!(legacy::tag(&mut db, "ANALYZE t"), "ANALYZE");
    assert_eq!(
        legacy::query_plan(&mut db, query),
        ["SEARCH t USING INDEX ix_b (a=?)"]
    );
    assert_eq!(legacy::tag(&mut db, "ANALYZE"), "ANALYZE");
    assert_eq!(
        legacy::query_plan(&mut db, query),
        ["SEARCH t USING INDEX ix_b (a=?)"]
    );

    legacy::rows(&mut db, "INSERT INTO t VALUES(21, 1)");
    assert_eq!(
        legacy::query_plan(&mut db, query),
        ["SEARCH t USING INDEX ix_a (b=?)"]
    );
    legacy::tag(&mut db, "ANALYZE t");
    assert_eq!(
        legacy::query_plan(&mut db, query),
        ["SEARCH t USING INDEX ix_b (a=?)"]
    );
    legacy::rows(&mut db, "UPDATE t SET b = 2 WHERE a = 1");
    assert_eq!(
        legacy::query_plan(&mut db, query),
        ["SEARCH t USING INDEX ix_a (b=?)"]
    );
    legacy::tag(&mut db, "ANALYZE t");
    legacy::rows(&mut db, "DELETE FROM t WHERE a = 21");
    assert_eq!(
        legacy::query_plan(&mut db, query),
        ["SEARCH t USING INDEX ix_a (b=?)"]
    );

    legacy::tag(&mut db, "ANALYZE t");
    assert_eq!(
        legacy::query_plan(&mut db, query),
        ["SEARCH t USING INDEX ix_b (a=?)"]
    );
    legacy::rows(&mut db, "CREATE INDEX ix_c ON t(b)");
    assert_eq!(
        legacy::query_plan(&mut db, query),
        ["SEARCH t USING INDEX ix_a (b=?)"]
    );
    legacy::tag(&mut db, "ANALYZE t");
    assert_eq!(
        legacy::query_plan(&mut db, query),
        ["SEARCH t USING INDEX ix_b (a=?)"]
    );

    db.execute_sql("BEGIN").unwrap();
    legacy::rows(&mut db, "INSERT INTO t VALUES(22, 1)");
    assert_eq!(
        legacy::query_plan(&mut db, query),
        ["SEARCH t USING INDEX ix_a (b=?)"]
    );
    db.execute_sql("ROLLBACK").unwrap();
    assert_eq!(
        legacy::query_plan(&mut db, query),
        ["SEARCH t USING INDEX ix_b (a=?)"]
    );

    db.execute_sql("BEGIN; SAVEPOINT s").unwrap();
    legacy::rows(&mut db, "DELETE FROM t");
    legacy::tag(&mut db, "ANALYZE t");
    assert_eq!(legacy::query_plan(&mut db, query), ["SCAN t"]);
    db.execute_sql("ROLLBACK TO s").unwrap();
    assert_eq!(
        legacy::query_plan(&mut db, query),
        ["SEARCH t USING INDEX ix_b (a=?)"]
    );
    db.execute_sql("RELEASE s").unwrap();
    db.execute_sql("COMMIT").unwrap();
    assert_eq!(
        legacy::query_plan(&mut db, query),
        ["SEARCH t USING INDEX ix_b (a=?)"]
    );

    db.execute_sql("CREATE VIEW v AS SELECT 1 AS x").unwrap();
    assert!(db
        .execute_sql("ANALYZE missing")
        .unwrap_err()
        .to_string()
        .contains("no such table: missing"));
    assert!(db.execute_sql("ANALYZE v").is_err());
    db.execute_sql("CREATE TEMP TABLE tmp(x INT)").unwrap();
    assert!(db
        .execute_sql("ANALYZE tmp")
        .unwrap_err()
        .to_string()
        .contains("temporary"));
    assert!(db.execute_sql("ANALYZE temp.tmp").is_err());
    assert!(db.execute_sql("ANALYZE main.t").is_ok());
}

#[test]
fn fresh_row_counts_drive_scan_and_probe_costs() {
    let mut db = MemoryDatabase::new();
    db.execute_sql("CREATE TABLE one(x INT); CREATE INDEX ix ON one(x); INSERT INTO one VALUES(1)")
        .unwrap();
    assert_eq!(
        legacy::query_plan(&mut db, "SELECT * FROM one WHERE x = 1"),
        ["SEARCH one USING INDEX ix (x=?)"]
    );
    legacy::tag(&mut db, "ANALYZE one");
    assert_eq!(
        legacy::query_plan(&mut db, "SELECT * FROM one WHERE x = 1"),
        ["SCAN one"]
    );
    legacy::rows(&mut db, "INSERT INTO one VALUES(2)");
    assert_eq!(
        legacy::query_plan(&mut db, "SELECT * FROM one WHERE x = 1"),
        ["SEARCH one USING INDEX ix (x=?)"]
    );
    legacy::rows(&mut db, "DELETE FROM one");
    legacy::tag(&mut db, "ANALYZE one");
    assert_eq!(
        legacy::query_plan(&mut db, "SELECT * FROM one WHERE x = 1"),
        ["SCAN one"]
    );
}

#[test]
fn plans_match_across_engines_before_and_after_analyze() {
    let temp = Temp::new();
    let mut legacy = MemoryDatabase::new();
    let mut resident = rusql::v2::MemoryDatabase::new();
    let mut disk = rusql::v2::disk::Database::open(temp.path("plan.db")).unwrap();
    setup_legacy(&mut legacy);
    setup_resident(&mut resident);
    setup_disk(&mut disk);
    let queries = [
        "SELECT * FROM t WHERE a = 1 AND b = 1",
        "SELECT * FROM t WHERE b = 1",
        "SELECT * FROM r WHERE a = 1 AND b > 5",
        "SELECT * FROM r WHERE a = 1 AND b BETWEEN 3 AND 9",
        "SELECT * FROM t",
    ];
    for query in queries {
        let expected = legacy::query_plan(&mut legacy, query);
        assert_eq!(
            expected,
            resident::query_plan(&mut resident, query),
            "{query}"
        );
        assert_eq!(
            expected,
            without_covering(disk::query_plan(&mut disk, query)),
            "{query}"
        );
    }
    assert_eq!(
        legacy::query_plan(&mut legacy, "SELECT * FROM t WHERE a = 1 AND b = 1"),
        ["SEARCH t USING INDEX ix_a (b=?)"]
    );
    assert_eq!(
        legacy::query_plan(&mut legacy, "SELECT * FROM t WHERE b = 1"),
        ["SEARCH t USING INDEX ix_a (b=?)"]
    );
    assert_eq!(
        legacy::query_plan(&mut legacy, "SELECT * FROM r WHERE a = 1 AND b > 5"),
        ["SEARCH r USING INDEX ix_ab (a=? AND b>?)"]
    );

    let explain_query = "SELECT * FROM t WHERE a = 1 AND b = 1";
    legacy::tag(&mut legacy, "ANALYZE");
    resident::tag(&mut resident, "ANALYZE");
    disk::tag(&mut disk, "ANALYZE");
    assert_eq!(
        legacy::explain(&mut legacy, explain_query),
        resident::explain(&mut resident, explain_query)
    );
    assert_eq!(
        legacy::explain(&mut legacy, explain_query),
        disk::explain(&mut disk, explain_query)
    );
    for query in queries {
        let expected = legacy::query_plan(&mut legacy, query);
        assert_eq!(
            expected,
            resident::query_plan(&mut resident, query),
            "{query}"
        );
        assert_eq!(
            expected,
            without_covering(disk::query_plan(&mut disk, query)),
            "{query}"
        );
    }
    assert_eq!(
        legacy::query_plan(&mut legacy, "SELECT * FROM t WHERE a = 1 AND b = 1"),
        ["SEARCH t USING INDEX ix_b (a=?)"]
    );
    assert_eq!(
        legacy::query_plan(&mut legacy, "SELECT * FROM t WHERE b = 1"),
        ["SCAN t"]
    );
    assert_eq!(
        legacy::query_plan(
            &mut legacy,
            "SELECT * FROM r WHERE a = 1 AND b BETWEEN 3 AND 9"
        ),
        ["SEARCH r USING INDEX ix_ab (a=? AND b>=? AND b<=?)"]
    );
}

#[test]
fn statistics_persist_across_legacy_v2_and_disk_files() {
    let temp = Temp::new();
    let query = "SELECT * FROM t WHERE a = 1 AND b = 1";
    let path = temp.path("legacy.db");
    {
        let mut db = MemoryDatabase::open(&path).unwrap();
        setup_legacy(&mut db);
        assert_eq!(legacy::tag(&mut db, "ANALYZE t"), "ANALYZE");
        assert_eq!(
            legacy::query_plan(&mut db, query),
            ["SEARCH t USING INDEX ix_b (a=?)"]
        );
    }
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(raw.contains("FORMAT\t3"), "{raw}");
    assert!(raw.contains("STATS\t"), "{raw}");
    let catalog = Catalog::load_from(&path).unwrap();
    let stored = catalog.to_storage_string();
    assert!(stored.contains("STATS\t"), "{stored}");
    let decoded = Catalog::from_storage_string(&stored).unwrap();
    assert_eq!(decoded.to_storage_string(), stored);
    {
        let mut db = MemoryDatabase::open(&path).unwrap();
        assert_eq!(
            legacy::query_plan(&mut db, query),
            ["SEARCH t USING INDEX ix_b (a=?)"]
        );
        legacy::rows(&mut db, "INSERT INTO t VALUES(21, 1)");
        assert_eq!(
            legacy::query_plan(&mut db, query),
            ["SEARCH t USING INDEX ix_a (b=?)"]
        );
    }

    let path = temp.path("v2.db");
    {
        let mut db = rusql::v2::MemoryDatabase::open(&path).unwrap();
        setup_resident(&mut db);
        assert_eq!(resident::tag(&mut db, "ANALYZE t"), "ANALYZE");
        assert_eq!(
            resident::query_plan(&mut db, query),
            ["SEARCH t USING INDEX ix_b (a=?)"]
        );
    }
    {
        let mut db = rusql::v2::MemoryDatabase::open(&path).unwrap();
        assert_eq!(
            resident::query_plan(&mut db, query),
            ["SEARCH t USING INDEX ix_b (a=?)"]
        );
        resident::rows(&mut db, "INSERT INTO t VALUES(21, 1)");
        assert_eq!(
            resident::query_plan(&mut db, query),
            ["SEARCH t USING INDEX ix_a (b=?)"]
        );
        resident::tag(&mut db, "ANALYZE t");
        db.execute_sql("BEGIN").unwrap();
        db.execute_sql("DELETE FROM t").unwrap();
        assert_eq!(
            resident::query_plan(&mut db, query),
            ["SEARCH t USING INDEX ix_a (b=?)"]
        );
        db.execute_sql("ROLLBACK").unwrap();
        assert_eq!(
            resident::query_plan(&mut db, query),
            ["SEARCH t USING INDEX ix_b (a=?)"]
        );
        let snapshot = db.snapshot().unwrap();
        assert_eq!(
            details(
                snapshot
                    .execute_sql(&format!("EXPLAIN QUERY PLAN {query}"))
                    .unwrap()
            ),
            ["SEARCH t USING INDEX ix_b (a=?)"]
        );
        assert!(snapshot.execute_sql("ANALYZE t").is_err());
    }

    let path = temp.path("disk.db");
    {
        let mut db = rusql::v2::disk::Database::open(&path).unwrap();
        setup_disk(&mut db);
        assert_eq!(disk::tag(&mut db, "ANALYZE t"), "ANALYZE");
        assert_eq!(
            disk::query_plan(&mut db, query),
            ["SEARCH t USING INDEX ix_b (a=?)"]
        );
        db.checkpoint().unwrap();
    }
    {
        let mut db = rusql::v2::disk::Database::open(&path).unwrap();
        assert_eq!(
            disk::query_plan(&mut db, query),
            ["SEARCH t USING INDEX ix_b (a=?)"]
        );
        disk::rows(&mut db, "INSERT INTO t VALUES(21, 1)");
        assert_eq!(
            disk::query_plan(&mut db, query),
            ["SEARCH t USING INDEX ix_a (b=?)"]
        );
        disk::tag(&mut db, "ANALYZE t");
        db.execute_sql("BEGIN").unwrap();
        disk::rows(&mut db, "DELETE FROM t");
        assert_eq!(
            disk::query_plan(&mut db, query),
            ["SEARCH t USING INDEX ix_a (b=?)"]
        );
        db.execute_sql("ROLLBACK").unwrap();
        assert_eq!(
            disk::query_plan(&mut db, query),
            ["SEARCH t USING INDEX ix_b (a=?)"]
        );
        disk::rows(&mut db, "ALTER TABLE t ADD COLUMN c INT");
        assert_eq!(
            disk::query_plan(&mut db, query),
            ["SEARCH t USING INDEX ix_a (b=?)"]
        );
        disk::tag(&mut db, "ANALYZE t");
        let snapshot = db.snapshot().unwrap();
        assert_eq!(
            details(
                snapshot
                    .execute_sql(&format!("EXPLAIN QUERY PLAN {query}"))
                    .unwrap()
            ),
            ["SEARCH t USING INDEX ix_b (a=?)"]
        );
        assert!(snapshot.execute_sql("ANALYZE t").is_err());
    }
}
