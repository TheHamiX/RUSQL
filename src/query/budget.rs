//! Shared accounting for owned execution buffers. Source snapshots, parser
//! state, allocator metadata, and consumer-created copies are outside this
//! execution budget; operator/output/queue reservations share one limit.
use crate::{Error, Result};
use std::sync::{Arc, Mutex};

#[derive(Debug)]
struct State {
    limit: usize,
    used: usize,
    peak: usize,
}
#[derive(Clone, Debug)]
pub struct Budget(Arc<Mutex<State>>);
impl Budget {
    pub fn new(limit: usize) -> Self {
        Self(Arc::new(Mutex::new(State {
            limit,
            used: 0,
            peak: 0,
        })))
    }
    pub fn reserve(&self, bytes: usize) -> Result<Reservation> {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let next = state
            .used
            .checked_add(bytes)
            .filter(|&next| next <= state.limit)
            .ok_or_else(|| Error::new("query memory budget exceeded"))?;
        state.used = next;
        state.peak = state.peak.max(next);
        Ok(Reservation {
            budget: self.clone(),
            bytes,
        })
    }
    pub fn used(&self) -> usize {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).used
    }
    pub fn peak(&self) -> usize {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).peak
    }
}
#[derive(Debug)]
pub struct Reservation {
    budget: Budget,
    bytes: usize,
}
impl Reservation {
    pub fn bytes(&self) -> usize {
        self.bytes
    }
}
impl Drop for Reservation {
    fn drop(&mut self) {
        let mut state = self.budget.0.lock().unwrap_or_else(|e| e.into_inner());
        state.used -= self.bytes;
    }
}
