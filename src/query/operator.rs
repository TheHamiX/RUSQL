//! An owned bounded queue; each queued Batch retains its own payload charge.
use super::{Batch, Budget, Reservation};
use crate::{Error, Result};
use std::collections::VecDeque;
pub struct BatchQueue {
    entries: VecDeque<Batch>,
    max: usize,
    _slots: Reservation,
}
impl BatchQueue {
    pub fn new(max: usize, budget: &Budget) -> Result<Self> {
        let bytes = max
            .checked_mul(std::mem::size_of::<Batch>())
            .ok_or_else(|| Error::new("queue size overflow"))?;
        let slots = budget.reserve(bytes)?;
        Ok(Self {
            entries: VecDeque::with_capacity(max),
            max,
            _slots: slots,
        })
    }
    pub fn push(&mut self, batch: Batch) -> Result<()> {
        if self.entries.len() == self.max {
            return Err(Error::new("batch queue full"));
        }
        self.entries.push_back(batch);
        Ok(())
    }
    pub fn pop(&mut self) -> Option<Batch> {
        self.entries.pop_front()
    }
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}
