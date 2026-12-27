//! SDK quickstart sample.
use rusql::sdk::{open, query_rows, with_transaction, Migration};
use rusql::Value;

fn main() -> rusql::DatabaseResult<()> {
    let path = std::env::var("RUSQL_SDK_DB").unwrap_or_else(|_| ":memory-sdk.db".into());
    if path == ":memory-sdk.db" {
        let _ = std::fs::remove_file(&path);
        for suffix in [
            ".lock",
            ".checkpoint",
            ".pages",
            ".pages.root",
            ".pages.lock",
            ".gate.lock",
        ] {
            let _ = std::fs::remove_file(format!("{path}{suffix}"));
        }
    }
    let mut db = open(&path)?;
    Migration::new(
        "001-notes",
        "CREATE TABLE notes(id INTEGER PRIMARY KEY, body TEXT NOT NULL)",
    )
    .apply(&mut db)?;
    with_transaction(&mut db, |db| {
        db.execute_params(
            "INSERT INTO notes(body) VALUES(?)",
            &[Value::Text("hello".into())],
        )?;
        Ok(())
    })?;
    let rows = query_rows(&db, "SELECT id, body FROM notes ORDER BY id", &[])?;
    println!("{} rows", rows.len());
    if path == ":memory-sdk.db" {
        drop(db);
        for suffix in [
            "",
            ".lock",
            ".checkpoint",
            ".pages",
            ".pages.root",
            ".pages.lock",
            ".gate.lock",
        ] {
            let _ = std::fs::remove_file(format!("{path}{suffix}"));
        }
    }
    Ok(())
}
