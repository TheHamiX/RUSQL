//! `cargo run --example disk -- PATH`: persistent SQL with bounded disk operators.
use rusql::{Database, DatabaseResult, Value};
use std::io;

fn main() -> DatabaseResult<()> {
    let path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "example.db".into());
    let mut db = Database::open(&path)?;
    db.execute_sql("CREATE TABLE IF NOT EXISTS readings(id INT PRIMARY KEY,note TEXT)")?;
    let insert = db.prepare("INSERT INTO readings VALUES(?,?)")?;
    // Bind values without retaining a resident catalog. Choose an unused key
    // for this demonstration.
    let id = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock after Unix epoch")
        .as_micros() as i64;
    db.execute_prepared(
        &insert,
        &[Value::Integer(id), Value::Text("from disk".into())],
    )?;
    let snapshot = db.snapshot()?;
    assert_eq!(snapshot.resident_row_count(), 0);
    for row in snapshot.query("SELECT id,note FROM readings ORDER BY id LIMIT 5")? {
        println!("{:?}", row?);
    }
    // CSV is emitted one row at a time. Import/restore similarly accept Read.
    snapshot.export_csv("readings", io::stdout().lock())?;
    drop(snapshot);
    db.checkpoint()?;
    Ok(())
}
