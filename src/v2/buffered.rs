//! Bounded internal relations. Keep small intermediates in typed form and
//! switch once to the existing spill format when the next row exceeds budget.
use super::{
    check_cancel, encoded_len, owned_row_bytes, resident_bytes, Config, Relation as FileRelation,
    RelationBuilder as FileBuilder,
};
use crate::v2::resources::{self, SortReservation};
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
    reservation: SortReservation,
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
            reservation: SortReservation::empty(resources::active()),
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
            let owned = row.to_vec();
            let owned_charge = owned_row_bytes(&owned);
            if self.reservation.grow(owned_charge).is_ok() {
                self.used = self.used.saturating_add(charge);
                self.rows.push(owned);
                return Ok(());
            }
        }
        let mut file = FileBuilder::with_cancellation(self.config, self.token.clone())?;
        for existing in &self.rows {
            file.push(existing)?;
        }
        file.push(row)?;
        self.rows = Vec::new();
        self.used = 0;
        self.reservation.clear();
        self.file = Some(file);
        Ok(())
    }
    pub(crate) fn finish(self) -> Result<Relation> {
        check_cancel(&self.token)?;
        Ok(match self.file {
            Some(file) => Relation::File(file.finish()?),
            None => Relation::Memory(Arc::new(MemoryRows {
                rows: self.rows,
                token: self.token,
                config: self.config,
                _reservation: self.reservation,
            })),
        })
    }
}

pub(crate) struct MemoryRows {
    pub(crate) rows: Vec<Row>,
    pub(crate) token: CancellationToken,
    pub(crate) config: Config,
    pub(crate) _reservation: SortReservation,
}

#[derive(Clone)]
pub(crate) enum Relation {
    File(FileRelation),
    Memory(Arc<MemoryRows>),
}
impl Relation {
    pub(crate) fn len(&self) -> u64 {
        match self {
            Self::File(file) => file.len(),
            Self::Memory(rows) => rows.rows.len() as u64,
        }
    }
    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub(crate) fn iter(&self) -> Result<RowIter> {
        Ok(match self {
            Self::File(file) => RowIter::File(file.iter()?),
            Self::Memory(rows) => {
                check_cancel(&rows.token)?;
                RowIter::Memory(rows.clone(), 0)
            }
        })
    }
    // The public low-level disk_query API promises a file with a diagnostic path.
    pub(crate) fn into_file(self, config: Config) -> Result<FileRelation> {
        match self {
            Self::File(file) => Ok(file),
            Self::Memory(rows) => {
                let mut file = FileBuilder::with_cancellation(config, rows.token.clone())?;
                for row in rows.rows.iter() {
                    file.push(row)?;
                }
                file.finish()
            }
        }
    }
    pub(crate) fn sort_by(self, compare: impl Fn(&Row, &Row) -> Ordering) -> Result<Self> {
        match self {
            Self::File(file) => Ok(Self::File(file.sort_by(compare)?)),
            Self::Memory(memory) => {
                check_cancel(&memory.token)?;
                let owned = match Arc::try_unwrap(memory) {
                    Ok(owned) => owned,
                    Err(shared) => {
                        let mut file =
                            FileBuilder::with_cancellation(shared.config, shared.token.clone())?;
                        for row in shared.rows.iter() {
                            file.push(row)?;
                        }
                        let file = file.finish()?;
                        return Ok(Self::File(file.sort_by(compare)?));
                    }
                };
                let MemoryRows {
                    mut rows,
                    token,
                    config,
                    _reservation: mut reservation,
                } = owned;
                let scratch = rows.len().saturating_mul(std::mem::size_of::<Row>());
                if reservation.grow(scratch).is_ok() {
                    rows.sort_by(&compare);
                    reservation.release(scratch);
                    check_cancel(&token)?;
                    return Ok(Self::Memory(Arc::new(MemoryRows {
                        rows,
                        token,
                        config,
                        _reservation: reservation,
                    })));
                }
                // The sort scratch did not fit the buffer budget: spill the
                // relation and sort its external runs instead.
                let mut file = FileBuilder::with_cancellation(config, token.clone())?;
                for row in rows.iter() {
                    file.push(row)?;
                }
                let file = file.finish()?;
                reservation.clear();
                drop(rows);
                drop(reservation);
                Ok(Self::File(file.sort_by(compare)?))
            }
        }
    }
    pub(crate) fn dedup_sorted_by(self, compare: impl Fn(&Row, &Row) -> Ordering) -> Result<Self> {
        match self {
            Self::File(file) => Ok(Self::File(file.dedup_sorted_by(compare)?)),
            Self::Memory(memory) => {
                check_cancel(&memory.token)?;
                let owned = match Arc::try_unwrap(memory) {
                    Ok(owned) => owned,
                    Err(shared) => {
                        let mut file =
                            FileBuilder::with_cancellation(shared.config, shared.token.clone())?;
                        for row in shared.rows.iter() {
                            file.push(row)?;
                        }
                        let file = file.finish()?;
                        return Ok(Self::File(file.dedup_sorted_by(compare)?));
                    }
                };
                let MemoryRows {
                    mut rows,
                    token,
                    config,
                    _reservation: mut reservation,
                } = owned;
                let mut kept = Vec::with_capacity(rows.len());
                for row in rows.drain(..) {
                    if kept
                        .last()
                        .is_none_or(|first| compare(first, &row) != Ordering::Equal)
                    {
                        kept.push(row);
                    } else {
                        let charge = owned_row_bytes(&row);
                        drop(row);
                        reservation.release(charge);
                    }
                }
                check_cancel(&token)?;
                Ok(Self::Memory(Arc::new(MemoryRows {
                    rows: kept,
                    token,
                    config,
                    _reservation: reservation,
                })))
            }
        }
    }
}

pub(crate) enum RowIter {
    File(super::RowIter),
    Memory(Arc<MemoryRows>, usize),
}
impl Iterator for RowIter {
    type Item = Result<Row>;
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::File(file) => file.next(),
            Self::Memory(rows, index) => {
                if *index == usize::MAX {
                    return None;
                }
                if let Err(error) = check_cancel(&rows.token) {
                    *index = usize::MAX;
                    return Some(Err(error));
                }
                let Some(row) = rows.rows.get(*index) else {
                    *index = usize::MAX;
                    return None;
                };
                *index += 1;
                Some(Ok(row.clone()))
            }
        }
    }
}
