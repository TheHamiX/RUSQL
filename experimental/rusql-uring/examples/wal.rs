use rusql::storage::wal::IoFactory;
use rusql_uring::{Backend, Config, Policy};
use std::sync::Arc;
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args()
        .nth(1)
        .ok_or("usage: wal DATABASE [require]")?;
    let policy = if std::env::args().nth(2).as_deref() == Some("require") {
        Policy::RequireUring
    } else {
        Policy::PreferUring
    };
    let factory: IoFactory = Arc::new(move |file| {
        let (backend, selection) = Backend::new(file, Config::default(), policy)?;
        eprintln!("adapter selection: {selection:?}");
        Ok(Box::new(backend))
    });
    let mut db = rusql::v2::Database::open(path)?;
    db.set_storage_backend(factory)?;
    db.execute_sql("CREATE TABLE IF NOT EXISTS events (message TEXT)")?;
    db.execute_params(
        "INSERT INTO events VALUES (?)",
        &[rusql::Value::Text("durable event".into())],
    )?;
    db.checkpoint()?;
    println!("{}", db.snapshot()?.commit_seq());
    Ok(())
}
