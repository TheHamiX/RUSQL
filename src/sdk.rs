//! Official Rust SDK facade for common application tasks.
//!
//! The core crate is this SDK; these helpers wrap the stable [`Database`] API
//! with typed rows, transaction closure helpers, a simple migration runner and
//! explicit connection options for pooling.
use crate::{Database, DatabaseError, DatabaseOptions, DatabaseResult, Row, Value};
use std::path::Path;

/// Options for opening a database through the SDK facade.
#[derive(Clone, Debug, Default)]
pub struct ConnectOptions {
    pub options: DatabaseOptions,
    pub read_only: bool,
}

/// Open an existing or new database with default options.
pub fn open(path: impl AsRef<Path>) -> DatabaseResult<Database> {
    Database::open(path)
}

/// Open with SDK options.
pub fn connect(path: impl AsRef<Path>, options: ConnectOptions) -> DatabaseResult<Database> {
    if options.read_only {
        return Err(DatabaseError::new(
            crate::v2::ErrorKind::Sql,
            "read-only sessions return Snapshot values; use query_snapshot",
        ));
    }
    Database::open_with_options(path, options.options)
}

/// Run a read query and collect all rows.
pub fn query_rows(db: &Database, sql: &str, params: &[Value]) -> DatabaseResult<Vec<Row>> {
    let mut cursor = db.query_params(sql, params)?;
    let mut rows = Vec::new();
    while let Some(row) = cursor.next() {
        rows.push(row.map_err(DatabaseError::from)?);
    }
    Ok(rows)
}

/// Run a read query and return its first row, if any.
pub fn query_one(
    db: &Database,
    sql: &str,
    params: &[Value],
) -> DatabaseResult<Option<Row>> {
    Ok(query_rows(db, sql, params)?.into_iter().next())
}

/// Run a closure inside one transaction, committing on `Ok` and rolling back
/// on `Err`.
pub fn with_transaction<T>(
    db: &mut Database,
    run: impl FnOnce(&mut Database) -> DatabaseResult<T>,
) -> DatabaseResult<T> {
    db.begin()?;
    match run(db) {
        Ok(value) => {
            db.commit()?;
            Ok(value)
        }
        Err(error) => {
            let _ = db.rollback();
            Err(error)
        }
    }
}

/// A named schema migration applied once through the `__rusql_migrations`
/// table. Callers can use it to structure application upgrades.
pub struct Migration {
    name: String,
    sql: String,
}

impl Migration {
    pub fn new(name: impl Into<String>, sql: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            sql: sql.into(),
        }
    }
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn apply(&self, db: &mut Database) -> DatabaseResult<()> {
        db.execute_atomic(
            "CREATE TABLE IF NOT EXISTS __rusql_migrations(name TEXT PRIMARY KEY, applied_seq INTEGER NOT NULL)",
        )?;
        let applied = query_one(
            db,
            "SELECT name FROM __rusql_migrations WHERE name = ?",
            &[Value::Text(self.name.clone())],
        )?;
        if applied.is_some() {
            return Ok(());
        }
        with_transaction(db, |db| {
            db.execute_sql(&self.sql)?;
            db.execute_params(
                "INSERT INTO __rusql_migrations VALUES(?, ?)",
                &[
                    Value::Text(self.name.clone()),
                    Value::Integer(db.snapshot()?.commit_seq().min(i64::MAX as u64) as i64),
                ],
            )?;
            Ok(())
        })
    }
}
