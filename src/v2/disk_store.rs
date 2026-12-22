//! Disk-authoritative immutable-root key/value transactions.
//!
//! Changes stream into private COW pages. A commit syncs those pages, journals
//! one small root descriptor, then installs the redundant page manifest. Rows,
//! identities and transaction-size diffs are never retained by this layer.
use crate::storage::{
    pager::{
        PagedMap, PagedSnapshot, PagerObserver, PagerOptions, PagerRoot, PagerSavepoint,
        PagerWrite, RangeCursor,
    },
    wal::{
        sidecar, CommitReceipt, DurableLog, Observer, StorageError, StorageErrorKind, StorageResult,
    },
};
use crate::Value;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

const RECORD_BYTES: usize = 44;

fn error(kind: StorageErrorKind, message: &str) -> StorageError {
    StorageError::new(kind, message)
}
fn encode(root: PagerRoot) -> [u8; RECORD_BYTES] {
    let mut bytes = [0; RECORD_BYTES];
    bytes[..4].copy_from_slice(b"DPR1");
    bytes[4..20].copy_from_slice(&root.id);
    bytes[20..28].copy_from_slice(&root.root.to_le_bytes());
    bytes[28..36].copy_from_slice(&root.generation.to_le_bytes());
    bytes[36..44].copy_from_slice(&root.lsn.to_le_bytes());
    bytes
}
fn decode(bytes: &[u8]) -> StorageResult<PagerRoot> {
    if bytes.len() != RECORD_BYTES || &bytes[..4] != b"DPR1" {
        return Err(error(
            StorageErrorKind::Corruption,
            "not a disk-root journal record",
        ));
    }
    let mut id = [0; 16];
    id.copy_from_slice(&bytes[4..20]);
    Ok(PagerRoot {
        id,
        root: u64::from_le_bytes(bytes[20..28].try_into().expect("eight bytes")),
        generation: u64::from_le_bytes(bytes[28..36].try_into().expect("eight bytes")),
        lsn: u64::from_le_bytes(bytes[36..44].try_into().expect("eight bytes")),
    })
}

pub struct DiskStore {
    path: Arc<PathBuf>,
    pages: PagedMap,
    log: DurableLog,
    manifest_error: Option<StorageError>,
}

#[derive(Clone)]
pub struct DiskSnapshot {
    path: Arc<PathBuf>,
    pages: PagedSnapshot,
    durable_lsn: u64,
}

pub struct DiskTxn {
    path: Arc<PathBuf>,
    pages: PagerWrite,
    durable_lsn: u64,
}

#[derive(Clone)]
pub struct DiskSavepoint(PagerSavepoint);

impl DiskStore {
    pub fn open(path: &Path, options: PagerOptions) -> StorageResult<Self> {
        Self::open_mode(path, options, false, None, None)
    }
    /// Open with per-instance observers that also see recovery boundaries.
    pub fn open_with_observers(
        path: &Path,
        options: PagerOptions,
        wal_observer: Option<Observer>,
        page_observer: Option<PagerObserver>,
    ) -> StorageResult<Self> {
        Self::open_mode(path, options, false, wal_observer, page_observer)
    }
    pub fn create_new(path: &Path, options: PagerOptions) -> StorageResult<Self> {
        Self::open_mode(path, options, true, None, None)
    }
    fn open_mode(
        path: &Path,
        options: PagerOptions,
        exclusive: bool,
        wal_observer: Option<Observer>,
        page_observer: Option<PagerObserver>,
    ) -> StorageResult<Self> {
        let mut latest: Option<PagerRoot> = None;
        let mut replay = |_tx, seq, _lsn, payload: &[u8]| {
            let root = decode(payload)?;
            if root.generation != seq {
                return Err(error(
                    StorageErrorKind::Corruption,
                    "disk root generation does not match commit",
                ));
            }
            // Page ids can be reused in place after a commit, so root page ids
            // need not increase; generation order and LSN remain monotonic.
            if latest.is_some_and(|previous| root.id != previous.id || root.lsn < previous.lsn) {
                return Err(error(
                    StorageErrorKind::Corruption,
                    "nonmonotonic disk root journal",
                ));
            }
            latest = Some(root);
            Ok(())
        };
        let (log, recovery) = if exclusive {
            DurableLog::create_new(path, RECORD_BYTES)?
        } else if wal_observer.is_some() {
            DurableLog::open_replay_with_observer(path, RECORD_BYTES, &mut replay, wal_observer)?
        } else {
            DurableLog::open_replay(path, RECORD_BYTES, &mut replay)?
        };
        let checkpoint = recovery
            .checkpoint
            .map(|bytes| {
                let root = decode(&bytes)?;
                if root.generation != recovery.checkpoint_seq {
                    return Err(error(
                        StorageErrorKind::Corruption,
                        "checkpoint root generation mismatch",
                    ));
                }
                Ok(root)
            })
            .transpose()?;
        if let (Some(checkpoint), Some(latest)) = (checkpoint, latest) {
            if latest.id != checkpoint.id || latest.lsn < checkpoint.lsn {
                return Err(error(
                    StorageErrorKind::Corruption,
                    "disk journal diverges from checkpoint root",
                ));
            }
        }
        let root = latest.or(checkpoint);
        let page_path = sidecar(path, ".pages");
        let mut pages = if page_observer.is_some() {
            PagedMap::open_shadow_with_observer(
                &page_path,
                options,
                exclusive,
                root,
                page_observer,
            )?
        } else {
            PagedMap::open_shadow(&page_path, options, exclusive, root)?
        };
        let root = root.unwrap_or(pages.root_descriptor()?);
        if let Some(checkpoint) = checkpoint {
            pages.validate_root_page(checkpoint)?;
        }
        if root.generation != log.last_commit_seq() {
            return Err(error(
                StorageErrorKind::Corruption,
                "disk root journal frontier mismatch",
            ));
        }
        // The WAL descriptor is authoritative even when the last process died
        // before replacing the page manifest. This only repins a root; no rows
        // or indexes are reconstructed at open.
        pages.snapshot_at(root)?;
        pages.install_shadow(root)?;
        Ok(Self {
            path: Arc::new(std::fs::canonicalize(path)?),
            pages,
            log,
            manifest_error: None,
        })
    }
    pub fn snapshot(&self) -> DiskSnapshot {
        DiskSnapshot {
            path: self.path.clone(),
            pages: self.pages.snapshot(),
            durable_lsn: self.log.durable_lsn(),
        }
    }
    pub fn begin(&self) -> StorageResult<DiskTxn> {
        if self.is_poisoned() {
            return Err(error(
                StorageErrorKind::OutcomeUnknown,
                "disk store requires reopen",
            ));
        }
        Ok(DiskTxn {
            path: self.path.clone(),
            pages: self.pages.begin_shadow()?,
            durable_lsn: self.log.durable_lsn(),
        })
    }
    pub fn commit(&mut self, mut txn: DiskTxn) -> StorageResult<CommitReceipt> {
        if self.is_poisoned() {
            return Err(error(
                StorageErrorKind::OutcomeUnknown,
                "disk store requires reopen",
            ));
        }
        if txn.pages.base() != self.pages.root_descriptor()? {
            return Err(error(
                StorageErrorKind::NotCommitted,
                "stale disk transaction root",
            ));
        }
        let root = txn.pages.prepare()?;
        if root.generation
            != self
                .log
                .last_commit_seq()
                .checked_add(1)
                .ok_or_else(|| error(StorageErrorKind::NotCommitted, "commit sequence exhausted"))?
        {
            return Err(error(
                StorageErrorKind::NotCommitted,
                "disk transaction sequence mismatch",
            ));
        }
        if self.log.needs_checkpoint(RECORD_BYTES) {
            self.checkpoint()?;
        }
        let receipt = self.log.append(root.generation, &encode(root))?;
        // The root descriptor is durable, so pages orphaned by this transaction
        // can return to the free list when no snapshot reader is alive.
        txn.pages.release_freed();
        // Nothing after the synced WAL append may report this commit as failed.
        // install_shadow sets the live root before its fallible manifest I/O.
        self.manifest_error = self.pages.install_shadow(root).err();
        Ok(receipt)
    }
    pub(crate) fn commit_migration(
        &mut self,
        txn: DiskTxn,
        sequence: u64,
    ) -> StorageResult<CommitReceipt> {
        let base = self.pages.root_descriptor()?;
        if self.is_poisoned()
            || base.generation != 0
            || base.root != 0
            || self.log.last_commit_seq() != 0
            || txn.pages.base() != base
            || sequence == 0
        {
            return Err(error(
                StorageErrorKind::NotCommitted,
                "migration requires a fresh empty store and positive sequence",
            ));
        }
        let mut root = txn.pages.prepare()?;
        // Imported nodes have generation 1, below the adopted positive frontier.
        root.generation = sequence;
        self.log.initialize_checkpoint(sequence, &encode(root))?;
        self.manifest_error = self.pages.install_shadow(root).err();
        Ok(CommitReceipt {
            tx_id: sequence,
            commit_seq: sequence,
            durable_lsn: self.log.durable_lsn(),
        })
    }
    pub fn checkpoint(&mut self) -> StorageResult<()> {
        if self.is_poisoned() {
            return Err(error(
                StorageErrorKind::OutcomeUnknown,
                "disk store requires reopen",
            ));
        }
        self.log.checkpoint(&encode(self.pages.root_descriptor()?))
    }
    pub fn is_poisoned(&self) -> bool {
        self.log.is_poisoned() || self.pages.is_poisoned() || self.manifest_error.is_some()
    }
    pub fn manifest_error(&self) -> Option<&StorageError> {
        self.manifest_error.as_ref()
    }
    pub fn cached_pages(&self) -> usize {
        self.pages.cached_pages()
    }
    pub fn set_backend_factory(
        &mut self,
        factory: crate::storage::wal::IoFactory,
    ) -> StorageResult<()> {
        self.log.set_backend_factory(factory)
    }
    pub fn set_observer(&mut self, observer: Option<Observer>) {
        self.log.set_observer(observer);
    }
    pub fn set_page_observer(&mut self, observer: Option<PagerObserver>) -> StorageResult<()> {
        self.pages.set_observer(observer)
    }
}
impl DiskSnapshot {
    /// Reject exports into this live database's journal or recovery files,
    /// including sidecars that have not yet been created.
    pub fn validate_export_path(&self, destination: &Path) -> StorageResult<()> {
        let parent = destination
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let name = destination.file_name().ok_or_else(|| {
            error(
                StorageErrorKind::NotCommitted,
                "export destination requires a file name",
            )
        })?;
        let target = std::fs::canonicalize(parent)?.join(name);
        for suffix in [
            "",
            ".lock",
            ".checkpoint",
            ".pages",
            ".pages.root",
            ".pages.lock",
            ".migration-incomplete",
            ".journal",
        ] {
            if target == sidecar(&self.path, suffix) {
                return Err(error(
                    StorageErrorKind::NotCommitted,
                    "export destination is a reserved database path",
                ));
            }
        }
        Ok(())
    }
    pub fn get(&self, key: &[Value]) -> StorageResult<Option<Vec<u8>>> {
        self.pages.get(key)
    }
    pub fn scan(&self, lower: Option<Vec<Value>>, upper: Option<Vec<Value>>) -> RangeCursor {
        self.pages.scan(lower, upper)
    }
    pub fn commit_seq(&self) -> u64 {
        self.pages.commit_seq
    }
    pub fn durable_lsn(&self) -> u64 {
        self.durable_lsn
    }
}
impl DiskTxn {
    pub fn get(&self, key: &[Value]) -> StorageResult<Option<Vec<u8>>> {
        self.pages.snapshot().get(key)
    }
    pub fn scan(&self, lower: Option<Vec<Value>>, upper: Option<Vec<Value>>) -> RangeCursor {
        self.pages.snapshot().scan(lower, upper)
    }
    pub fn snapshot(&self) -> DiskSnapshot {
        DiskSnapshot {
            path: self.path.clone(),
            pages: self.pages.snapshot(),
            durable_lsn: self.durable_lsn,
        }
    }
    pub fn put(&mut self, key: Vec<Value>, value: Vec<u8>) -> StorageResult<()> {
        self.pages.change(key, Some(value))
    }
    pub fn remove(&mut self, key: Vec<Value>) -> StorageResult<()> {
        self.pages.change(key, None)
    }
    pub(crate) fn statement_savepoint(&self) -> DiskSavepoint {
        DiskSavepoint(self.pages.statement_savepoint())
    }
    pub fn savepoint(&self) -> DiskSavepoint {
        DiskSavepoint(self.pages.savepoint())
    }
    pub fn restore(&mut self, savepoint: &DiskSavepoint) -> StorageResult<()> {
        self.pages.restore(&savepoint.0)
    }
}

/// Bounded pending edits for streaming writes. A large single record can
/// exceed the batch budget, in which case it goes directly to the pager.
#[derive(Default)]
pub(crate) struct PageBatch {
    entries: std::collections::BTreeMap<Vec<Value>, Option<Vec<u8>>>,
    bytes: usize,
}
impl PageBatch {
    pub(crate) fn get(&self, tx: &DiskTxn, key: &[Value]) -> StorageResult<Option<Vec<u8>>> {
        match self.entries.get(key) {
            Some(value) => Ok(value.clone()),
            None => tx.get(key),
        }
    }
    pub(crate) fn put(
        &mut self,
        tx: &mut DiskTxn,
        key: Vec<Value>,
        value: Vec<u8>,
    ) -> StorageResult<()> {
        self.set(tx, key, Some(value))
    }
    pub(crate) fn set(
        &mut self,
        tx: &mut DiskTxn,
        key: Vec<Value>,
        value: Option<Vec<u8>>,
    ) -> StorageResult<()> {
        const BUDGET: usize = 1024 * 1024;
        let cost = super::spill::resident_bytes(&key)
            .saturating_add(128)
            .saturating_add(value.as_ref().map_or(0, Vec::capacity));
        if cost > BUDGET.saturating_sub(self.bytes) {
            self.flush(tx)?;
        }
        self.bytes = self.bytes.saturating_add(cost);
        // Numeric SQL equivalence can join distinct physical key encodings.
        // Keep the latest actual key as well as the latest value.
        self.entries.remove(&key);
        self.entries.insert(key, value);
        if self.bytes >= BUDGET {
            self.flush(tx)?;
        }
        Ok(())
    }
    pub(crate) fn flush(&mut self, tx: &mut DiskTxn) -> StorageResult<()> {
        self.bytes = 0;
        tx.pages.change_many(std::mem::take(&mut self.entries))
    }
}
