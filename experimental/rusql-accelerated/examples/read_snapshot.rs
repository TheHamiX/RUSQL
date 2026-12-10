use rusql::{query::CursorLimits, v2, Value};
use rusql_accelerated::{Comparison, ComparisonFilter, Config, ParallelCursor};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut db = v2::Database::new();
    db.execute_sql(
        "CREATE TABLE t (x INTEGER, label TEXT);
        INSERT INTO t VALUES (1, 'one'), (NULL, 'unknown'), (9007199254740993, 'large');",
    )?;
    let snapshot = db.snapshot()?;
    let mut cursor = ParallelCursor::from_snapshot(
        &snapshot,
        "SELECT x, label FROM t;",
        CursorLimits::default(),
        vec![ComparisonFilter {
            column: 0,
            op: Comparison::Ge,
            value: Value::Integer(2),
        }],
        Config::default(),
    )?;
    for batch in &mut cursor {
        let batch = batch?;
        for index in 0..batch.len() {
            println!("{}: {:?}", batch.ordinal(index), batch.row(index));
        }
    }
    // Exhausting the fused iterator is terminal success; early drop is cancel.
    println!("peak accounted execution bytes: {}", cursor.budget().peak());
    Ok(())
}
