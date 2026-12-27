//! Disk-authoritative immutable-root key/value transactions.
//!
//! Changes stream into private COW pages. A commit syncs those pages and
//! journals a root descriptor with row-level delta entries when they fit,
//! then updates the live root. The redundant page manifest is published at
//! checkpoints, clean close and writable opens instead of every commit. Rows,
//! identities and transaction-size diffs are never retained by this layer.
use crate::storage::{
    pager::{
        PagedMap, PagedSnapshot, PagerLimits, PagerObserver, PagerOptions, PagerRoot,
        PagerSavepoint, PagerStats, PagerWrite, RangeCursor,
    },
    wal::{
        reject_symlink, sidecar, CommitReceipt, DurableLog, Observer, OpenMode, StorageError,
        StorageErrorKind, StorageResult,
    },
};
use crate::Value;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const RECORD_BYTES: usize = 44;
/// Length of one disk-root journal record.
pub(crate) const ROOT_RECORD_BYTES: usize = RECORD_BYTES;
/// Largest journal frame payload accepted for the disk engine. Row-level delta
/// frames use this budget; oversized transactions fall back to a 44-byte root
/// record.
pub(crate) const MAX_FRAME_BYTES: usize = 64 * 1024;

/// Shared page-lock presence held while a read-only open scans the journal
/// before the pager takes its own shared lock for the snapshot lifetime.
struct SharedPresence(Option<std::fs::File>);
impl Drop for SharedPresence {
    fn drop(&mut self) {
        if let Some(file) = &self.0 {
            let _ = file.unlock();
        }
    }
}

struct PinEntry {
    count: usize,
    first: Instant,
}
impl Default for PinEntry {
    fn default() -> Self {
        Self {
            count: 0,
            first: Instant::now(),
        }
    }
}
/// Commit sequences held by live snapshot handles and the last GC watermark.
#[derive(Default)]
struct PinRegistry {
    live: Mutex<BTreeMap<u64, PinEntry>>,
    last_gc: Mutex<Option<u64>>,
}
impl PinRegistry {
    fn pin(&self, seq: u64) {
        if let Ok(mut live) = self.live.lock() {
            let entry = live.entry(seq).or_default();
            entry.count = entry.count.saturating_add(1);
        }
    }
    fn unpin(&self, seq: u64) {
        if let Ok(mut live) = self.live.lock() {
            if let Some(entry) = live.get_mut(&seq) {
                entry.count = entry.count.saturating_sub(1);
                if entry.count == 0 {
                    live.remove(&seq);
                }
            }
        }
    }
    fn oldest(&self) -> Option<u64> {
        self.live.lock().ok()?.keys().next().copied()
    }
    fn oldest_excluding(&self, excluded: u64) -> Option<u64> {
        let live = self.live.lock().ok()?;
        for (&sequence, entry) in live.iter() {
            let count = if sequence == excluded {
                entry.count.saturating_sub(1)
            } else {
                entry.count
            };
            if count > 0 {
                return Some(sequence);
            }
        }
        None
    }
    fn count(&self) -> usize {
        self.live
            .lock()
            .map(|live| live.values().map(|entry| entry.count).sum())
            .unwrap_or(0)
    }
    fn age(&self) -> Option<Duration> {
        self.live
            .lock()
            .ok()?
            .iter()
            .next()
            .map(|(_, entry)| entry.first.elapsed())
    }
    fn should_gc(&self, watermark: u64, history: bool) -> bool {
        if !history {
            return false;
        }
        let Ok(last) = self.last_gc.lock() else {
            return false;
        };
        *last != Some(watermark)
    }
    fn note_gc(&self, watermark: u64) {
        if let Ok(mut last) = self.last_gc.lock() {
            *last = Some(watermark);
        }
    }
}

/// Crate-visible pin guard for writer transaction bases and other readers
/// that hold an older commit sequence in the shared registry.
pub(crate) struct SequencePin {
    pins: Arc<PinRegistry>,
    sequence: u64,
}
impl Drop for SequencePin {
    fn drop(&mut self) {
        self.pins.unpin(self.sequence);
    }
}

fn error(kind: StorageErrorKind, message: &str) -> StorageError {
    StorageError::new(kind, message)
}
/// Decode a journal payload as a disk-root record without opening a store.
/// Both the legacy 44-byte `DPR1` record and the root prefix of a `DPR2`
/// row-delta frame are accepted.
pub(crate) fn decode_root(bytes: &[u8]) -> StorageResult<PagerRoot> {
    let ok = (bytes.len() == RECORD_BYTES && &bytes[..4] == b"DPR1")
        || (bytes.len() >= 48 && &bytes[..4] == b"DPR2");
    if !ok {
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
pub(crate) fn validate_delta_frame(bytes: &[u8]) -> Result<(), String> {
    if bytes.len() >= 4 && &bytes[..4] == b"DPR2" {
        super::disk_delta::validate(bytes).map_err(|detail| detail.to_string())
    } else {
        Ok(())
    }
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
    let root = decode_root(bytes)?;
    if bytes.len() >= 4 && &bytes[..4] == b"DPR2" {
        super::disk_delta::validate(bytes)
            .map_err(|detail| error(StorageErrorKind::Corruption, detail))?;
    }
    Ok(root)
}

pub struct DiskStore {
    path: Arc<PathBuf>,
    pages: PagedMap,
    log: DurableLog,
    manifest_error: Option<StorageError>,
    pins: Arc<PinRegistry>,
    manifest_dirty: bool,
    sync_pages: bool,
}

pub struct DiskSnapshot {
    path: Arc<PathBuf>,
    pages: PagedSnapshot,
    // A standalone read snapshot outlives its opener. Pin the shared WAL
    // lock too, so a writer cannot start recovery while readers are active.
    _read_lease: Option<Arc<Mutex<DurableLog>>>,
    durable_lsn: u64,
    pins: Arc<PinRegistry>,
}
impl DiskSnapshot {
    pub fn pager_stats(&self) -> PagerStats {
        self.pages.stats()
    }
    pub fn set_pager_limits(&self, limits: PagerLimits) {
        self.pages.set_limits(limits);
    }
}

impl Clone for DiskSnapshot {
    fn clone(&self) -> Self {
        self.pins.pin(self.pages.commit_seq);
        Self {
            path: self.path.clone(),
            pages: self.pages.clone(),
            _read_lease: self._read_lease.clone(),
            durable_lsn: self.durable_lsn,
            pins: self.pins.clone(),
        }
    }
}
impl Drop for DiskSnapshot {
    fn drop(&mut self) {
        self.pins.unpin(self.pages.commit_seq);
    }
}

pub struct DiskTxn {
    path: Arc<PathBuf>,
    // A SQL snapshot may need to materialize buffered changes through &self.
    // Other writes still require exclusive access to the transaction.
    pages: Mutex<PagerWrite>,
    durable_lsn: u64,
    sequence: u64,
    base_sequence: u64,
    pins: Arc<PinRegistry>,
    base_pin: Option<SequencePin>,
}

#[derive(Clone)]
pub struct DiskSavepoint(PagerSavepoint);

impl DiskStore {
    pub fn open(path: &Path, options: PagerOptions) -> StorageResult<Self> {
        Self::open_with_limits(path, options, PagerLimits::default())
    }
    pub fn open_with_limits(
        path: &Path,
        options: PagerOptions,
        limits: PagerLimits,
    ) -> StorageResult<Self> {
        Self::open_mode(path, options, OpenMode::OpenOrCreate, None, None, limits)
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
            PagerLimits::default(),
        )
    }
    pub fn create_new(path: &Path, options: PagerOptions) -> StorageResult<Self> {
        Self::create_new_with_limits(path, options, PagerLimits::default())
    }
    pub fn create_new_with_limits(
        path: &Path,
        options: PagerOptions,
        limits: PagerLimits,
    ) -> StorageResult<Self> {
        Self::open_mode(path, options, OpenMode::CreateNew, None, None, limits)
    }
    pub(crate) fn open_existing_with_limits(
        path: &Path,
        options: PagerOptions,
        limits: PagerLimits,
    ) -> StorageResult<Self> {
        Self::open_mode(path, options, OpenMode::Existing, None, None, limits)
    }
    pub(crate) fn open_read_only_with_limits(
        path: &Path,
        options: PagerOptions,
        limits: PagerLimits,
    ) -> StorageResult<DiskSnapshot> {
        let store = match Self::open_mode(path, options, OpenMode::ReadOnly, None, None, limits) {
            Ok(store) => store,
            Err(error)
                if error.kind == StorageErrorKind::Busy
                    && sidecar(path, ".gate.lock").try_exists().unwrap_or(false) =>
            {
                // A writable open can create the commit gate between the legacy
                // gate check and taking the shared owner lock. Retrying in the
                // coexisting mode turns that transient race into a normal open.
                Self::open_mode(path, options, OpenMode::ReadOnlyCoexist, None, None, limits)?
            }
            Err(error) => return Err(error),
        };
        let mut snapshot = store.snapshot();
        snapshot._read_lease = Some(Arc::new(Mutex::new(store.log)));
        Ok(snapshot)
    }
    pub(crate) fn set_pager_limits(&self, limits: PagerLimits) {
        self.pages.set_limits(limits);
    }
    pub fn pager_stats(&self) -> PagerStats {
        self.pages.stats()
    }
    fn open_mode(
        path: &Path,
        options: PagerOptions,
        mode: OpenMode,
        wal_observer: Option<Observer>,
        page_observer: Option<PagerObserver>,
        limits: PagerLimits,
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
            Some(SharedPresence(Some(effective.lock(&page_lock)?)))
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
            DurableLog::open_replay(path, MAX_FRAME_BYTES, effective, &mut replay, wal_observer)?;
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
        let mut pages = PagedMap::open_shadow_with_limits(
            &page_path,
            options,
            effective,
            root,
            page_observer,
            limits,
        )?;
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
        pages.snapshot_at_transient(root)?;
        if !effective.is_read_only() {
            pages.install_shadow(root)?;
        }
        Ok(Self {
            path: Arc::new(std::fs::canonicalize(path)?),
            pages,
            log,
            manifest_error: None,
            pins: Arc::new(PinRegistry::default()),
            manifest_dirty: false,
            sync_pages: true,
        })
    }
    pub fn snapshot(&self) -> DiskSnapshot {
        let pages = self.pages.snapshot();
        self.pins.pin(pages.commit_seq);
        DiskSnapshot {
            _read_lease: None,
            path: self.path.clone(),
            pages,
            durable_lsn: self.log.durable_lsn(),
            pins: self.pins.clone(),
        }
    }
    /// Oldest commit sequence still pinned by any live snapshot handle.
    pub fn oldest_pinned_commit_seq(&self) -> Option<u64> {
        self.pins.oldest()
    }
    pub fn pinned_snapshots(&self) -> usize {
        self.pins.count()
    }
    pub fn oldest_pinned_age(&self) -> Option<Duration> {
        self.pins.age()
    }
    /// Total bytes of the database family, a conservative snapshot retention
    /// bound while an older generation is pinned.
    pub fn storage_bytes(&self) -> usize {
        ["", ".checkpoint", ".pages", ".pages.root"]
            .iter()
            .filter_map(|suffix| std::fs::metadata(sidecar(&self.path, suffix)).ok())
            .map(|meta| usize::try_from(meta.len()).unwrap_or(usize::MAX))
            .fold(0usize, usize::saturating_add)
    }
    /// Pin a commit sequence in the shared registry for the guard's lifetime.
    pub(crate) fn pin_sequence(&self, sequence: u64) -> SequencePin {
        self.pins.pin(sequence);
        SequencePin {
            pins: self.pins.clone(),
            sequence,
        }
    }
    pub fn begin(&self) -> StorageResult<DiskTxn> {
        if self.is_poisoned() {
            return Err(error(
                StorageErrorKind::OutcomeUnknown,
                "disk store requires reopen",
            ));
        }
        let pages = self.pages.begin_shadow()?;
        let sequence = pages.generation();
        let base_sequence = pages.base().generation;
        let base_pin = Some(self.pin_sequence(base_sequence));
        Ok(DiskTxn {
            path: self.path.clone(),
            pages: Mutex::new(pages),
            durable_lsn: self.log.durable_lsn(),
            sequence,
            base_sequence,
            pins: self.pins.clone(),
            base_pin,
        })
    }
    fn commit_frame(&self, pages: &mut PagerWrite, root: PagerRoot) -> Vec<u8> {
        let (mut keys, overflow) = pages.take_delta_keys();
        if overflow || keys.is_empty() {
            return encode(root).to_vec();
        }
        keys.sort();
        keys.dedup();
        let base = match self.pages.snapshot_at_transient(pages.base()) {
            Ok(snapshot) => snapshot,
            Err(_) => return encode(root).to_vec(),
        };
        let current = pages.snapshot_transient();
        let mut deltas: Vec<(Vec<Value>, Option<Vec<u8>>)> = Vec::new();
        let mut size = 48usize;
        for key in keys {
            let old = match base.get(&key) {
                Ok(value) => value,
                Err(_) => return encode(root).to_vec(),
            };
            let new = match current.get(&key) {
                Ok(value) => value,
                Err(_) => return encode(root).to_vec(),
            };
            if old == new {
                continue;
            }
            let value_len = new.as_ref().map_or(0, Vec::len);
            let extra = if new.is_some() {
                4usize.saturating_add(value_len)
            } else {
                0
            };
            let cost = 1usize
                .saturating_add(4)
                .saturating_add(super::disk_delta::encoded_key_len(&key))
                .saturating_add(extra);
            if size.saturating_add(cost) > MAX_FRAME_BYTES {
                return encode(root).to_vec();
            }
            size = size.saturating_add(cost);
            deltas.push((key, new));
        }
        if deltas.is_empty() {
            return encode(root).to_vec();
        }
        let frame = super::disk_delta::encode(root, &deltas);
        if frame.len() > MAX_FRAME_BYTES {
            return encode(root).to_vec();
        }
        frame
    }
    pub fn commit(&mut self, txn: DiskTxn) -> StorageResult<CommitReceipt> {
        self.commit_with_writer_limit(txn, 1)
    }
    /// Publish a rebased transaction. When it is the only active writer, its
    /// own superseded pager handle plus the fresh writer make two pager
    /// writers, so replaced pages can still return to the free list.
    pub(crate) fn commit_rebased(
        &mut self,
        txn: DiskTxn,
        writer_limit: usize,
    ) -> StorageResult<CommitReceipt> {
        self.commit_with_writer_limit(txn, writer_limit)
    }
    fn commit_with_writer_limit(
        &mut self,
        txn: DiskTxn,
        writer_limit: usize,
    ) -> StorageResult<CommitReceipt> {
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
        let root = if self.sync_pages {
            pages.prepare()?
        } else {
            pages.prepare_with_sync(false)?
        };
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
        let frame = self.commit_frame(&mut pages, root);
        if self.log.needs_checkpoint(frame.len()) {
            self.checkpoint()?;
        }
        let receipt = self.log.append(root.generation, &frame)?;
        // The root descriptor is durable, so pages orphaned by this transaction
        // can return to the free list when no snapshot reader is alive.
        pages.release_freed(writer_limit);
        // Nothing after the synced WAL append may report this commit as failed.
        // The manifest is a redundant cache and is published at checkpoints,
        // clean close and the next writable open instead of every commit.
        let deferred = self.pages.install_shadow_deferred(root).err();
        if self.manifest_error.is_none() {
            self.manifest_error = deferred;
        }
        if self.manifest_error.is_none() {
            self.manifest_dirty = true;
        }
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
        if self.manifest_error.is_none() {
            self.manifest_dirty = false;
        }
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
        match self.pages.write_manifest(root) {
            Ok(()) => self.manifest_dirty = false,
            Err(error) => {
                self.manifest_error.get_or_insert(error);
            }
        }
        Ok(())
    }
    pub fn is_poisoned(&self) -> bool {
        self.log.is_poisoned() || self.pages.is_poisoned() || self.manifest_error.is_some()
    }
    pub fn manifest_error(&self) -> Option<&StorageError> {
        self.manifest_error.as_ref()
    }
    /// Publish a deferred manifest during a clean owner close. Failure leaves
    /// the journal authoritative for the next writable open.
    pub(crate) fn flush_manifest(&mut self) {
        if !self.manifest_dirty || self.is_poisoned() {
            return;
        }
        let Ok(root) = self.pages.root_descriptor() else {
            return;
        };
        if self.pages.write_manifest(root).is_ok() {
            self.manifest_dirty = false;
        }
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
    /// Unpinned snapshot of an earlier immutable root for writer rebase diffs.
    pub(crate) fn snapshot_at(&self, root: PagerRoot) -> StorageResult<PagedSnapshot> {
        self.pages.snapshot_at(root)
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
    /// Apply the connection's PRAGMA synchronous policy to subsequent commits.
    pub fn set_sync_mode(&mut self, sync_wal: bool, sync_pages: bool) {
        self.log.set_sync_commits(sync_wal);
        self.sync_pages = sync_pages;
    }
    pub(crate) fn synced_wal_lsn(&self) -> u64 {
        self.log.synced_lsn()
    }
    pub(crate) fn wal_lsn(&self) -> u64 {
        self.log.durable_lsn()
    }
    /// Sync the WAL once for every frame appended up to `lsn`.
    pub(crate) fn sync_wal_to(&mut self, lsn: u64) -> StorageResult<()> {
        self.log.sync_to(lsn)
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
    /// Oldest commit sequence still pinned by any live snapshot handle.
    pub fn oldest_pinned_commit_seq(&self) -> Option<u64> {
        self.pins.oldest()
    }
    pub fn pinned_snapshots(&self) -> usize {
        self.pins.count()
    }
    pub fn oldest_pinned_age(&self) -> Option<Duration> {
        self.pins.age()
    }
    /// Oldest pin other than one held for `sequence`.
    pub fn oldest_pinned_commit_seq_excluding(&self, sequence: u64) -> Option<u64> {
        self.pins.oldest_excluding(sequence)
    }
}
impl DiskTxn {
    fn writer(&self) -> std::sync::MutexGuard<'_, PagerWrite> {
        self.pages.lock().unwrap_or_else(|e| e.into_inner())
    }
    /// Commit sequence this private transaction will publish.
    pub(crate) fn sequence(&self) -> u64 {
        self.sequence
    }
    /// Root descriptor this branch was staged from.
    pub(crate) fn base_root(&self) -> PagerRoot {
        self.writer().base()
    }
    /// Oldest commit sequence still pinned by any live snapshot handle.
    pub(crate) fn oldest_pinned_commit_seq(&self) -> Option<u64> {
        self.pins.oldest()
    }
    /// Oldest pin held by anyone other than this transaction's own base pin.
    /// Used for staging cleanup while this writer still owns its base lease.
    pub(crate) fn staging_oldest_pinned(&self) -> Option<u64> {
        self.pins.oldest_excluding(self.base_sequence)
    }
    /// Release this transaction's base pin before commit-time cleanup so the
    /// watermark can advance past the transaction's own read frontier.
    pub(crate) fn release_base_pin(&mut self) {
        drop(self.base_pin.take());
    }
    pub(crate) fn should_gc_versions(&self, watermark: u64, history: bool) -> bool {
        self.pins.should_gc(watermark, history)
    }
    pub(crate) fn note_gc_versions(&self, watermark: u64) {
        self.pins.note_gc(watermark);
    }
    pub fn get(&self, key: &[Value]) -> StorageResult<Option<Vec<u8>>> {
        self.writer().snapshot_transient().get(key)
    }
    pub fn scan(&self, lower: Option<Vec<Value>>, upper: Option<Vec<Value>>) -> RangeCursor {
        self.writer().snapshot().scan(lower, upper)
    }
    /// Scan for an internal read that drops the cursor before the connection
    /// closes; skips the cross-process presence lock.
    pub(crate) fn scan_transient(
        &self,
        lower: Option<Vec<Value>>,
        upper: Option<Vec<Value>>,
    ) -> RangeCursor {
        self.writer().snapshot_transient().scan(lower, upper)
    }
    pub fn snapshot(&self) -> DiskSnapshot {
        let pages = self.writer().snapshot();
        self.pins.pin(pages.commit_seq);
        DiskSnapshot {
            _read_lease: None,
            path: self.path.clone(),
            pages,
            durable_lsn: self.durable_lsn,
            pins: self.pins.clone(),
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
