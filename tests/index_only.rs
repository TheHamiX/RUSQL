#![cfg(unix)]

use rusql::catalog::Catalog;
use rusql::v2::disk::Database;
use rusql::v2::disk_query::{self, DiskRead, IndexBatches, IndexScan, RowScan};
use rusql::v2::spill::Config;
use rusql::v2::Snapshot;
use rusql::{QueryLimits, QueryResult, Result, Row, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rusql-index-only-{}-{}",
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

fn config() -> Config {
    Config {
        run_bytes: 4096,
        max_row_bytes: 1024 * 1024,
        merge_fan_in: 3,
    }
}

fn rows(db: &mut Database, sql: &str) -> Vec<Row> {
    match db.execute_sql(sql).unwrap().pop() {
        Some(QueryResult::Select { rows, .. }) => rows,
        other => panic!("expected select rows, got {other:?}"),
    }
}

fn plan(db: &mut Database, sql: &str) -> Vec<String> {
    match db
        .execute_sql(&format!("EXPLAIN QUERY PLAN {sql}"))
        .unwrap()
        .pop()
    {
        Some(QueryResult::Select { rows, .. }) => rows
            .into_iter()
            .map(|row| match row.into_iter().nth(3) {
                Some(Value::Text(text)) => text
                    .split(" (estimated rows=")
                    .next()
                    .unwrap_or(&text)
                    .to_string(),
                other => panic!("expected plan detail text, got {other:?}"),
            })
            .collect(),
        other => panic!("expected query plan rows, got {other:?}"),
    }
}

fn integer_row(id: i64, grp: Option<i64>, score: Option<i64>, tag: Option<&str>, flag: i64) -> Row {
    vec![
        Value::Integer(id),
        grp.map_or(Value::Null, Value::Integer),
        score.map_or(Value::Null, Value::Integer),
        tag.map_or(Value::Null, |text| Value::Text(text.into())),
        Value::Integer(flag),
    ]
}

#[test]
fn covering_aggregates_and_projections_match_table_scans() {
    let temp = Temp::new();
    let mut db = Database::open(temp.path("db")).unwrap();
    db.execute_atomic(
        "CREATE TABLE scan_rows(id INT, grp INT, score INT, tag TEXT, flag INT);
         CREATE TABLE idx_rows(id INT, grp INT, score INT, tag TEXT, flag INT);
         CREATE INDEX ix_gs ON idx_rows(grp, score);
         CREATE INDEX ix_gt ON idx_rows(grp, tag);
         CREATE INDEX ix_part ON idx_rows(grp, score) WHERE flag > 0;
         CREATE TABLE idx_rev(id INT, grp INT, score INT, tag TEXT, flag INT);
         CREATE INDEX ix_rev ON idx_rev(score, grp);
         CREATE INDEX ix_rev_part ON idx_rev(score, grp) WHERE flag > 0;
         CREATE TABLE scan_empty(id INT, grp INT, score INT, tag TEXT, flag INT);
         CREATE TABLE idx_empty(id INT, grp INT, score INT, tag TEXT, flag INT);
         CREATE INDEX ix_empty_gs ON idx_empty(grp, score);
         CREATE INDEX ix_empty_part ON idx_empty(grp, score) WHERE flag > 0;",
    )
    .unwrap();
    let data = vec![
        integer_row(1, Some(1), Some(10), Some("a"), 1),
        integer_row(2, Some(1), Some(20), Some("b"), 0),
        integer_row(3, Some(1), None, None, 1),
        integer_row(4, Some(2), Some(-5), Some("a"), -1),
        integer_row(5, Some(2), Some(-5), Some("c"), 0),
        integer_row(6, None, Some(7), Some("z"), 2),
        integer_row(7, Some(3), Some(30), None, 1),
        integer_row(8, Some(3), Some(4), Some("d"), 1),
        integer_row(9, Some(2), Some(0), Some(""), 0),
    ];
    for table in ["scan_rows", "idx_rows", "idx_rev"] {
        db.bulk_insert(table, &[], data.iter().cloned().map(Ok))
            .unwrap();
    }
    let queries = [
        "SELECT count(*) FROM {}",
        "SELECT count(score) FROM {}",
        "SELECT min(score) FROM {}",
        "SELECT max(score) FROM {}",
        "SELECT sum(score) FROM {}",
        "SELECT grp, count(*), count(score), min(score), max(score), sum(score) FROM {} GROUP BY grp ORDER BY grp",
        "SELECT count(*), count(score), min(score), max(score), sum(score) FROM {} WHERE grp = 1",
        "SELECT count(*), min(score), max(score), sum(score) FROM {} WHERE grp = 999",
        "SELECT grp, min(score), max(score), sum(score) FROM {} WHERE score >= 0 GROUP BY grp ORDER BY grp",
        "SELECT grp, tag FROM {} WHERE grp = 1 ORDER BY tag",
        "SELECT grp, tag, count(*) FROM {} WHERE grp IS NULL GROUP BY grp, tag ORDER BY tag",
        "SELECT min(tag), max(tag) FROM {}",
        "SELECT grp, score FROM {} WHERE grp = 2 AND score < 0 ORDER BY score",
        "SELECT count(*), min(score), max(score), sum(score) FROM {} WHERE flag > 0",
        "SELECT grp, score FROM {} WHERE flag > 0 AND grp = 1 ORDER BY score",
        "SELECT count(*), min(score) FROM {} WHERE flag > 0 AND score > 0",
        "SELECT grp, count(*), min(score), max(score) FROM {} WHERE tag IS NOT NULL GROUP BY grp ORDER BY grp",
        "SELECT count(*) FROM {} WHERE grp IS NULL",
    ];
    for (scan, indexed) in [
        ("scan_rows", "idx_rows"),
        ("scan_rows", "idx_rev"),
        ("scan_empty", "idx_empty"),
    ] {
        for template in queries {
            let scan_sql = template.replace("{}", scan);
            let indexed_sql = template.replace("{}", indexed);
            assert_eq!(
                rows(&mut db, &scan_sql),
                rows(&mut db, &indexed_sql),
                "{template}"
            );
        }
    }
    assert_eq!(
        plan(
            &mut db,
            "SELECT count(*), min(score), max(score) FROM idx_rows WHERE grp = 1"
        ),
        ["SEARCH idx_rows USING COVERING INDEX ix_gs (grp=?)"]
    );
    assert_eq!(
        plan(
            &mut db,
            "SELECT grp, count(*), min(score), max(score) FROM idx_rows GROUP BY grp ORDER BY grp"
        ),
        ["SCAN idx_rows USING COVERING INDEX ix_gs"]
    );
    assert_eq!(
        plan(
            &mut db,
            "SELECT grp, score FROM idx_rows WHERE grp = 2 ORDER BY score"
        ),
        ["SEARCH idx_rows USING COVERING INDEX ix_gs (grp=?)"]
    );
    assert_eq!(
        plan(
            &mut db,
            "SELECT count(*), min(score), max(score) FROM idx_rows WHERE flag > 0"
        ),
        ["SCAN idx_rows USING COVERING INDEX ix_part"]
    );
    assert_eq!(
        plan(
            &mut db,
            "SELECT count(*), min(score) FROM idx_rows WHERE flag > 0 AND score > 0"
        ),
        ["SCAN idx_rows USING COVERING INDEX ix_part"]
    );
    assert_eq!(
        plan(&mut db, "SELECT score, grp FROM idx_rev WHERE score = 10"),
        ["SEARCH idx_rev USING COVERING INDEX ix_rev (score=?)"]
    );
}

struct IndexOnly<'a> {
    inner: &'a Snapshot,
}

impl DiskRead for IndexOnly<'_> {
    fn catalog(&self) -> &Catalog {
        DiskRead::catalog(self.inner)
    }
    fn scan(&self, _table: &str) -> Result<RowScan<'_>> {
        Err(rusql::Error::new("table scan should not run"))
    }
    fn index_only_supported(&self, table: &str, scan: &IndexScan) -> Result<bool> {
        DiskRead::index_only_supported(self.inner, table, scan)
    }
    fn index_only_batches<'a>(
        &'a self,
        table: &str,
        scan: &IndexScan,
    ) -> Result<Option<IndexBatches<'a>>> {
        DiskRead::index_only_batches(self.inner, table, scan)
    }
}

fn indexed_rows(source: &dyn DiskRead, sql: &str) -> Vec<Row> {
    let result = disk_query::query(source, sql, &[], QueryLimits::default(), config()).unwrap();
    result
        .rows
        .iter()
        .unwrap()
        .map(|row| row.unwrap())
        .collect()
}

#[test]
fn batched_index_only_reads_avoid_table_rows_for_multi_column_and_partial_indexes() {
    let temp = Temp::new();
    let mut db = Database::open(temp.path("db")).unwrap();
    db.execute_atomic(
        "CREATE TABLE big(grp INT, score INT, note TEXT);
         CREATE INDEX ix_gs ON big(grp, score);
         CREATE INDEX ix_part ON big(grp, score) WHERE note IS NOT NULL;
         CREATE TABLE big_scan(grp INT, score INT, note TEXT);",
    )
    .unwrap();
    let data: Vec<Row> = (0..150i64)
        .map(|index| {
            vec![
                Value::Integer(index % 5),
                Value::Integer(index - 75),
                if index % 3 == 0 {
                    Value::Null
                } else {
                    Value::Text(format!("n{index}"))
                },
            ]
        })
        .collect();
    for table in ["big", "big_scan"] {
        db.bulk_insert(table, &[], data.iter().cloned().map(Ok))
            .unwrap();
    }
    let snapshot = db.snapshot().unwrap();
    let source = IndexOnly { inner: &snapshot };
    let queries = [
        "SELECT count(*) FROM big",
        "SELECT count(*), count(score), min(score), max(score), sum(score) FROM big WHERE grp = 1",
        "SELECT grp, count(*), min(score), max(score), sum(score) FROM big GROUP BY grp ORDER BY grp",
        "SELECT count(*), min(score), max(score) FROM big WHERE note IS NOT NULL",
        "SELECT grp, score FROM big WHERE grp = 3 AND score >= 0 ORDER BY score DESC",
    ];
    for sql in queries {
        let expected = rows(&mut db, &sql.replace("big", "big_scan"));
        assert_eq!(indexed_rows(&source, sql), expected, "{sql}");
    }
    assert_eq!(
        indexed_rows(&source, "SELECT count(*) FROM big"),
        vec![vec![Value::Integer(150)]]
    );
}
