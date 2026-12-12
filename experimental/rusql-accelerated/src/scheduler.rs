use crate::{compare_i64_into, Comparison, Dispatch};
use rayon::prelude::*;
use rusql::query::{Batch, Budget, ColumnData, Cursor, CursorLimits, Reservation, MAX_BATCH_ROWS};
use rusql::{v2::disk::Snapshot, Error, Result, Value};
use std::collections::VecDeque;
use std::mem::size_of;

const MASK_WORDS: usize = MAX_BATCH_ROWS.div_ceil(64);
const MASK_BYTES: usize = MASK_WORDS * size_of::<u64>();

/// An infallible SQL comparison against an output column, ANDed in list order.
/// The operator uses Value::cmp for noninteger operands, with SQL NULL filtering.
#[derive(Clone, Debug)]
pub struct ComparisonFilter {
    pub column: usize,
    pub op: Comparison,
    pub value: Value,
}
#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub workers: usize,
    pub max_in_flight_batches: usize,
    /// Conservative upper bound on scheduler-owned batches, scratch and slots.
    /// The source cursor's transient row staging also uses its shared Budget.
    pub max_in_flight_bytes: usize,
    pub dispatch: Dispatch,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            workers: 2,
            max_in_flight_batches: 2,
            max_in_flight_bytes: 8 * 1024 * 1024,
            dispatch: Dispatch::Auto,
        }
    }
}

/// An ordered, fused streaming iterator over bounded parallel waves.
///
/// No background producer runs between `next` calls. A wave is pulled serially
/// from one immutable cursor, processed with a join barrier, then yielded in
/// source order. SQL's global WHERE/projection validation happens before workers
/// are started. Workers perform only infallible comparisons; source errors are
/// queued after preceding batches, once. Arithmetic and reductions stay scalar.
pub struct ParallelCursor {
    source: Cursor,
    filters: Vec<ComparisonFilter>,
    config: Config,
    pool: rayon::ThreadPool,
    ready: VecDeque<Batch>,
    terminal_error: Option<Error>,
    source_done: bool,
    capacity: usize,
    slot_bytes: usize,
    workspace: Option<Reservation>,
}
impl ParallelCursor {
    pub fn from_snapshot(
        snapshot: &Snapshot,
        sql: &str,
        limits: CursorLimits,
        filters: Vec<ComparisonFilter>,
        config: Config,
    ) -> rusql::DatabaseResult<Self> {
        let source = snapshot.query_cursor(sql, limits)?;
        Ok(Self::new(source, filters, config)?)
    }
    pub fn new(source: Cursor, filters: Vec<ComparisonFilter>, config: Config) -> Result<Self> {
        if config.workers == 0 || config.max_in_flight_batches == 0 {
            return Err(Error::new(
                "parallel worker and batch limits must be positive",
            ));
        }
        if filters
            .iter()
            .any(|filter| filter.column >= source.columns().len())
        {
            return Err(Error::new("comparison column out of range"));
        }
        let slot_bytes = Self::slot_reservation_bytes(source.limits())?;
        let capacity = config
            .max_in_flight_batches
            .min(config.max_in_flight_bytes / slot_bytes);
        if capacity == 0 {
            return Err(Error::new(
                "parallel in-flight byte limit cannot hold one batch",
            ));
        }
        // Reserve the complete wave's scratch and queue metadata BEFORE any
        // allocations or source pulls. Batch payloads carry their own core
        // Budget reservations, so moving a batch never duplicates that charge.
        let scratch = source
            .limits()
            .batch_bytes
            .checked_add(MASK_BYTES + size_of::<Batch>())
            .and_then(|bytes| bytes.checked_mul(capacity))
            .ok_or_else(|| Error::new("parallel reservation overflow"))?;
        let workspace = source.budget().reserve(scratch)?;
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(config.workers.min(capacity))
            .build()
            .map_err(|error| Error::new(format!("parallel worker pool: {error}")))?;
        Ok(Self {
            source,
            filters,
            config,
            pool,
            ready: VecDeque::with_capacity(capacity),
            terminal_error: None,
            source_done: false,
            capacity,
            slot_bytes,
            workspace: Some(workspace),
        })
    }
    /// Per-slot batch payload (core conservatively reserves twice batch_bytes),
    /// one materialized row scratch allowance, bitmap and queue object slot.
    pub fn slot_reservation_bytes(limits: CursorLimits) -> Result<usize> {
        limits
            .batch_bytes
            .checked_mul(3)
            .and_then(|bytes| bytes.checked_add(MASK_BYTES + size_of::<Batch>()))
            .ok_or_else(|| Error::new("parallel reservation overflow"))
    }
    pub fn budget(&self) -> &Budget {
        self.source.budget()
    }
    pub fn columns(&self) -> &[String] {
        self.source.columns()
    }
    pub fn schema_version(&self) -> u64 {
        self.source.schema_version()
    }
    pub fn capacity(&self) -> usize {
        self.capacity
    }
    pub fn in_flight_batches(&self) -> usize {
        self.ready.len()
    }
    pub fn in_flight_reserved_bytes(&self) -> usize {
        // Workspace is held for every slot, even after some outputs are yielded.
        self.workspace.as_ref().map_or(0, Reservation::bytes)
            + self
                .ready
                .iter()
                .map(|batch| batch.bytes() * 2)
                .sum::<usize>()
    }
    pub fn cancel(&mut self) {
        self.source.cancel();
        self.ready.clear();
        // Free queue allocation before releasing its charge.
        self.ready.shrink_to_fit();
        self.workspace = None;
        self.terminal_error = None;
        self.source_done = true;
    }
    fn fill_wave(&mut self) {
        for _ in 0..self.capacity {
            match self.source.next() {
                Some(Ok(batch)) => self.ready.push_back(batch),
                Some(Err(error)) => {
                    self.terminal_error = Some(error);
                    self.source_done = true;
                    break;
                }
                None => {
                    self.source_done = true;
                    break;
                }
            }
        }
        let filters = &self.filters;
        let dispatch = self.config.dispatch;
        // Indexed mutable iteration keeps slots and ordinals in encounter order.
        // No worker can fail or reserve memory: there is no racing error winner.
        self.pool.install(|| {
            self.ready.par_iter_mut().for_each(|batch| {
                for filter in filters {
                    apply_filter(batch, filter, dispatch);
                }
            });
        });
        debug_assert!(self.ready.len() * self.slot_bytes <= self.config.max_in_flight_bytes);
    }
}
impl Iterator for ParallelCursor {
    type Item = Result<Batch>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.ready.is_empty() && !self.source_done {
            self.fill_wave();
        }
        if let Some(batch) = self.ready.pop_front() {
            return Some(Ok(batch));
        }
        let error = self.terminal_error.take();
        self.cancel();
        error.map(Err)
    }
}
impl std::iter::FusedIterator for ParallelCursor {}

fn apply_filter(batch: &mut Batch, filter: &ComparisonFilter, dispatch: Dispatch) {
    let mut mask = [0u64; MASK_WORDS];
    if let (ColumnData::Integer(values), Value::Integer(rhs)) =
        (&batch.columns()[filter.column].data, &filter.value)
    {
        compare_i64_into(
            values,
            batch.columns()[filter.column].null_mask(),
            *rhs,
            filter.op,
            dispatch,
            &mut mask,
        )
        .expect("core Batch guarantees bounded well-formed columns");
    } else if !filter.value.is_null() {
        // Only one Row is materialized at a time; its bytes are covered by the
        // pre-reserved per-slot batch_bytes scratch allowance. Value::cmp is the
        // exact scalar SQL comparison (NaN, signed zero, integer/real, BLOB).
        for logical in 0..batch.len() {
            let physical = batch.selection()[logical] as usize;
            let row = batch.row(logical);
            let value = &row[filter.column];
            if !value.is_null() && filter.op.test_ordering(value.cmp(&filter.value)) {
                mask[physical / 64] |= 1 << (physical % 64);
            }
        }
    }
    batch.retain_selected(|physical| mask[physical / 64] & (1 << (physical % 64)) != 0);
}
