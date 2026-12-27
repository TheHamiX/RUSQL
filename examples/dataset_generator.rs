//! Generate large deterministic disk databases for acceptance and soak runs.
//!
//! Usage: cargo run --release --example dataset_generator -- PATH ROWS ROW_BYTES
use rusql::{Database, Value};
use std::io::Write;
use std::time::Instant;

fn main() -> rusql::DatabaseResult<()> {
    let mut args = std::env::args().skip(1);
    let path = args.next().unwrap_or_else(|| "dataset.db".into());
    let rows: u64 = args
        .next()
        .and_then(|value| value.parse().ok())
        .unwrap_or(1_000_000);
    let row_bytes: usize = args
        .next()
        .and_then(|value| value.parse().ok())
        .unwrap_or(1024);
    let body: String = (0..row_bytes)
        .map(|index| (b'a' + (index % 26) as u8) as char)
        .collect();
    let mut db = Database::open(&path)?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS items(id INTEGER PRIMARY KEY, bucket INTEGER NOT NULL, body TEXT NOT NULL);
         CREATE INDEX IF NOT EXISTS items_bucket ON items(bucket);",
    )?;
    let started = Instant::now();
    let mut inserted = 0u64;
    while inserted < rows {
        let chunk = (rows - inserted).min(2000);
        db.begin()?;
        for offset in 0..chunk {
            let id = inserted + offset + 1;
            db.execute_params(
                "INSERT OR REPLACE INTO items VALUES(?1, ?2, ?3)",
                &[
                    Value::Integer(id as i64),
                    Value::Integer((id % 1024) as i64),
                    Value::Text(body.clone()),
                ],
            )?;
        }
        db.commit()?;
        inserted += chunk;
        if inserted % 100_000 == 0 {
            let pages = std::fs::metadata(rusql::storage::wal::sidecar(
                std::path::Path::new(&path),
                ".pages",
            ))
            .map(|meta| meta.len())
            .unwrap_or(0);
            let _ = writeln!(
                std::io::stderr(),
                "rows={inserted} page_bytes={pages} elapsed={:?}",
                started.elapsed()
            );
        }
    }
    db.checkpoint()?;
    let count = db
        .query("SELECT COUNT(*) FROM items")?
        .next()
        .map(|row| row.unwrap())
        .and_then(|row| row.into_iter().next())
        .unwrap_or(Value::Null);
    println!(
        "generated path={path} rows={rows} row_bytes={row_bytes} count={count:?} elapsed={:?}",
        started.elapsed()
    );
    Ok(())
}
