//! rusql: a small SQL database engine written from scratch in safe Rust.
//!
//! ```
//! use rusql::{Database, QueryResult, Value};
//!
//! let mut db = Database::new();
//! let results = db.execute_atomic(
//!     "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT);
//!      INSERT INTO t VALUES (1, 'Ada');
//!      SELECT name FROM t WHERE id = 1;"
//! )?;
//! if let Some(QueryResult::Select { rows, .. }) = results.last() {
//!     assert_eq!(rows[0][0], Value::Text("Ada".into()));
//! }
//! # Ok::<(), rusql::Error>(())
//! ```
//!
//! Layers: `lexer` -> `parser` -> `ast` -> `exec` (with `eval`) over `catalog`
//! storage, wrapped by `db` (transactions + persistence) and the `rusql` shell.

#![forbid(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]

pub mod ast;
pub mod catalog;
pub mod db;
pub mod error;
pub mod eval;
pub mod exec;
pub mod lexer;
mod params;
pub mod parser;
pub mod query;
mod query_limits;
mod schema;
pub mod statement;
mod statement_cache;
pub mod storage;
mod topk;
pub mod v2;
mod validate;
pub mod value;

pub use db::{Database, Limits};
pub use error::{Error, Result};
pub use exec::QueryResult;
pub use query_limits::QueryLimits;
pub use statement::PreparedStatement;
pub use value::{DataType, Row, Value};
