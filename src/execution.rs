//! Per-statement work and result bounds, plus cooperative cancellation.
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::{Error, Result};

/// A handle that may be shared with another thread to interrupt execution.
/// Cancellation remains set until reset, including between statements.
#[derive(Clone, Debug, Default)]
pub struct CancellationToken {
    flag: Arc<AtomicBool>,
    deadline: Option<std::time::Instant>,
}

impl CancellationToken {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::Relaxed);
    }
    pub fn reset(&self) {
        self.flag.store(false, Ordering::Relaxed);
    }
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Relaxed)
            || self
                .deadline
                .is_some_and(|deadline| std::time::Instant::now() >= deadline)
    }
    pub(crate) fn set_deadline(&mut self, deadline: std::time::Instant) {
        self.deadline = Some(deadline);
    }
}

/// Bounds independent from SELECT source budgets. Bytes count value payloads,
/// not allocator overhead. A work unit is an evaluated expression or visited
/// source/join row, so this is a deterministic work ceiling, not a time limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExecutionLimits {
    pub max_output_rows: usize,
    pub max_output_bytes: usize,
    pub max_work_steps: u64,
}

impl Default for ExecutionLimits {
    fn default() -> Self {
        Self {
            max_output_rows: 100_000,
            max_output_bytes: 64 * 1024 * 1024,
            max_work_steps: 100_000_000,
        }
    }
}

/// Durability policy exposed as `PRAGMA synchronous`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum SyncMode {
    Off,
    Normal,
    #[default]
    Full,
}
impl SyncMode {
    pub(crate) fn code(self) -> i64 {
        match self {
            Self::Off => 0,
            Self::Normal => 1,
            Self::Full => 2,
        }
    }
}

/// Connection-local PRAGMA settings threaded through execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PragmaSettings {
    pub foreign_keys: bool,
    pub case_sensitive_like: bool,
    pub busy_timeout_ms: u64,
    pub synchronous: SyncMode,
}

impl Default for PragmaSettings {
    fn default() -> Self {
        Self {
            foreign_keys: true,
            case_sensitive_like: false,
            busy_timeout_ms: 0,
            synchronous: SyncMode::Full,
        }
    }
}

pub(crate) struct ExecutionControl {
    pub(crate) limits: ExecutionLimits,
    pub(crate) defer_constraints: bool,
    pragmas: Cell<PragmaSettings>,
    token: CancellationToken,
    remaining: Cell<u64>,
    partial_statement: Cell<bool>,
    rollback_transaction: Cell<bool>,
}

impl ExecutionControl {
    pub(crate) fn cancellation(&self) -> CancellationToken {
        self.token.clone()
    }
    pub(crate) fn new(limits: ExecutionLimits, token: CancellationToken) -> Self {
        Self {
            limits,
            defer_constraints: false,
            pragmas: Cell::new(PragmaSettings::default()),
            token,
            remaining: Cell::new(limits.max_work_steps),
            partial_statement: Cell::new(false),
            rollback_transaction: Cell::new(false),
        }
    }
    pub(crate) fn pragmas(&self) -> PragmaSettings {
        self.pragmas.get()
    }
    pub(crate) fn set_pragmas(&self, pragmas: PragmaSettings) {
        self.pragmas.set(pragmas);
    }
    pub(crate) fn flag_partial_statement(&self) {
        self.partial_statement.set(true);
    }
    pub(crate) fn partial_statement(&self) -> bool {
        self.partial_statement.get()
    }
    pub(crate) fn flag_rollback_transaction(&self) {
        self.rollback_transaction.set(true);
    }
    pub(crate) fn rollback_transaction(&self) -> bool {
        self.rollback_transaction.get()
    }
    pub(crate) fn step(&self, count: u64) -> Result<()> {
        if self.token.is_cancelled() {
            return Err(Error::new("execution cancelled"));
        }
        let next = self
            .remaining
            .get()
            .checked_sub(count)
            .ok_or_else(|| Error::new("execution work limit exceeded"))?;
        self.remaining.set(next);
        Ok(())
    }
    /// Work units consumed by this control since it was created.
    pub(crate) fn used_steps(&self) -> u64 {
        self.limits
            .max_work_steps
            .saturating_sub(self.remaining.get())
    }
}

impl ExecutionLimits {
    pub(crate) fn check_rows(&self, count: usize, stage: &str) -> Result<()> {
        if count > self.max_output_rows {
            return Err(Error::new(format!("{stage} row limit exceeded")));
        }
        Ok(())
    }
    pub(crate) fn charge_bytes(&self, used: &mut usize, bytes: usize, stage: &str) -> Result<()> {
        *used = used
            .checked_add(bytes)
            .ok_or_else(|| Error::new(format!("{stage} byte limit exceeded")))?;
        if *used > self.max_output_bytes {
            return Err(Error::new(format!("{stage} byte limit exceeded")));
        }
        Ok(())
    }
}
