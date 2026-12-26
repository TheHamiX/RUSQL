//! Histogram/sketch-backed filter and join cardinality planning.
use rusql::v2::disk::Database;
use rusql::Value;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rusql-cardinality-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    fn path(&self) -> PathBuf {
        self.0.join("db")
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn plan_details(db: &mut Database, sql: &str) -> Vec<String> {
    let mut out = Vec::new();
    for row in db.query(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap() {
        let row = row.unwrap();
        match row.into_iter().nth(3) {
            Some(Value::Text(text)) => out.push(text),
            other => panic!("expected plan detail text, got {other:?}"),
        }
    }
    out
}

fn reported_counts(detail: &str) -> (u64, u64) {
    let estimated = detail
        .split("estimated rows=")
        .nth(1)
        .and_then(|text| text.split(',').next())
        .and_then(|text| text.trim().parse::<u64>().ok())
        .unwrap_or_else(|| panic!("missing estimated rows in {detail:?}"));
    let actual = detail
        .split("actual rows=")
        .nth(1)
        .and_then(|text| text.trim_end_matches(')').trim().parse::<u64>().ok())
        .unwrap_or_else(|| panic!("missing actual rows in {detail:?}"));
    (estimated, actual)
}

fn insert_ints(db: &mut Database, table: &str, values: impl Iterator<Item = (i64, i64)>) {
    db.bulk_insert(
        table,
        &[],
        values.map(|(first, second)| Ok(vec![Value::Integer(first), Value::Integer(second)])),
    )
    .unwrap();
}

#[test]
fn analyze_sketches_indexed_columns_and_reports_estimated_actual_rows() {
    let temp = Temp::new();
    let mut db = Database::open(temp.path()).unwrap();
    db.execute_atomic(
        "CREATE TABLE skew(k INT, v INT);
         CREATE INDEX ix_k ON skew(k);",
    )
    .unwrap();
    insert_ints(
        &mut db,
        "skew",
        (0..100i64).map(|index| {
            let k = if index < 90 { 1 } else { index - 88 };
            (k, index)
        }),
    );
    db.execute_sql("ANALYZE").unwrap();

    let plan = plan_details(&mut db, "SELECT * FROM skew WHERE k = 1");
    assert_eq!(plan.len(), 1);
    assert!(plan[0].starts_with("SCAN skew"), "{plan:?}");
    assert_eq!(reported_counts(&plan[0]), (90, 90));
    assert_eq!(
        db.query("SELECT k FROM skew WHERE k = 1").unwrap().count(),
        90
    );

    let plan = plan_details(&mut db, "SELECT * FROM skew WHERE k = 2");
    assert!(
        plan[0].starts_with("SEARCH skew USING INDEX ix_k"),
        "{plan:?}"
    );
    assert!(plan[0].contains("(k=?)"), "{plan:?}");
    assert_eq!(reported_counts(&plan[0]), (1, 1));

    let plan = plan_details(&mut db, "SELECT * FROM skew WHERE k >= 10");
    assert!(
        plan[0].starts_with("SEARCH skew USING INDEX ix_k"),
        "{plan:?}"
    );
    assert!(plan[0].contains("k>=?"), "{plan:?}");
    assert_eq!(reported_counts(&plan[0]), (2, 2));

    let plan = plan_details(&mut db, "SELECT * FROM skew WHERE k BETWEEN 2 AND 11");
    assert!(
        plan[0].contains("k>=?") && plan[0].contains("k<=?"),
        "{plan:?}"
    );
    assert_eq!(reported_counts(&plan[0]), (10, 10));

    db.checkpoint().unwrap();
    drop(db);
    let mut db = Database::open(temp.path()).unwrap();
    let plan = plan_details(&mut db, "SELECT * FROM skew WHERE k = 1");
    assert!(
        plan[0].starts_with("SCAN skew"),
        "persisted sketch: {plan:?}"
    );
    assert_eq!(reported_counts(&plan[0]).0, 90);
    let plan = plan_details(&mut db, "SELECT * FROM skew WHERE k = 10");
    assert!(
        plan[0].starts_with("SEARCH skew USING INDEX ix_k"),
        "{plan:?}"
    );
    assert_eq!(reported_counts(&plan[0]), (1, 1));
}

#[test]
fn join_planner_orders_by_cardinality_and_reports_measured_rows() {
    let temp = Temp::new();
    let mut db = Database::open(temp.path()).unwrap();
    db.execute_atomic(
        "CREATE TABLE base(k INT, v INT);
         CREATE INDEX base_k ON base(k);
         CREATE TABLE dense(k INT, v INT);
         CREATE INDEX dense_k ON dense(k);
         CREATE TABLE sparse(k INT, v INT);
         CREATE INDEX sparse_k ON sparse(k);",
    )
    .unwrap();
    insert_ints(&mut db, "base", (1..=100i64).map(|k| (k, k)));
    insert_ints(&mut db, "dense", (1..=100i64).map(|k| (k, k)));
    insert_ints(&mut db, "sparse", (50..=149i64).map(|k| (k, k)));
    db.execute_sql("ANALYZE").unwrap();

    let sql = "SELECT base.k FROM base \
               JOIN dense ON dense.k = base.k \
               JOIN sparse ON sparse.k = base.k ORDER BY base.k";
    let plan = plan_details(&mut db, sql);
    assert_eq!(plan.len(), 3, "{plan:?}");
    assert!(plan[0].starts_with("SCAN base"), "{plan:?}");
    assert!(
        plan[1].starts_with("SEARCH sparse "),
        "sparse is estimated smaller than dense: {plan:?}"
    );
    assert!(plan[2].starts_with("SEARCH dense "), "{plan:?}");
    assert_eq!(reported_counts(&plan[0]), (100, 100));
    assert_eq!(reported_counts(&plan[1]), (51, 51));
    assert_eq!(reported_counts(&plan[2]), (51, 51));

    let measured = db.query(sql).unwrap().count();
    assert_eq!(measured, 51);
    let (estimated, actual) = reported_counts(&plan[2]);
    assert_eq!(estimated, measured as u64);
    assert_eq!(actual, measured as u64);
}

#[test]
fn filtered_join_side_is_chosen_as_driving_table_with_measured_estimates() {
    let temp = Temp::new();
    let mut db = Database::open(temp.path()).unwrap();
    db.execute_atomic(
        "CREATE TABLE items(id INT PRIMARY KEY, owner INT);
         CREATE INDEX item_owner ON items(owner);
         CREATE TABLE owners(id INT PRIMARY KEY, team INT);
         CREATE INDEX owner_team ON owners(team);",
    )
    .unwrap();
    insert_ints(&mut db, "owners", (0..100i64).map(|i| (i, i % 50)));
    insert_ints(&mut db, "items", (0..100i64).map(|i| (i + 100, i)));
    db.execute_sql("ANALYZE").unwrap();

    let sql =
        "SELECT * FROM items i JOIN owners o ON o.id = i.owner WHERE o.team = 2 ORDER BY i.id";
    let plan = plan_details(&mut db, sql);
    assert_eq!(plan.len(), 2, "{plan:?}");
    assert!(plan[0].starts_with("SEARCH o "), "{plan:?}");
    assert!(plan[1].starts_with("SEARCH i "), "{plan:?}");
    assert_eq!(reported_counts(&plan[0]), (2, 2));
    assert_eq!(reported_counts(&plan[1]), (2, 2));
    let measured = db.query(sql).unwrap().count();
    assert_eq!(measured, 2);
}
