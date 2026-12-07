//! Bounds on materialized SELECT sources and nested-loop join work.

use crate::error::{Error, Result};

/// Per-SELECT execution bounds, independent of SQL and storage input limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueryLimits {
    /// Maximum rows in the base candidate source or any joined output stage.
    pub max_intermediate_rows: usize,
    /// Maximum attempted nested-loop pairs across every join in one SELECT.
    pub max_join_pairs: usize,
}

pub(crate) struct QueryBudget {
    limits: QueryLimits,
    join_pairs_remaining: usize,
}

impl QueryBudget {
    pub(crate) fn new(limits: QueryLimits) -> Self {
        Self {
            limits,
            join_pairs_remaining: limits.max_join_pairs,
        }
    }

    pub(crate) fn check_rows(&self, count: usize) -> Result<()> {
        if count > self.limits.max_intermediate_rows {
            return Err(Error::new("SELECT intermediate row limit exceeded"));
        }
        Ok(())
    }

    pub(crate) fn check_row_push(&self, current: usize) -> Result<()> {
        if current >= self.limits.max_intermediate_rows {
            return Err(Error::new("SELECT intermediate row limit exceeded"));
        }
        Ok(())
    }

    pub(crate) fn take_join_pair(&mut self) -> Result<()> {
        self.join_pairs_remaining = self
            .join_pairs_remaining
            .checked_sub(1)
            .ok_or_else(|| Error::new("SELECT join pair limit exceeded"))?;
        Ok(())
    }
}

impl Default for QueryLimits {
    fn default() -> Self {
        Self {
            max_intermediate_rows: 100_000,
            max_join_pairs: 1_000_000,
        }
    }
}
