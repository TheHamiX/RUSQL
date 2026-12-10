//! Epoch-protected, immutable mapping-directory delta index.
//!
//! This split-only Bw-Tree experiment atomically publishes an entire mapping directory.
//! Parent separators and child contents therefore become visible in the same CAS. It
//! deliberately trades per-page write scalability for simple linearizable snapshots.
//! It is an in-memory ordered map, not a transactional or durable database access path.
#![deny(unsafe_op_in_unsafe_fn)]

use crossbeam_epoch::{self as epoch, Atomic, Owned};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::RangeBounds;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use rusql::storage::wal::{CommitReceipt, DurableLog, Observer, StorageError, StorageErrorKind};

/// A mutation in an atomic mapping-directory batch.
///
/// All operations in one batch are evaluated in order and become visible at
/// one directory CAS. Readers therefore observe either the directory before
/// the batch or the directory after the complete batch; they never observe a
/// prefix of the operation list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BatchOp<K, V> {
    Insert { key: K, value: V },
    Remove { key: K },
}

#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub leaf_capacity: usize,
    /// Empty split leaves remain mapped, up to this hard limit.
    pub max_pages: usize,
    /// Cap on epoch-retired inline directory bytes (excluding snapshot/page data).
    pub max_retired_directory_bytes: usize,
    pub max_delta_chain: usize,
    /// Bound on inline delta bytes; generic keys/values may own additional heap memory.
    pub max_delta_bytes: usize,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            leaf_capacity: 128,
            max_pages: 65_536,
            max_retired_directory_bytes: 64 * 1024 * 1024,
            max_delta_chain: 16,
            max_delta_bytes: 4096,
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    InvalidConfig,
    GenerationExhausted,
    Backpressure,
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for Error {}

#[derive(Clone)]
struct Delta<K, V> {
    key: K,
    value: Option<V>,
}
#[derive(Clone)]
struct Page<K, V> {
    id: u64,
    generation: u64,
    base: BTreeMap<K, V>,
    // Oldest to newest. Consolidation discards superseded values and tombstones.
    deltas: Vec<Delta<K, V>>,
}
impl<K: Ord + Clone, V: Clone> Page<K, V> {
    fn materialize(&self) -> BTreeMap<K, V> {
        let mut rows = self.base.clone();
        for delta in &self.deltas {
            match &delta.value {
                Some(v) => {
                    rows.insert(delta.key.clone(), v.clone());
                }
                None => {
                    rows.remove(&delta.key);
                }
            }
        }
        rows
    }
    fn get(&self, key: &K) -> Option<V> {
        self.deltas
            .iter()
            .rev()
            .find(|d| &d.key == key)
            .map_or_else(|| self.base.get(key).cloned(), |d| d.value.clone())
    }
}
struct Slot<K, V> {
    lower: Option<K>,
    page: Arc<Page<K, V>>,
}
impl<K: Clone, V> Clone for Slot<K, V> {
    fn clone(&self) -> Self {
        Self {
            lower: self.lower.clone(),
            page: self.page.clone(),
        }
    }
}
#[derive(Clone)]
struct Directory<K, V> {
    generation: u64,
    next_page: u64,
    slots: Vec<Slot<K, V>>,
}
impl<K: Ord, V> Directory<K, V> {
    fn route(&self, key: &K) -> usize {
        self.slots
            .partition_point(|s| s.lower.as_ref().is_none_or(|lower| lower <= key))
            - 1
    }
}
struct Published<K, V> {
    directory: Arc<Directory<K, V>>,
    retired: Arc<AtomicUsize>,
    retired_size: AtomicUsize,
}
impl<K, V> Drop for Published<K, V> {
    fn drop(&mut self) {
        self.retired
            .fetch_sub(self.retired_size.load(Ordering::Relaxed), Ordering::Relaxed);
    }
}

/// Concurrent map with linearization at the mapping-directory CAS.
/// Publication loops are lock-free assuming the allocator/epoch implementation is;
/// allocation, cloning and reclamation are not promised lock-free.
pub struct BwTree<K: Send + Sync + 'static, V: Send + Sync + 'static> {
    head: Atomic<Published<K, V>>,
    config: Config,
    retired: Arc<AtomicUsize>,
    retries: AtomicUsize,
}
#[derive(Clone, Copy, Debug)]
pub struct Stats {
    pub generation: u64,
    pub pages: usize,
    pub max_delta_chain: usize,
    pub cas_retries: usize,
    /// Approximate inline directory bytes waiting for epoch collection. Shared page
    /// allocations and snapshots are excluded; this is not a resident-memory bound.
    pub retired_directory_bytes: usize,
}
/// Owned cut of one immutable mapping generation; no epoch pin survives this API.
pub struct Snapshot<K, V> {
    directory: Arc<Directory<K, V>>,
}
impl<K: Ord + Clone, V: Clone> Snapshot<K, V> {
    pub fn range<R: RangeBounds<K>>(&self, bounds: R) -> Vec<(K, V)> {
        let mut rows = Vec::new();
        for slot in &self.directory.slots {
            rows.extend(
                slot.page
                    .materialize()
                    .range((bounds.start_bound(), bounds.end_bound()))
                    .map(|(k, v)| (k.clone(), v.clone())),
            );
        }
        rows
    }
    pub fn len(&self) -> usize {
        self.directory
            .slots
            .iter()
            .map(|s| s.page.materialize().len())
            .sum()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn generation(&self) -> u64 {
        self.directory.generation
    }
    pub fn get(&self, key: &K) -> Option<V> {
        self.directory.slots[self.directory.route(key)]
            .page
            .get(key)
    }
}
impl<K: Ord + Clone + Send + Sync + 'static, V: Clone + Send + Sync + 'static> BwTree<K, V> {
    pub fn new(config: Config) -> Result<Self, Error> {
        if config.max_pages == 0
            || config.max_retired_directory_bytes == 0
            || config.leaf_capacity < 2
            || config.max_delta_chain == 0
            || config.max_delta_bytes < std::mem::size_of::<Delta<K, V>>().max(1)
        {
            return Err(Error::InvalidConfig);
        }
        let directory = Arc::new(Directory {
            generation: 0,
            next_page: 1,
            slots: vec![Slot {
                lower: None,
                page: Arc::new(Page {
                    id: 0,
                    generation: 0,
                    base: BTreeMap::new(),
                    deltas: Vec::new(),
                }),
            }],
        });
        let retired = Arc::new(AtomicUsize::new(0));
        Ok(Self {
            head: Atomic::new(Published {
                directory,
                retired: retired.clone(),
                retired_size: AtomicUsize::new(0),
            }),
            config,
            retired,
            retries: AtomicUsize::new(0),
        })
    }
    pub fn snapshot(&self) -> Snapshot<K, V> {
        let guard = epoch::pin();
        let shared = self.head.load(Ordering::Acquire, &guard);
        // SAFETY: head is initialized non-null and never cleared while self is live.
        // The epoch guard prevents reclamation during the Arc increment. Only the
        // owned Arc leaves this scope, never the Shared pointer or its reference.
        let directory = unsafe { shared.deref() }.directory.clone();
        Snapshot { directory }
    }
    pub fn get(&self, key: &K) -> Option<V> {
        self.snapshot().get(key)
    }
    pub fn insert(&self, key: K, value: V) -> Result<Option<V>, Error> {
        self.mutate(key, Some(value))
    }
    pub fn remove(&self, key: &K) -> Result<Option<V>, Error> {
        self.mutate(key.clone(), None)
    }
    /// Apply several mutations with one immutable-directory publication.
    ///
    /// The current pages are materialized into a private ordered map, the
    /// operations are applied in caller order, and a fresh page directory is
    /// built before the CAS. This intentionally trades extra copy work for a
    /// simple all-or-nothing visibility guarantee. Returned values are the
    /// values observed immediately before each operation in the batch.
    pub fn apply_batch<I>(&self, operations: I) -> Result<Vec<Option<V>>, Error>
    where
        I: IntoIterator<Item = BatchOp<K, V>>,
    {
        let operations: Vec<BatchOp<K, V>> = operations.into_iter().collect();
        if operations.is_empty() {
            return Ok(Vec::new());
        }
        loop {
            let snapshot = self.snapshot();
            let before = &snapshot.directory;
            let mut rows = BTreeMap::new();
            for slot in &before.slots {
                rows.extend(slot.page.materialize());
            }
            let mut old_values = Vec::with_capacity(operations.len());
            for operation in &operations {
                match operation {
                    BatchOp::Insert { key, value } => {
                        old_values.push(rows.insert(key.clone(), value.clone()));
                    }
                    BatchOp::Remove { key } => old_values.push(rows.remove(key)),
                }
            }

            let page_count = rows.len().div_ceil(self.config.leaf_capacity).max(1);
            if page_count > self.config.max_pages {
                return Err(Error::Backpressure);
            }
            let generation = before
                .generation
                .checked_add(1)
                .ok_or(Error::GenerationExhausted)?;
            let mut next_page = before.next_page;
            let mut slots = Vec::with_capacity(page_count);
            let mut chunk = rows.into_iter();
            for page_index in 0..page_count {
                let mut base = BTreeMap::new();
                for _ in 0..self.config.leaf_capacity {
                    let Some((key, value)) = chunk.next() else {
                        break;
                    };
                    base.insert(key, value);
                }
                let id = next_page;
                next_page = next_page.checked_add(1).ok_or(Error::GenerationExhausted)?;
                let lower = if page_index == 0 {
                    None
                } else {
                    base.keys().next().cloned()
                };
                slots.push(Slot {
                    lower,
                    page: Arc::new(Page {
                        id,
                        generation,
                        base,
                        deltas: Vec::new(),
                    }),
                });
            }
            let after = Directory {
                generation,
                next_page,
                slots,
            };
            let new = Owned::new(Published {
                directory: Arc::new(after),
                retired: self.retired.clone(),
                retired_size: AtomicUsize::new(0),
            });
            let guard = epoch::pin();
            let current = self.head.load(Ordering::Acquire, &guard);
            // The Arc identity is the immutable generation's compare key.
            if !Arc::ptr_eq(&unsafe { current.deref() }.directory, before) {
                self.retries.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            let bytes = std::mem::size_of::<Published<K, V>>()
                + std::mem::size_of::<Directory<K, V>>()
                + before.slots.capacity() * std::mem::size_of::<Slot<K, V>>();
            let mut reserved = self.retired.load(Ordering::Acquire);
            loop {
                let Some(next) = reserved
                    .checked_add(bytes)
                    .filter(|n| *n <= self.config.max_retired_directory_bytes)
                else {
                    guard.flush();
                    return Err(Error::Backpressure);
                };
                match self.retired.compare_exchange_weak(
                    reserved,
                    next,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => break,
                    Err(current) => reserved = current,
                }
            }
            match self.head.compare_exchange(
                current,
                new,
                Ordering::AcqRel,
                Ordering::Acquire,
                &guard,
            ) {
                Ok(_) => {
                    unsafe { current.deref() }
                        .retired_size
                        .store(bytes, Ordering::Relaxed);
                    unsafe { guard.defer_destroy(current) };
                    guard.flush();
                    return Ok(old_values);
                }
                Err(error) => {
                    self.retired.fetch_sub(bytes, Ordering::AcqRel);
                    self.retries.fetch_add(1, Ordering::Relaxed);
                    let failed = error.new;
                    drop(guard);
                    drop(failed);
                }
            }
        }
    }
    fn mutate(&self, key: K, value: Option<V>) -> Result<Option<V>, Error> {
        loop {
            // Copy/compare user data outside epoch protection, so a slow Clone/Ord
            // implementation does not pin the epoch and delay reclamation.
            let snapshot = self.snapshot();
            let before = &snapshot.directory;
            let index = before.route(&key);
            let old = before.slots[index].page.get(&key);
            let mut after = (**before).clone();
            after.generation = after
                .generation
                .checked_add(1)
                .ok_or(Error::GenerationExhausted)?;
            let mut page = (*after.slots[index].page).clone();
            page.generation = page
                .generation
                .checked_add(1)
                .ok_or(Error::GenerationExhausted)?;
            page.deltas.push(Delta {
                key: key.clone(),
                value: value.clone(),
            });
            let rows = page.materialize();
            let delta_bytes = page
                .deltas
                .capacity()
                .saturating_mul(std::mem::size_of::<Delta<K, V>>().max(1));
            if page.deltas.len() >= self.config.max_delta_chain
                || delta_bytes >= self.config.max_delta_bytes
                || rows.len() > self.config.leaf_capacity
            {
                page.base = rows;
                // Release the allocation as well as initialized entries; Vec's
                // geometric spare capacity also counts against inline bytes.
                page.deltas = Vec::new();
            }
            if page.base.len() > self.config.leaf_capacity {
                if after.slots.len() >= self.config.max_pages {
                    return Err(Error::Backpressure);
                }
                let separator = page
                    .base
                    .keys()
                    .nth(page.base.len() / 2)
                    .expect("nonempty split")
                    .clone();
                let right_rows = page.base.split_off(&separator);
                let right_id = after.next_page;
                after.next_page = right_id.checked_add(1).ok_or(Error::GenerationExhausted)?;
                let right = Page {
                    id: right_id,
                    generation: 0,
                    base: right_rows,
                    deltas: Vec::new(),
                };
                after.slots.insert(
                    index + 1,
                    Slot {
                        lower: Some(separator),
                        page: Arc::new(right),
                    },
                );
            }
            after.slots[index].page = Arc::new(page);
            let new = Owned::new(Published {
                directory: Arc::new(after),
                retired: self.retired.clone(),
                retired_size: AtomicUsize::new(0),
            });
            let guard = epoch::pin();
            let current = self.head.load(Ordering::Acquire, &guard);
            // SAFETY: same initialized-head/guard invariant as snapshot. Arc pointer
            // identity compares the exact immutable generation, not user values.
            if !Arc::ptr_eq(&unsafe { current.deref() }.directory, before) {
                self.retries.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            let bytes = std::mem::size_of::<Published<K, V>>()
                + std::mem::size_of::<Directory<K, V>>()
                + before.slots.capacity() * std::mem::size_of::<Slot<K, V>>();
            let mut reserved = self.retired.load(Ordering::Acquire);
            loop {
                let Some(next) = reserved
                    .checked_add(bytes)
                    .filter(|n| *n <= self.config.max_retired_directory_bytes)
                else {
                    guard.flush();
                    return Err(Error::Backpressure);
                };
                match self.retired.compare_exchange_weak(
                    reserved,
                    next,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => break,
                    Err(current) => reserved = current,
                }
            }
            match self.head.compare_exchange(
                current,
                new,
                Ordering::AcqRel,
                Ordering::Acquire,
                &guard,
            ) {
                Ok(_) => {
                    // SAFETY: current remains protected by this guard, and only
                    // this successful remover writes its atomic retirement size.
                    unsafe { current.deref() }
                        .retired_size
                        .store(bytes, Ordering::Relaxed);
                    // SAFETY: successful CAS removes the sole published owner of
                    // this allocation. Other readers only access it under a guard.
                    // No other writer can retire it. Defer destruction after all
                    // currently pinned readers have left their epochs.
                    unsafe {
                        guard.defer_destroy(current);
                    }
                    guard.flush();
                    return Ok(old);
                }
                Err(error) => {
                    self.retired.fetch_sub(bytes, Ordering::AcqRel);
                    self.retries.fetch_add(1, Ordering::Relaxed);
                    // User-owned key/value Drop runs after unpinning.
                    let failed = error.new;
                    drop(guard);
                    drop(failed);
                }
            }
        }
    }
    /// Request epoch collection without retaining a guard. Reclamation is
    /// asynchronous and can be delayed by other threads pinned in the collector.
    pub fn collect_garbage(&self) {
        let guard = epoch::pin();
        guard.flush();
    }
    pub fn stats(&self) -> Stats {
        let snap = self.snapshot();
        Stats {
            generation: snap.directory.generation,
            pages: snap.directory.slots.len(),
            max_delta_chain: snap
                .directory
                .slots
                .iter()
                .map(|s| s.page.deltas.len())
                .max()
                .unwrap_or(0),
            cas_retries: self.retries.load(Ordering::Relaxed),
            retired_directory_bytes: self.retired.load(Ordering::Relaxed),
        }
    }
    /// Physical mapping identities for diagnostics; page IDs are never reused.
    pub fn page_generations(&self) -> Vec<(u64, u64)> {
        self.snapshot()
            .directory
            .slots
            .iter()
            .map(|s| (s.page.id, s.page.generation))
            .collect()
    }
}
impl<K: Send + Sync + 'static, V: Send + Sync + 'static> Drop for BwTree<K, V> {
    fn drop(&mut self) {
        // SAFETY: &mut self establishes exclusive access; no safe API can retain
        // a reference to the tree. Snapshots own independent Arcs. The current
        // allocation was never retired, and is destroyed exactly once here.
        unsafe {
            drop(
                self.head
                    .load(Ordering::Relaxed, epoch::unprotected())
                    .into_owned(),
            );
        }
    }
}

const BATCH_MAGIC: &[u8; 5] = b"BWBT1";
const CHECKPOINT_MAGIC: &[u8; 5] = b"BWCP1";

/// Errors returned by [`DurableIndex`].
#[derive(Debug)]
pub enum DurableError {
    Storage(StorageError),
    Index(Error),
    Corrupt(String),
    /// The WAL crossed an acknowledgement boundary, but the in-memory apply
    /// could not be proven. Reopen/replay before attempting another write.
    OutcomeUnknown,
    /// A prior write or checkpoint became uncertain. The instance is fenced
    /// until a fresh [`DurableIndex::open`] performs recovery.
    Fenced,
}
impl std::fmt::Display for DurableError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Storage(e) => write!(f, "{e}"),
            Self::Index(e) => write!(f, "{e}"),
            Self::Corrupt(e) => write!(f, "corrupt durable index: {e}"),
            Self::OutcomeUnknown => f.write_str("durable outcome is unknown; reopen required"),
            Self::Fenced => f.write_str("durable index is fenced; reopen required"),
        }
    }
}
impl std::error::Error for DurableError {}
impl From<StorageError> for DurableError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}
impl From<Error> for DurableError {
    fn from(error: Error) -> Self {
        Self::Index(error)
    }
}

/// A bounded serialized WAL owner around a byte-key/value [`BwTree`].
///
/// Writes append one length-delimited batch to the core `DurableLog`, wait for
/// its commit receipt, then publish one in-memory batch CAS while holding the
/// owner mutex. Recovery applies a checkpoint followed by committed batches;
/// this gives deterministic reopen state and keeps all writes ordered.
pub struct DurableIndex {
    tree: BwTree<Vec<u8>, Vec<u8>>,
    log: Mutex<DurableLog>,
    next_tx: AtomicU64,
    fenced: AtomicBool,
}
type ByteBatch = Vec<BatchOp<Vec<u8>, Vec<u8>>>;
impl DurableIndex {
    pub fn open(
        path: &Path,
        config: Config,
        max_payload_bytes: usize,
    ) -> Result<Self, DurableError> {
        let (log, recovery) = DurableLog::open(path, max_payload_bytes)?;
        let tree = BwTree::new(config)?;
        if let Some(payload) = recovery.checkpoint {
            let operations = decode_checkpoint(&payload)?;
            tree.apply_batch(operations)?;
        }
        let mut next_tx = 1u64;
        for record in recovery.commits {
            let operations = decode_batch(&record.payload)?;
            tree.apply_batch(operations)?;
            next_tx = next_tx.max(record.tx_id.saturating_add(1));
        }
        Ok(Self {
            tree,
            log: Mutex::new(log),
            next_tx: AtomicU64::new(next_tx),
            fenced: AtomicBool::new(false),
        })
    }

    pub fn get(&self, key: &[u8]) -> Option<Vec<u8>> {
        self.tree.get(&key.to_vec())
    }
    pub fn snapshot(&self) -> Snapshot<Vec<u8>, Vec<u8>> {
        self.tree.snapshot()
    }
    pub fn commit_seq(&self) -> u64 {
        self.log
            .lock()
            .expect("durable log mutex poisoned")
            .last_commit_seq()
    }
    pub fn durable_lsn(&self) -> u64 {
        self.log
            .lock()
            .expect("durable log mutex poisoned")
            .durable_lsn()
    }
    pub fn is_fenced(&self) -> bool {
        self.fenced.load(Ordering::Acquire)
    }
    pub fn database_id(&self) -> [u8; 16] {
        self.log
            .lock()
            .expect("durable log mutex poisoned")
            .database_id()
    }
    pub fn set_observer(&self, observer: Option<Observer>) {
        self.log
            .lock()
            .expect("durable log mutex poisoned")
            .set_observer(observer);
    }

    /// Append and apply one serialized batch. A `NotCommitted` error leaves
    /// the map untouched and can be retried; an `OutcomeUnknown` fences the
    /// owner because the bytes may already be durable.
    pub fn apply_batch(
        &self,
        operations: &[BatchOp<Vec<u8>, Vec<u8>>],
    ) -> Result<CommitReceipt, DurableError> {
        if self.fenced.load(Ordering::Acquire) {
            return Err(DurableError::Fenced);
        }
        let payload = encode_batch(operations).map_err(DurableError::Corrupt)?;
        #[cfg(test)]
        tests::before_owner_lock();
        let mut log = self.log.lock().expect("durable log mutex poisoned");
        // The fast check above can race an earlier owner that fences while this
        // operation waits. The owner lock orders every write and checkpoint.
        if self.fenced.load(Ordering::Acquire) {
            return Err(DurableError::Fenced);
        }
        if log.is_poisoned() {
            self.fenced.store(true, Ordering::Release);
            return Err(DurableError::OutcomeUnknown);
        }
        self.validate_batch_capacity(operations)?;
        let tx_id = self.next_tx.fetch_add(1, Ordering::Relaxed);
        let receipt = match log.append(tx_id, &payload) {
            Ok(receipt) => receipt,
            Err(error) => {
                if error.kind == StorageErrorKind::OutcomeUnknown || log.is_poisoned() {
                    self.fenced.store(true, Ordering::Release);
                }
                return Err(DurableError::Storage(error));
            }
        };
        if self.tree.apply_batch(operations.to_vec()).is_err() {
            // Append already returned a durable receipt. Never describe a
            // publication failure as a rejected/uncommitted index operation.
            self.fenced.store(true, Ordering::Release);
            return Err(DurableError::OutcomeUnknown);
        }
        Ok(receipt)
    }

    // Called only under the owner mutex. No external API can mutate this tree,
    // so generation/page capacity cannot change before publication, and EBR
    // retirement bytes can only decrease. Check the final key set, rather than
    // rejecting a temporary insert later removed in the same atomic batch.
    fn validate_batch_capacity(
        &self,
        operations: &[BatchOp<Vec<u8>, Vec<u8>>],
    ) -> Result<(), Error> {
        if operations.is_empty() {
            return Ok(());
        }
        let snapshot = self.tree.snapshot();
        let before = &snapshot.directory;
        let mut keys: BTreeSet<Vec<u8>> =
            snapshot.range(..).into_iter().map(|(key, _)| key).collect();
        for operation in operations {
            match operation {
                BatchOp::Insert { key, .. } => {
                    keys.insert(key.clone());
                }
                BatchOp::Remove { key } => {
                    keys.remove(key);
                }
            }
        }
        let pages = keys.len().div_ceil(self.tree.config.leaf_capacity).max(1);
        if pages > self.tree.config.max_pages {
            return Err(Error::Backpressure);
        }
        before
            .generation
            .checked_add(1)
            .ok_or(Error::GenerationExhausted)?;
        let pages = u64::try_from(pages).map_err(|_| Error::GenerationExhausted)?;
        before
            .next_page
            .checked_add(pages)
            .ok_or(Error::GenerationExhausted)?;
        let retiring = std::mem::size_of::<Published<Vec<u8>, Vec<u8>>>()
            + std::mem::size_of::<Directory<Vec<u8>, Vec<u8>>>()
            + before.slots.capacity() * std::mem::size_of::<Slot<Vec<u8>, Vec<u8>>>();
        self.tree
            .retired
            .load(Ordering::Acquire)
            .checked_add(retiring)
            .filter(|bytes| *bytes <= self.tree.config.max_retired_directory_bytes)
            .ok_or(Error::Backpressure)?;
        Ok(())
    }

    /// Replace the WAL with a bounded checkpoint of the current immutable map.
    pub fn checkpoint(&self) -> Result<(), DurableError> {
        if self.fenced.load(Ordering::Acquire) {
            return Err(DurableError::Fenced);
        }
        #[cfg(test)]
        tests::before_owner_lock();
        let mut log = self.log.lock().expect("durable log mutex poisoned");
        if self.fenced.load(Ordering::Acquire) {
            return Err(DurableError::Fenced);
        }
        // Snapshot and the WAL sequence it covers must be captured by the same
        // owner. Otherwise a waiting checkpoint can rotate away a newer commit.
        let payload =
            encode_checkpoint(&self.tree.snapshot().range(..)).map_err(DurableError::Corrupt)?;
        match log.checkpoint(&payload) {
            Ok(()) => Ok(()),
            Err(error) => {
                if error.kind == StorageErrorKind::OutcomeUnknown || log.is_poisoned() {
                    self.fenced.store(true, Ordering::Release);
                }
                Err(DurableError::Storage(error))
            }
        }
    }
}

fn put_u32(out: &mut Vec<u8>, value: usize) -> Result<(), String> {
    let value = u32::try_from(value).map_err(|_| "length exceeds u32".to_string())?;
    out.extend_from_slice(&value.to_le_bytes());
    Ok(())
}
fn take_u32(bytes: &[u8], cursor: &mut usize) -> Result<usize, DurableError> {
    let end = cursor
        .checked_add(4)
        .ok_or_else(|| DurableError::Corrupt("length overflow".into()))?;
    if end > bytes.len() {
        return Err(DurableError::Corrupt("truncated length".into()));
    }
    let value = u32::from_le_bytes(bytes[*cursor..end].try_into().unwrap()) as usize;
    *cursor = end;
    Ok(value)
}
fn encode_batch(operations: &[BatchOp<Vec<u8>, Vec<u8>>]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    out.extend_from_slice(BATCH_MAGIC);
    put_u32(&mut out, operations.len())?;
    for operation in operations {
        match operation {
            BatchOp::Insert { key, value } => {
                out.push(1);
                put_u32(&mut out, key.len())?;
                put_u32(&mut out, value.len())?;
                out.extend_from_slice(key);
                out.extend_from_slice(value);
            }
            BatchOp::Remove { key } => {
                out.push(2);
                put_u32(&mut out, key.len())?;
                put_u32(&mut out, 0)?;
                out.extend_from_slice(key);
            }
        }
    }
    Ok(out)
}
fn decode_batch(bytes: &[u8]) -> Result<ByteBatch, DurableError> {
    if bytes.len() < BATCH_MAGIC.len() + 4 || &bytes[..BATCH_MAGIC.len()] != BATCH_MAGIC {
        return Err(DurableError::Corrupt("invalid batch magic".into()));
    }
    decode_operations(bytes, BATCH_MAGIC.len())
}
fn encode_checkpoint(rows: &[(Vec<u8>, Vec<u8>)]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    out.extend_from_slice(CHECKPOINT_MAGIC);
    put_u32(&mut out, rows.len())?;
    for (key, value) in rows {
        out.push(1);
        put_u32(&mut out, key.len())?;
        put_u32(&mut out, value.len())?;
        out.extend_from_slice(key);
        out.extend_from_slice(value);
    }
    Ok(out)
}
fn decode_checkpoint(bytes: &[u8]) -> Result<ByteBatch, DurableError> {
    if bytes.len() < CHECKPOINT_MAGIC.len() + 4
        || &bytes[..CHECKPOINT_MAGIC.len()] != CHECKPOINT_MAGIC
    {
        return Err(DurableError::Corrupt("invalid checkpoint magic".into()));
    }
    decode_operations(bytes, CHECKPOINT_MAGIC.len())
}
fn decode_operations(bytes: &[u8], mut cursor: usize) -> Result<ByteBatch, DurableError> {
    let count = take_u32(bytes, &mut cursor)?;
    if count > 1_000_000 {
        return Err(DurableError::Corrupt(
            "operation count exceeds bound".into(),
        ));
    }
    let mut operations = Vec::with_capacity(count);
    for _ in 0..count {
        let tag = *bytes
            .get(cursor)
            .ok_or_else(|| DurableError::Corrupt("truncated operation".into()))?;
        cursor += 1;
        let key_len = take_u32(bytes, &mut cursor)?;
        let value_len = take_u32(bytes, &mut cursor)?;
        let key_end = cursor
            .checked_add(key_len)
            .ok_or_else(|| DurableError::Corrupt("key length overflow".into()))?;
        let value_end = key_end
            .checked_add(value_len)
            .ok_or_else(|| DurableError::Corrupt("value length overflow".into()))?;
        if value_end > bytes.len() || (tag == 2 && value_len != 0) {
            return Err(DurableError::Corrupt("truncated operation payload".into()));
        }
        let key = bytes[cursor..key_end].to_vec();
        let value = bytes[key_end..value_end].to_vec();
        cursor = value_end;
        operations.push(match tag {
            1 => BatchOp::Insert { key, value },
            2 => BatchOp::Remove { key },
            _ => return Err(DurableError::Corrupt("unknown operation tag".into())),
        });
    }
    if cursor != bytes.len() {
        return Err(DurableError::Corrupt("trailing batch bytes".into()));
    }
    Ok(operations)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::cell::RefCell;
    use std::sync::mpsc;

    // Pause exactly before the owner lock without replacing any storage or
    // publication behavior. The hook belongs only to the invoking test thread.
    thread_local! {
        static BEFORE_OWNER_LOCK: RefCell<Option<Box<dyn FnOnce()>>> = RefCell::new(None);
    }
    pub(super) fn before_owner_lock() {
        BEFORE_OWNER_LOCK.with(|hook| {
            if let Some(pause) = hook.borrow_mut().take() {
                pause();
            }
        });
    }
    fn pause_before_owner(paused: mpsc::Sender<()>, resume: mpsc::Receiver<()>) {
        BEFORE_OWNER_LOCK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                paused.send(()).unwrap();
                resume.recv().unwrap();
            }));
        });
    }
    struct TempIndex(std::path::PathBuf);
    impl TempIndex {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "rusql-durable-index-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn wal(&self) -> std::path::PathBuf {
            self.0.join("index.wal")
        }
    }
    impl Drop for TempIndex {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn insert_byte(key: u8) -> BatchOp<Vec<u8>, Vec<u8>> {
        BatchOp::Insert {
            key: vec![key],
            value: vec![key],
        }
    }

    #[test]
    fn durable_checkpoint_includes_commits_completed_while_waiting_for_owner() {
        let temp = TempIndex::new();
        let index = Arc::new(DurableIndex::open(&temp.wal(), Config::default(), 1 << 20).unwrap());
        index.apply_batch(&[insert_byte(1)]).unwrap();
        let (paused_tx, paused_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let checkpoint_index = index.clone();
        let checkpoint = std::thread::spawn(move || {
            pause_before_owner(paused_tx, resume_rx);
            checkpoint_index.checkpoint()
        });
        paused_rx.recv().unwrap();
        index.apply_batch(&[insert_byte(2)]).unwrap();
        resume_tx.send(()).unwrap();
        checkpoint.join().unwrap().unwrap();
        drop(index);
        let recovered = DurableIndex::open(&temp.wal(), Config::default(), 1 << 20).unwrap();
        assert_eq!(recovered.get(&[1]), Some(vec![1]));
        assert_eq!(recovered.get(&[2]), Some(vec![2]));
        assert_eq!(recovered.commit_seq(), 2);
    }

    #[test]
    fn durable_waiting_operations_recheck_fence_under_owner_lock() {
        for checkpoint in [false, true] {
            let temp = TempIndex::new();
            let index =
                Arc::new(DurableIndex::open(&temp.wal(), Config::default(), 1 << 20).unwrap());
            let (paused_tx, paused_rx) = mpsc::channel();
            let (resume_tx, resume_rx) = mpsc::channel();
            let waiting_index = index.clone();
            let waiting = std::thread::spawn(move || {
                pause_before_owner(paused_tx, resume_rx);
                if checkpoint {
                    waiting_index.checkpoint()
                } else {
                    waiting_index.apply_batch(&[insert_byte(2)]).map(|_| ())
                }
            });
            paused_rx.recv().unwrap();
            index.set_observer(Some(Arc::new(|barrier| {
                if barrier == rusql::storage::wal::WalBarrier::AfterSync {
                    Err(std::io::Error::other("persisted acknowledgement fault"))
                } else {
                    Ok(())
                }
            })));
            assert!(matches!(
                index.apply_batch(&[insert_byte(1)]),
                Err(DurableError::Storage(StorageError {
                    kind: StorageErrorKind::OutcomeUnknown,
                    ..
                }))
            ));
            resume_tx.send(()).unwrap();
            assert!(matches!(waiting.join().unwrap(), Err(DurableError::Fenced)));
            drop(index);
            let recovered = DurableIndex::open(&temp.wal(), Config::default(), 1 << 20).unwrap();
            assert_eq!(recovered.get(&[1]), Some(vec![1]));
            assert_eq!(recovered.get(&[2]), None);
        }
    }

    #[test]
    fn durable_capacity_rejection_leaves_wal_recoverable_and_owner_usable() {
        for (config, initial) in [
            (
                Config {
                    leaf_capacity: 2,
                    max_pages: 1,
                    ..Config::default()
                },
                2,
            ),
            (
                Config {
                    max_retired_directory_bytes: 1,
                    ..Config::default()
                },
                0,
            ),
        ] {
            let temp = TempIndex::new();
            let index = DurableIndex::open(&temp.wal(), config, 1 << 20).unwrap();
            if initial != 0 {
                index
                    .apply_batch(&[insert_byte(1), insert_byte(2)])
                    .unwrap();
            }
            let seq = index.commit_seq();
            let lsn = index.durable_lsn();
            assert!(matches!(
                index.apply_batch(&[insert_byte(3)]),
                Err(DurableError::Index(Error::Backpressure))
            ));
            assert!(
                !index.is_fenced(),
                "predictable rejection must precede WAL append"
            );
            assert_eq!(index.commit_seq(), seq);
            assert_eq!(index.durable_lsn(), lsn);
            assert_eq!(index.get(&[3]), None);
            if initial != 0 {
                index
                    .apply_batch(&[BatchOp::Remove { key: vec![1] }, insert_byte(3)])
                    .unwrap();
            }
            drop(index);
            let recovered = DurableIndex::open(&temp.wal(), config, 1 << 20).unwrap();
            if initial != 0 {
                assert_eq!(recovered.get(&[1]), None);
                assert_eq!(recovered.get(&[2]), Some(vec![2]));
                assert_eq!(recovered.get(&[3]), Some(vec![3]));
            } else {
                assert!(recovered.snapshot().is_empty());
            }
        }
    }

    #[test]
    fn published_delta_allocation_obeys_inline_byte_cap() {
        for max_delta_bytes in [std::mem::size_of::<Delta<i32, i32>>(), 100] {
            let config = Config {
                max_delta_bytes,
                max_delta_chain: 1024,
                ..Config::default()
            };
            let tree = BwTree::new(config).unwrap();
            for key in 0..128 {
                tree.insert(key, key).unwrap();
                let snapshot = tree.snapshot();
                for slot in &snapshot.directory.slots {
                    let allocated =
                        slot.page.deltas.capacity() * std::mem::size_of::<Delta<i32, i32>>();
                    assert!(
                        allocated <= max_delta_bytes,
                        "{allocated} > {max_delta_bytes}"
                    );
                }
            }
        }
    }

    #[test]
    fn batch_publishes_all_keys_at_one_generation() {
        let tree = BwTree::new(Config::default()).unwrap();
        let before = tree.snapshot();
        let old = tree
            .apply_batch([
                BatchOp::Insert {
                    key: 1u32,
                    value: 10u32,
                },
                BatchOp::Insert {
                    key: 2u32,
                    value: 20u32,
                },
                BatchOp::Remove { key: 1u32 },
            ])
            .unwrap();
        assert_eq!(old, vec![None, None, Some(10)]);
        assert_eq!(before.generation(), 0);
        assert_eq!(tree.snapshot().generation(), 1);
        assert_eq!(tree.snapshot().range(..), vec![(2, 20)]);
    }

    #[test]
    fn durable_index_replays_commits_and_fences_unknown_outcome() {
        let path = std::env::temp_dir().join(format!(
            "rusql-bwtree-{}-{}.wal",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        {
            let index = DurableIndex::open(&path, Config::default(), 1 << 20).unwrap();
            index
                .apply_batch(&[BatchOp::Insert {
                    key: b"k".to_vec(),
                    value: b"v".to_vec(),
                }])
                .unwrap();
            assert_eq!(index.get(b"k"), Some(b"v".to_vec()));
            let before_write = Arc::new(AtomicBool::new(true));
            let before_write_once = before_write.clone();
            index.set_observer(Some(Arc::new(move |barrier| {
                if barrier == rusql::storage::wal::WalBarrier::BeforeWrite
                    && before_write_once.swap(false, Ordering::AcqRel)
                {
                    return Err(std::io::Error::other("before-write fault"));
                }
                Ok(())
            })));
            assert!(matches!(
                index.apply_batch(&[BatchOp::Insert {
                    key: b"retry".to_vec(),
                    value: b"first".to_vec(),
                }]),
                Err(DurableError::Storage(StorageError {
                    kind: StorageErrorKind::NotCommitted,
                    ..
                }))
            ));
            assert!(!index.is_fenced());
            index.set_observer(None);
            index
                .apply_batch(&[BatchOp::Insert {
                    key: b"retry".to_vec(),
                    value: b"first".to_vec(),
                }])
                .unwrap();
            let fail = Arc::new(AtomicBool::new(true));
            let observer_fail = fail.clone();
            index.set_observer(Some(Arc::new(move |barrier| {
                if barrier == rusql::storage::wal::WalBarrier::AfterSync
                    && observer_fail.swap(false, Ordering::AcqRel)
                {
                    return Err(std::io::Error::other("after-sync fault"));
                }
                Ok(())
            })));
            assert!(matches!(
                index.apply_batch(&[BatchOp::Insert {
                    key: b"u".to_vec(),
                    value: b"n".to_vec(),
                }]),
                Err(DurableError::Storage(StorageError {
                    kind: StorageErrorKind::OutcomeUnknown,
                    ..
                }))
            ));
            assert!(index.is_fenced());
        }
        let reopened = DurableIndex::open(&path, Config::default(), 1 << 20).unwrap();
        assert_eq!(reopened.get(b"k"), Some(b"v".to_vec()));
        assert_eq!(reopened.get(b"u"), Some(b"n".to_vec()));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(rusql::storage::wal::sidecar(&path, ".lock"));
        let _ = std::fs::remove_file(rusql::storage::wal::sidecar(&path, ".checkpoint"));
    }
}
