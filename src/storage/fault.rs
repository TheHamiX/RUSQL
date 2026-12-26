//! Deterministic, per-instance fault injection around real I/O backends.
//!
//! Rules select a one-based call for an operation. The seed is diagnostic
//! metadata; no random behavior or process-global state is used. Cloned plans
//! share the same counters, rules, and ordered trace (including save handles).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};

use super::io::{write_all_at, IoBackend, SaveIo};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Operation {
    Read,
    Write,
    SyncAll,
    SyncData,
    SetLen,
    Len,
    CreateNew,
    PreservePermissions,
    Rename,
    RemoveFile,
    SyncDirectory,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FaultAction {
    Error(io::ErrorKind),
    /// Limit this transfer to at most this many bytes.
    Short(usize),
    Zero,
    /// Write only the first N bytes of the transfer into its target range,
    /// leave the rest of that range unchanged (zero-filled when extending the
    /// file), and report the full transfer as complete. Models a torn
    /// partial-sector write.
    Torn(usize),
    /// Report sync success without calling the underlying sync.
    DropSync,
    /// Defer the underlying sync until the next write, length change or sync
    /// call while still reporting success. Models a reordered fsync.
    ReorderSync,
}

#[derive(Debug)]
struct Rule {
    operation: Operation,
    call: usize,
    action: FaultAction,
}

#[derive(Debug)]
struct State {
    seed: u64,
    counters: BTreeMap<Operation, usize>,
    rules: Vec<Rule>,
    trace: Vec<(Operation, usize, Option<FaultAction>)>,
}

#[derive(Debug, Clone)]
pub struct FaultPlan(Arc<Mutex<State>>);

impl FaultPlan {
    pub fn new(seed: u64) -> Self {
        Self(Arc::new(Mutex::new(State {
            seed,
            counters: BTreeMap::new(),
            rules: Vec::new(),
            trace: Vec::new(),
        })))
    }
    /// Configure a future one-based operation call. Duplicate rules are
    /// rejected, as are byte-transfer actions on non-transfer operations.
    pub fn inject(&self, operation: Operation, call: usize, action: FaultAction) {
        assert!(call > 0, "fault calls are one-based");
        match &action {
            FaultAction::Error(_) => {}
            FaultAction::Short(_) | FaultAction::Zero => assert!(
                matches!(operation, Operation::Read | Operation::Write),
                "short/zero faults require read or write"
            ),
            FaultAction::Torn(_) => assert_eq!(
                operation,
                Operation::Write,
                "torn writes require a write operation"
            ),
            FaultAction::DropSync => assert!(
                matches!(
                    operation,
                    Operation::SyncAll | Operation::SyncData | Operation::SyncDirectory
                ),
                "dropped syncs require a sync operation"
            ),
            FaultAction::ReorderSync => assert!(
                matches!(operation, Operation::SyncAll | Operation::SyncData),
                "reordered syncs require a file sync operation"
            ),
        }
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        assert!(
            !state
                .rules
                .iter()
                .any(|r| r.operation == operation && r.call == call),
            "duplicate fault rule"
        );
        state.rules.push(Rule {
            operation,
            call,
            action,
        });
    }
    fn step(&self, operation: Operation) -> io::Result<Option<FaultAction>> {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let count = state.counters.entry(operation).or_default();
        *count += 1;
        let call = *count;
        let action = state
            .rules
            .iter()
            .find(|r| r.operation == operation && r.call == call)
            .map(|r| r.action.clone());
        state.trace.push((operation, call, action.clone()));
        if let Some(FaultAction::Error(kind)) = action {
            return Err(io::Error::new(
                kind,
                format!("injected {operation:?} call {call}"),
            ));
        }
        Ok(action)
    }
    /// Seed, configured schedule, and actual operation order. The trace records
    /// selected injection actions; real OS return values are not simulated.
    pub fn report(&self) -> String {
        let state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let mut report = format!("seed={}\n", state.seed);
        for rule in &state.rules {
            let _ = writeln!(
                report,
                "rule {:?} #{} {:?}",
                rule.operation, rule.call, rule.action
            );
        }
        for (index, (operation, call, action)) in state.trace.iter().enumerate() {
            let _ = writeln!(
                report,
                "event {} {operation:?} #{call} {action:?}",
                index + 1
            );
        }
        report
    }
}

#[derive(Debug)]
pub struct FaultIo<B> {
    inner: B,
    plan: FaultPlan,
    pending_sync: Option<Operation>,
}

impl<B> FaultIo<B> {
    pub fn new(inner: B, plan: FaultPlan) -> Self {
        Self {
            inner,
            plan,
            pending_sync: None,
        }
    }
    pub fn into_inner(self) -> B {
        self.inner
    }
}

impl<B: IoBackend> FaultIo<B> {
    fn flush_pending(&mut self) -> io::Result<()> {
        if let Some(operation) = self.pending_sync.take() {
            match operation {
                Operation::SyncData => self.inner.sync_data()?,
                _ => self.inner.sync_all()?,
            }
        }
        Ok(())
    }
}

impl<B: IoBackend> IoBackend for FaultIo<B> {
    fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> io::Result<usize> {
        let count = match self.plan.step(Operation::Read)? {
            Some(FaultAction::Short(n)) => n.min(buffer.len()),
            Some(FaultAction::Zero) => return Ok(0),
            _ => buffer.len(),
        };
        self.inner.read_at(offset, &mut buffer[..count])
    }
    fn write_at(&mut self, offset: u64, buffer: &[u8]) -> io::Result<usize> {
        self.flush_pending()?;
        match self.plan.step(Operation::Write)? {
            Some(FaultAction::Short(n)) => {
                let count = n.min(buffer.len());
                self.inner.write_at(offset, &buffer[..count])
            }
            Some(FaultAction::Zero) => Ok(0),
            Some(FaultAction::Torn(keep)) => {
                let keep = keep.min(buffer.len());
                if keep != 0 {
                    write_all_at(&mut self.inner, offset, &buffer[..keep])?;
                }
                let end = offset
                    .checked_add(buffer.len() as u64)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "write overflow"))?;
                if self.inner.len()? < end {
                    self.inner.set_len(end)?;
                }
                Ok(buffer.len())
            }
            _ => self.inner.write_at(offset, buffer),
        }
    }
    fn sync_all(&mut self) -> io::Result<()> {
        self.flush_pending()?;
        match self.plan.step(Operation::SyncAll)? {
            Some(FaultAction::DropSync) => Ok(()),
            Some(FaultAction::ReorderSync) => {
                self.pending_sync = Some(Operation::SyncAll);
                Ok(())
            }
            _ => self.inner.sync_all(),
        }
    }
    fn sync_data(&mut self) -> io::Result<()> {
        self.flush_pending()?;
        match self.plan.step(Operation::SyncData)? {
            Some(FaultAction::DropSync) => Ok(()),
            Some(FaultAction::ReorderSync) => {
                self.pending_sync = Some(Operation::SyncData);
                Ok(())
            }
            _ => self.inner.sync_data(),
        }
    }
    fn set_len(&mut self, len: u64) -> io::Result<()> {
        self.flush_pending()?;
        self.plan.step(Operation::SetLen)?;
        self.inner.set_len(len)
    }
    fn len(&mut self) -> io::Result<u64> {
        self.plan.step(Operation::Len)?;
        self.inner.len()
    }
}

#[derive(Debug)]
pub struct FaultSaveIo<S> {
    inner: S,
    plan: FaultPlan,
}

impl<S> FaultSaveIo<S> {
    pub fn new(inner: S, plan: FaultPlan) -> Self {
        Self { inner, plan }
    }
}

impl<S: SaveIo> SaveIo for FaultSaveIo<S> {
    type Handle = FaultIo<S::Handle>;
    fn create_new(&mut self, path: &Path) -> io::Result<Self::Handle> {
        self.plan.step(Operation::CreateNew)?;
        self.inner
            .create_new(path)
            .map(|file| FaultIo::new(file, self.plan.clone()))
    }
    fn preserve_permissions(&mut self, target: &Path, file: &mut Self::Handle) -> io::Result<()> {
        self.plan.step(Operation::PreservePermissions)?;
        self.inner.preserve_permissions(target, &mut file.inner)
    }
    fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        self.plan.step(Operation::Rename)?;
        self.inner.rename(from, to)
    }
    fn remove_file(&mut self, path: &Path) -> io::Result<()> {
        self.plan.step(Operation::RemoveFile)?;
        self.inner.remove_file(path)
    }
    fn sync_directory(&mut self, path: &Path) -> io::Result<()> {
        match self.plan.step(Operation::SyncDirectory)? {
            Some(FaultAction::DropSync) => Ok(()),
            _ => self.inner.sync_directory(path),
        }
    }
}
