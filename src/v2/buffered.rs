//! Bounded internal relations. Keep small intermediates in typed form and
//! switch once to the existing spill format when the next row exceeds budget.
use super::{
    check_cancel, encoded_len, resident_bytes, Config, Relation as FileRelation,
    RelationBuilder as FileBuilder,
};
use crate::{CancellationToken, Error, Result, Row, Value};
use std::{cmp::Ordering, sync::Arc};

// Multiple CTEs, group accumulators and join inputs can be live at once.
// Keep the allowance small even when the external sort run is large.
const MAX_BUFFER: usize = 128 * 1024;

pub(crate) struct RelationBuilder {
    config: Config,
    token: CancellationToken,
    rows: Vec<Row>,
    used: usize,
    file: Option<FileBuilder>,
}

impl RelationBuilder {
    pub(crate) fn with_cancellation(config: Config, token: CancellationToken) -> Result<Self> {
        check_cancel(&token)?;
        Ok(Self {
            config: config.validate()?,
            token,
            rows: Vec::new(),
            used: 0,
            file: None,
        })
    }
    pub(crate) fn push(&mut self, row: &[Value]) -> Result<()> {
        if let Some(file) = &mut self.file {
            return file.push(row);
        }
        check_cancel(&self.token)?;
        let charge = resident_bytes(row);
        if charge > self.config.max_row_bytes {
            return Err(Error::new("spill decoded row exceeds byte bound"));
        }
        if encoded_len(row).is_none_or(|n| n > self.config.max_row_bytes) {
            return Err(Error::new("spill row exceeds byte bound"));
        }
        if self.used.saturating_add(charge) <= self.config.run_bytes.min(MAX_BUFFER) {
            self.used += charge;
            self.rows.push(row.to_vec());
            return Ok(());
        }
        let mut file = FileBuilder::with_cancellation(self.config, self.token.clone())?;
        for existing in &self.rows {
            file.push(existing)?;
        }
        file.push(row)?;
        self.rows = Vec::new();
        self.file = Some(file);
        Ok(())
    }
    pub(crate) fn finish(self) -> Result<Relation> {
        check_cancel(&self.token)?;
        Ok(match self.file {
            Some(file) => Relation::File(file.finish()?),
            None => Relation::Memory(Arc::new(self.rows), self.token),
        })
    }
}

#[derive(Clone)]
pub(crate) enum Relation {
    File(FileRelation),
    Memory(Arc<Vec<Row>>, CancellationToken),
}
impl Relation {
    pub(crate) fn len(&self) -> u64 {
        match self {
            Self::File(file) => file.len(),
            Self::Memory(rows, _) => rows.len() as u64,
        }
    }
    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub(crate) fn iter(&self) -> Result<RowIter> {
        Ok(match self {
            Self::File(file) => RowIter::File(file.iter()?),
            Self::Memory(rows, token) => {
                check_cancel(token)?;
                RowIter::Memory(rows.clone(), token.clone(), 0)
            }
        })
    }
    // The public low-level disk_query API promises a file with a diagnostic path.
    pub(crate) fn into_file(self, config: Config) -> Result<FileRelation> {
        match self {
            Self::File(file) => Ok(file),
            Self::Memory(rows, token) => {
                let mut file = FileBuilder::with_cancellation(config, token)?;
                for row in rows.iter() {
                    file.push(row)?;
                }
                file.finish()
            }
        }
    }
    pub(crate) fn sort_by(&self, compare: impl Fn(&Row, &Row) -> Ordering) -> Result<Self> {
        match self {
            Self::File(file) => Ok(Self::File(file.sort_by(compare)?)),
            Self::Memory(rows, token) => {
                check_cancel(token)?;
                let mut sorted = rows.as_ref().clone();
                sorted.sort_by(compare);
                check_cancel(token)?;
                Ok(Self::Memory(Arc::new(sorted), token.clone()))
            }
        }
    }
    pub(crate) fn dedup_sorted_by(&self, compare: impl Fn(&Row, &Row) -> Ordering) -> Result<Self> {
        match self {
            Self::File(file) => Ok(Self::File(file.dedup_sorted_by(compare)?)),
            Self::Memory(rows, token) => {
                check_cancel(token)?;
                let mut distinct = rows.as_ref().clone();
                distinct.dedup_by(|later, first| compare(first, later).is_eq());
                check_cancel(token)?;
                Ok(Self::Memory(Arc::new(distinct), token.clone()))
            }
        }
    }
}

pub(crate) enum RowIter {
    File(super::RowIter),
    Memory(Arc<Vec<Row>>, CancellationToken, usize),
}
impl Iterator for RowIter {
    type Item = Result<Row>;
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::File(file) => file.next(),
            Self::Memory(rows, token, index) => {
                if *index == usize::MAX {
                    return None;
                }
                if let Err(error) = check_cancel(token) {
                    *index = usize::MAX;
                    return Some(Err(error));
                }
                let Some(row) = rows.get(*index) else {
                    *index = usize::MAX;
                    return None;
                };
                *index += 1;
                Some(Ok(row.clone()))
            }
        }
    }
}
