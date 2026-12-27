//! rusql: a disk-backed SQL database engine written in safe Rust.
//!
//! [`Database`] stores rows and transaction changes in disk pages. Readers pin
//! immutable snapshots, and blocking query operators use bounded buffers and
//! temporary files. [`MemoryDatabase`] provides an explicit in-memory engine
//! for ephemeral data and reference tests.
//!
//! ```no_run
//! use rusql::{Database, DatabaseResult, Value};
//!
//! let mut db = Database::open("application.db")?;
//! db.execute_atomic(
//!     "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT);
//!      INSERT INTO t VALUES (1, 'Ada');"
//! )?;
//! let mut rows = db.query_params("SELECT name FROM t WHERE id = ?", &[Value::Integer(1)])?;
//! assert_eq!(rows.next().transpose()?, Some(vec![Value::Text("Ada".into())]));
//! assert_eq!(db.snapshot()?.resident_row_count(), 0);
//! # Ok::<(), rusql::DatabaseError>(())
//! ```
//!
//! Use [`DatabaseOptions`] to configure page cache, execution and query limits.
//! [`DatabaseResult`] and [`DatabaseError`] describe the disk engine's fallible
//! operations. The lower-level SQL modules retain [`Result`] and [`Error`].

#![forbid(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]

pub mod agent;
pub mod analysis;
pub mod ast;
pub mod catalog;
mod collation;
mod compound;
mod conflict;
mod constraints;
mod csv;
mod cursor;
mod datetime;
pub mod db;
mod dump;
pub mod error;
pub mod eval;
pub mod exec;
mod execution;
mod explain;
mod index;
mod json;
pub mod lexer;
mod pager;
mod params;
pub mod parser;
mod pragma;
pub mod query;
mod query_limits;
mod render;
mod returning;
mod schema;
pub mod sdk;
pub mod statement;
mod statement_cache;
mod stats;
pub mod storage;
mod topk;
pub mod v2;
mod validate;
pub mod value;

pub use cursor::QueryCursor;
/// Current on-disk format generation reported by `PRAGMA format_version`.
pub const FORMAT_VERSION: u32 = 5;
pub use db::{Database as MemoryDatabase, Limits, OpenOptions};
pub use error::{Error, Result};
pub use exec::QueryResult;
pub use execution::{CancellationToken, ExecutionLimits};
pub use query_limits::QueryLimits;
pub use statement::PreparedStatement;
pub use value::{DataType, Row, Value};

/// Persistent disk-backed SQL with bounded caches and disk query operators.
pub use v2::disk::Database;
/// An explicit alias for the primary disk-backed engine.
pub use v2::disk::Database as DiskDatabase;
pub use v2::resources::{ResourceLimits, ResourceStats};
pub use v2::{Error as DatabaseError, Options as DatabaseOptions, Result as DatabaseResult};
