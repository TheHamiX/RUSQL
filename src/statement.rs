//! Owned, reusable syntax. Schema and values are resolved for each execution.
use crate::{ast::Statement, params::ParameterMetadata, parser, Error, Result};
use std::sync::Arc;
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
    pub fn parameter_count(&self) -> usize {
        self.inner.parameters.names.len()
    }
    pub fn parameter_name(&self, index: usize) -> Option<&str> {
        self.inner
            .parameters
            .names
            .get(index.checked_sub(1)?)
            .and_then(|s| s.as_deref())
    }
    pub fn parameter_index(&self, name: &str) -> Option<usize> {
        self.inner.parameters.index(name)
    }
}
