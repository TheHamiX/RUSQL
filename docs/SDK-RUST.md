# Rust SDK quickstart

The `rusql` crate is the official Rust SDK. The frozen 1.0 surface is listed in
[API.md](API.md).

```rust
use rusql::{Database, Value};

fn main() -> rusql::DatabaseResult<()> {
    let mut db = Database::open("app.db")?;
    db.execute_atomic(
        "CREATE TABLE IF NOT EXISTS notes(id INTEGER PRIMARY KEY, body TEXT NOT NULL);
         INSERT INTO notes(body) VALUES ('hello')",
    )?;
    let mut rows = db.query_params(
        "SELECT id, body FROM notes WHERE id = ?",
        &[Value::Integer(1)],
    )?;
    while let Some(row) = rows.next() {
        println!("{:?}", row?);
    }
    Ok(())
}
```

Run the sample with `cargo run --example sdk_quickstart`.

Typed helpers live in `rusql::sdk` (`ConnectOptions`, `Migration`, `query_one`,
`query_rows`, `with_transaction`) and are covered by `tests/sdk_compat.rs`.
For pooling, keep one `Database` per file and create per-task handles with
`Database::connect()`; avoid cloning `Database` across threads unless each
thread owns a separate `connect()` handle.

Semver policy: additive changes in 1.x; breaking changes only in a major
release. `Cargo.toml` declares `rust-version = "1.89"`.
