//! Owned, reusable syntax. Schema and values are resolved for each execution.
use crate::{ast::Statement, params::ParameterMetadata, parser, Error, Result};
use std::sync::Arc;
/// Owned parsed syntax reusable with different values and databases.
///
/// Preparation resolves no schema. Every execution validates the current schema
/// and supplied bindings; cached handles retain neither values nor query results.
///
/// ```no_run
/// use rusql::{Database, QueryResult, Value};
/// let mut db = Database::open("application.db")?;
/// let statement = db.prepare("SELECT :bytes, :bytes")?;
/// assert_eq!(statement.parameter_count(), 1);
/// assert_eq!(statement.parameter_name(1), Some(":bytes"));
/// assert_eq!(statement.parameter_index(":bytes"), Some(1));
/// let QueryResult::Select { rows, .. } = db.execute_prepared_named(
///     &statement, &[(":bytes", Value::Blob(vec![0, 255]))],
/// )? else { panic!("expected SELECT") };
/// assert_eq!(rows, vec![vec![Value::Blob(vec![0, 255]); 2]]);
/// # Ok::<(), rusql::DatabaseError>(())
/// ```
#[derive(Debug, Clone)]
pub struct PreparedStatement {
    pub(crate) inner: Arc<PreparedInner>,
}
#[derive(Debug)]
pub(crate) struct PreparedInner {
    pub sql: String,
    pub statement: Statement,
    pub parameters: ParameterMetadata,
}
impl PreparedStatement {
    pub(crate) fn parse(sql: &str) -> Result<Self> {
        let mut parsed = parser::parse_with_metadata(sql)?;
        if parsed.len() != 1 {
            return Err(Error::new(
                "preparation requires exactly one nonempty statement",
            ));
        }
        let (statement, parameters) = parsed.pop().expect("one statement");
        Ok(Self {
            inner: Arc::new(PreparedInner {
                sql: sql.into(),
                statement,
                parameters,
            }),
        })
    }
    /// Highest allocated slot, including sparse gaps; zero for no parameters.
    pub fn parameter_count(&self) -> usize {
        self.inner.parameters.names.len()
    }
    /// Exact prefixed name of a 1-based slot, or None for gaps/unnamed/invalid slots.
    pub fn parameter_name(&self, index: usize) -> Option<&str> {
        self.inner
            .parameters
            .names
            .get(index.checked_sub(1)?)
            .and_then(|s| s.as_deref())
    }
    /// Resolve an exact, case-sensitive prefixed name to its 1-based slot.
    pub fn parameter_index(&self, name: &str) -> Option<usize> {
        self.inner.parameters.index(name)
    }
}
