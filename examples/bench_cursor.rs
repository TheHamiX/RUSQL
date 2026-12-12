//! Compare eager/cursor reads in separate processes; run release binary with either mode.
use rusql::{MemoryDatabase as Database, QueryResult, Value};
use std::time::Instant;

fn main() -> rusql::Result<()> {
    let mode = std::env::args().nth(1).unwrap_or_else(|| "cursor".into());
    assert!(mode == "cursor" || mode == "eager");
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t(id INTEGER, payload TEXT)")?;
    let payload = "x".repeat(256);
    for start in (0..50_000).step_by(500) {
        let rows = (start..start + 500)
            .map(|id| format!("({id}, '{payload}')"))
            .collect::<Vec<_>>()
            .join(",");
        db.execute_sql(&format!("INSERT INTO t VALUES {rows}"))?;
    }
    let start = Instant::now();
    let mut count = 0usize;
    let mut checksum = 0u64;
    let mut check = |row: Vec<Value>| {
        let [Value::Integer(id), Value::Text(text)] = &row[..] else {
            panic!("row shape")
        };
        assert_eq!(text.len(), 256);
        count += 1;
        checksum += *id as u64 + text.len() as u64;
    };
    if mode == "cursor" {
        let cursor = db.query("SELECT id, payload FROM t")?;
        assert!(cursor.is_streaming());
        for row in cursor {
            check(row?);
        }
    } else {
        let QueryResult::Select { rows, .. } =
            db.execute_sql("SELECT id, payload FROM t")?.pop().unwrap()
        else {
            unreachable!()
        };
        for row in rows {
            check(row);
        }
    }
    assert_eq!(count, 50_000);
    assert_eq!(checksum, 1_262_775_000);
    println!(
        "{mode}: rows={count} checksum={checksum} elapsed_ms={:.3}",
        start.elapsed().as_secs_f64() * 1000.0
    );
    Ok(())
}
