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
        reject_symlink, sidecar, CommitReceipt, DurableLog, Observer, OpenMode, StorageError,
        StorageErrorKind, StorageResult,
    },
};
use crate::Value;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

const RECORD_BYTES: usize = 44;
/// Length of one disk-root journal record.
pub(crate) const ROOT_RECORD_BYTES: usize = RECORD_BYTES;

fn error(kind: StorageErrorKind, message: &str) -> StorageError {
    StorageError::new(kind, message)
}
/// Decode a journal payload as a disk-root record without opening a store.
pub(crate) fn decode_root(bytes: &[u8]) -> StorageResult<PagerRoot> {
    decode(bytes)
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
    // A standalone read snapshot outlives its opener. Pin the shared WAL
    // lock too, so a writer cannot start recovery while readers are active.
    _read_lease: Option<Arc<Mutex<DurableLog>>>,
    durable_lsn: u64,
}

pub struct DiskTxn {
    path: Arc<PathBuf>,
    // A SQL snapshot may need to materialize buffered changes through &self.
    // Other writes still require exclusive access to the transaction.
    pages: Mutex<PagerWrite>,
    durable_lsn: u64,
}

#[derive(Clone)]
pub struct DiskSavepoint(PagerSavepoint);

impl DiskStore {
    pub fn open(path: &Path, options: PagerOptions) -> StorageResult<Self> {
        Self::open_mode(path, options, OpenMode::OpenOrCreate, None, None)
    }
    /// Open with per-instance observers that also see recovery boundaries.
    pub fn open_with_observers(
        path: &Path,
        options: PagerOptions,
        wal_observer: Option<Observer>,
        page_observer: Option<PagerObserver>,
    ) -> StorageResult<Self> {
        Self::open_mode(
            path,
            options,
            OpenMode::OpenOrCreate,
            wal_observer,
            page_observer,
        )
    }
    pub fn create_new(path: &Path, options: PagerOptions) -> StorageResult<Self> {
        Self::open_mode(path, options, OpenMode::CreateNew, None, None)
    }
    pub(crate) fn open_existing(path: &Path, options: PagerOptions) -> StorageResult<Self> {
        Self::open_mode(path, options, OpenMode::Existing, None, None)
    }
    pub(crate) fn open_read_only(
        path: &Path,
        options: PagerOptions,
    ) -> StorageResult<DiskSnapshot> {
        let store = Self::open_mode(path, options, OpenMode::ReadOnly, None, None)?;
        let mut snapshot = store.snapshot();
        snapshot._read_lease = Some(Arc::new(Mutex::new(store.log)));
        Ok(snapshot)
    }
    fn open_mode(
        path: &Path,
        options: PagerOptions,
        mode: OpenMode,
        wal_observer: Option<Observer>,
        page_observer: Option<PagerObserver>,
    ) -> StorageResult<Self> {
        let page_path = sidecar(path, ".pages");
        let page_lock = sidecar(&page_path, ".lock");
        let gate_path = sidecar(path, ".gate.lock");
        // Disk databases created with a commit gate support read snapshots that
        // coexist with a writer. Older databases without the gate keep the
        // legacy shared-owner-lock read mode. A writer holds the exclusive
        // journal lock before creating the gate, so the check has no unsafe race.
        let effective = if mode == OpenMode::ReadOnly {
            reject_symlink(&gate_path)?;
            if gate_path.try_exists()? {
                reject_symlink(&page_lock)?;
                OpenMode::ReadOnlyCoexist
            } else {
                mode
            }
        } else {
            mode
        };
        // Register reader presence before scanning the journal so a concurrent
        // commit cannot reclaim pages the snapshot is about to pin.
        let reader_presence = if effective == OpenMode::ReadOnlyCoexist {
            Some(effective.lock(&page_lock)?)
        } else {
            None
        };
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
        let (log, recovery) =
            DurableLog::open_replay(path, RECORD_BYTES, effective, &mut replay, wal_observer)?;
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
        let mut pages = PagedMap::open_shadow(&page_path, options, effective, root, page_observer)?;
        // The page map holds its own shared page lock for the snapshot lifetime.
        drop(reader_presence);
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
        if !effective.is_read_only() {
            pages.install_shadow(root)?;
        }
        Ok(Self {
            path: Arc::new(std::fs::canonicalize(path)?),
            pages,
            log,
            manifest_error: None,
        })
    }
    pub fn snapshot(&self) -> DiskSnapshot {
        DiskSnapshot {
            _read_lease: None,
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
            pages: Mutex::new(self.pages.begin_shadow()?),
            durable_lsn: self.log.durable_lsn(),
        })
    }
    pub fn commit(&mut self, txn: DiskTxn) -> StorageResult<CommitReceipt> {
        if self.is_poisoned() {
            return Err(error(
                StorageErrorKind::OutcomeUnknown,
                "disk store requires reopen",
            ));
        }
        let mut pages = txn
            .pages
            .into_inner()
            .map_err(|_| error(StorageErrorKind::NotCommitted, "page writer poisoned"))?;
        if pages.base() != self.pages.root_descriptor()? {
            return Err(error(
                StorageErrorKind::NotCommitted,
                "stale disk transaction root",
            ));
        }
        let root = pages.prepare()?;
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
        pages.release_freed();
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
        let mut pages = txn
            .pages
            .into_inner()
            .map_err(|_| error(StorageErrorKind::NotCommitted, "page writer poisoned"))?;
        let base = self.pages.root_descriptor()?;
        if self.is_poisoned()
            || base.generation != 0
            || base.root != 0
            || self.log.last_commit_seq() != 0
            || pages.base() != base
            || sequence == 0
        {
            return Err(error(
                StorageErrorKind::NotCommitted,
                "migration requires a fresh empty store and positive sequence",
            ));
        }
        let mut root = pages.prepare()?;
        // Imported nodes have generation 1, below the adopted positive frontier.
        root.generation = sequence;
        self.log.initialize_checkpoint(sequence, &encode(root))?;
        self.pages.protect_checkpoint(root);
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
        let root = self.pages.root_descriptor()?;
        self.log.checkpoint(&encode(root))?;
        self.pages.protect_checkpoint(root);
        Ok(())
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
    /// Canonical path of the open database family.
    pub(crate) fn path(&self) -> &Path {
        self.path.as_path()
    }
    /// The committed root this connection currently serves.
    pub(crate) fn live_root(&self) -> StorageResult<PagerRoot> {
        self.pages.root_descriptor()
    }
    /// Pages the live page map may reuse in place.
    pub(crate) fn live_free_pages(&self) -> Vec<u64> {
        self.pages.free_pages()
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
            ".gate.lock",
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
    /// Descending scan with the same inclusive lower and exclusive upper bounds as scan.
    pub fn scan_reverse(
        &self,
        lower: Option<Vec<Value>>,
        upper: Option<Vec<Value>>,
    ) -> RangeCursor {
        self.pages.scan_reverse(lower, upper)
    }
    pub fn commit_seq(&self) -> u64 {
        self.pages.commit_seq
    }
    pub fn durable_lsn(&self) -> u64 {
        self.durable_lsn
    }
}
impl DiskTxn {
    fn writer(&self) -> std::sync::MutexGuard<'_, PagerWrite> {
        self.pages.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub fn get(&self, key: &[Value]) -> StorageResult<Option<Vec<u8>>> {
        self.writer().snapshot().get(key)
    }
    pub fn scan(&self, lower: Option<Vec<Value>>, upper: Option<Vec<Value>>) -> RangeCursor {
        self.writer().snapshot().scan(lower, upper)
    }
    pub fn snapshot(&self) -> DiskSnapshot {
        DiskSnapshot {
            _read_lease: None,
            path: self.path.clone(),
            pages: self.writer().snapshot(),
            durable_lsn: self.durable_lsn,
        }
    }
    pub fn put(&mut self, key: Vec<Value>, value: Vec<u8>) -> StorageResult<()> {
        self.writer().change(key, Some(value))
    }
    pub fn remove(&mut self, key: Vec<Value>) -> StorageResult<()> {
        self.writer().change(key, None)
    }
    pub(crate) fn statement_savepoint(&self) -> DiskSavepoint {
        DiskSavepoint(self.writer().statement_savepoint())
    }
    pub fn savepoint(&self) -> DiskSavepoint {
        DiskSavepoint(self.writer().savepoint())
    }
    pub fn restore(&mut self, savepoint: &DiskSavepoint) -> StorageResult<()> {
        self.writer().restore(&savepoint.0)
    }
}

/// Bounded pending edits for streaming writes. A large single record can
/// exceed the batch budget, in which case it goes directly to the pager.
#[derive(Default)]
pub(crate) struct PageBatch {
    entries: std::collections::BTreeMap<Vec<Value>, Option<Vec<u8>>>,
    bytes: usize,
    failed: bool,
}
impl PageBatch {
    pub(crate) fn ensure_valid(&self) -> StorageResult<()> {
        if self.failed {
            return Err(error(
                StorageErrorKind::NotCommitted,
                "failed insert buffer requires rollback",
            ));
        }
        Ok(())
    }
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
        self.flush_shared(tx)
    }
    pub(crate) fn flush_shared(&mut self, tx: &DiskTxn) -> StorageResult<()> {
        self.ensure_valid()?;
        if self.entries.is_empty() {
            return Ok(());
        }
        self.bytes = 0;
        // An I/O failure may have consumed edits that cannot be retried from
        // the old private root. Never expose it as a successful SQL snapshot.
        self.failed = true;
        tx.writer().change_many(std::mem::take(&mut self.entries))?;
        self.failed = false;
        Ok(())
    }
    /// Used for pending, insert-only indexes. No tombstones in this batch.
    pub(crate) fn contains_prefix(&self, prefix: &[Value]) -> bool {
        self.entries
            .range::<[Value], _>((
                std::ops::Bound::Included(prefix),
                std::ops::Bound::Unbounded,
            ))
            .next()
            .is_some_and(|(key, _)| key.starts_with(prefix))
    }
}
