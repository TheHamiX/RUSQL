//! Bounded-cache immutable-page ordered map. Each published root is a snapshot.
//!
//! This is the portable reference store, not a replacement for the legacy SQL
//! catalog. Writes copy the search path, split by encoded byte size, sync data,
//! and only then replace a checksummed root manifest. Deletes are tombstones.
use super::io::{read_exact_at, write_all_at, FileIo, IoBackend};
use super::wal::{
    atomic_replace_with, checksum, private_options, reject_file_alias, sidecar, sync_directory,
    IoFactory, OpenMode, ReplaceBarrier, StorageError, StorageErrorKind, StorageResult,
};
use crate::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::Bound as RangeBound;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex};
mod batch;
mod packed_nodes;
mod search;
pub(crate) mod verify;
use search::ReadNode;
const PAGE: usize = 4096;
const PAYLOAD: usize = PAGE - 48;
const MAX_DELTA_KEYS: usize = 2048;
static CACHE_HITS: AtomicU64 = AtomicU64::new(0);
static CACHE_MISSES: AtomicU64 = AtomicU64::new(0);

/// Process-wide page-cache counters for diagnostics and benchmarks. Counters
/// are relaxed and include every live pager in this process.
pub fn cache_counters() -> (u64, u64) {
    (
        CACHE_HITS.load(AtomicOrdering::Relaxed),
        CACHE_MISSES.load(AtomicOrdering::Relaxed),
    )
}

/// Reset the process-wide page-cache counters.
pub fn reset_cache_counters() {
    CACHE_HITS.store(0, AtomicOrdering::Relaxed);
    CACHE_MISSES.store(0, AtomicOrdering::Relaxed);
}
type Key = Vec<Value>;
type PageId = u64;
/// Per-store barriers for process-kill and I/O-failure testing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PagerBarrier {
    BeforePageWrite,
    AfterPageWrite,
    BeforeDataSync,
    AfterDataSync,
    BeforeRootPublish,
    Root(ReplaceBarrier),
    AfterRootPublish,
    RecoveryBeforeTruncate,
    RecoveryAfterTruncate,
    RecoveryAfterTruncateSync,
}
pub type PagerObserver = Arc<dyn Fn(PagerBarrier) -> io::Result<()> + Send + Sync>;
#[derive(Debug, Clone, Copy)]
pub struct PagerOptions {
    pub cache_pages: usize,
    pub max_value_bytes: usize,
}
impl Default for PagerOptions {
    fn default() -> Self {
        Self {
            cache_pages: 64,
            max_value_bytes: 16 * 1024 * 1024,
        }
    }
}
/// Pager-side resource settings derived from connection resource limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PagerLimits {
    pub max_cache_bytes: usize,
    pub free_reclaim_threshold: usize,
    pub free_reclaim_target: usize,
}
impl Default for PagerLimits {
    fn default() -> Self {
        Self {
            max_cache_bytes: 64 * 1024 * 1024,
            free_reclaim_threshold: 1024,
            free_reclaim_target: 256,
        }
    }
}
/// Live decode-cache and free-page accounting from one pager instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PagerStats {
    pub cached_pages: usize,
    pub cache_bytes: usize,
    pub cache_peak_bytes: usize,
    pub cache_limit_bytes: usize,
    pub free_pages: usize,
    pub reclaimed_pages: u64,
    pub free_reclaim_threshold: usize,
    pub free_reclaim_target: usize,
}
impl Default for PagerStats {
    fn default() -> Self {
        Self {
            cached_pages: 0,
            cache_bytes: 0,
            cache_peak_bytes: 0,
            cache_limit_bytes: PagerLimits::default().max_cache_bytes,
            free_pages: 0,
            reclaimed_pages: 0,
            free_reclaim_threshold: PagerLimits::default().free_reclaim_threshold,
            free_reclaim_target: PagerLimits::default().free_reclaim_target,
        }
    }
}
const PAGE_ALLOC_BYTES: usize =
    std::mem::size_of::<[u8; PAGE]>() + 2 * std::mem::size_of::<usize>();
const DECODED_ALLOC_BYTES: usize =
    std::mem::size_of::<ReadNode>() + 2 * std::mem::size_of::<usize>();
#[derive(Clone)]
struct ValueRef {
    page: PageId,
    len: u64,
    deleted: bool,
    inline: Option<Arc<[u8]>>,
}
#[derive(Clone)]
enum Node {
    Leaf(Vec<(Key, ValueRef)>),
    Branch(Vec<(Key, PageId)>),
}
struct CachedPage {
    bytes: Arc<[u8; PAGE]>,
    decoded: Option<Arc<ReadNode>>,
    tick: u64,
}
fn queue(kind: u8) -> usize {
    usize::from(matches!(kind, 2 | packed_nodes::BRANCH))
}
struct Inner {
    file: File,
    backend: Box<dyn IoBackend + Send>,
    factory: IoFactory,
    observer: Option<PagerObserver>,
    lock: Option<File>,
    cache: BTreeMap<PageId, CachedPage>,
    // Recency within leaf/overflow and branch pages. Scanning a large
    // value should not discard every routing page along the search path.
    recency: [BTreeSet<(u64, PageId)>; 2],
    tick: u64,
    options: PagerOptions,
    path: PathBuf,
    id: [u8; 16],
    shadow_failed: bool,
    /// Pages released by a committed transaction that no live snapshot reaches.
    free: BTreeSet<PageId>,
    // Recovery validates this page even when a more recent WAL root exists.
    // Exclude it from private reuse until the next durable checkpoint.
    checkpoint_page: PageId,
    /// Separate writers may still read pages of an earlier base root.
    writers: usize,
    /// Live snapshots include cursors on unpublished private roots.
    live: Arc<AtomicUsize>,
    /// Disk-engine shadow maps write only changed page regions.
    partial_pages: bool,
    cache_budget_bytes: usize,
    cache_peak_bytes: usize,
    free_reclaim_threshold: usize,
    free_reclaim_target: usize,
    reclaimed_pages: u64,
    /// Disk writer snapshots register shared page-lock presence while they
    /// exist, so a later writer (even after this connection closes) cannot
    /// overwrite pages they still reach.
    presence_on_snapshot: bool,
    presence_failed: bool,
}
impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(lock) = &self.lock {
            let _ = lock.unlock();
        }
    }
}
pub struct PagedMap {
    inner: Arc<Mutex<Inner>>,
    root: PageId,
    seq: u64,
    lsn: u64,
    poisoned: bool,
}
struct ReaderLease(File);
impl Drop for ReaderLease {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}
pub struct PagedSnapshot {
    inner: Arc<Mutex<Inner>>,
    root: PageId,
    pub commit_seq: u64,
    lsn: u64,
    live: Arc<AtomicUsize>,
    presence: Option<Arc<ReaderLease>>,
}
impl Clone for PagedSnapshot {
    fn clone(&self) -> Self {
        self.live.fetch_add(1, AtomicOrdering::SeqCst);
        Self {
            inner: self.inner.clone(),
            root: self.root,
            commit_seq: self.commit_seq,
            lsn: self.lsn,
            live: self.live.clone(),
            presence: self.presence.clone(),
        }
    }
}
impl Drop for PagedSnapshot {
    fn drop(&mut self) {
        self.live.fetch_sub(1, AtomicOrdering::SeqCst);
    }
}
pub struct RangeCursor {
    snapshot: PagedSnapshot,
    stack: Vec<(PageId, usize)>,
    pending: Option<(Arc<ReadNode>, std::ops::Range<usize>)>,
    reverse: bool,
    lower: Option<Key>,
    upper: Option<Key>,
    failed: bool,
}
/// An immutable root in this page file. Disk transactions journal this small
/// descriptor only after all pages reachable from it have been synced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PagerRoot {
    pub id: [u8; 16],
    pub root: u64,
    pub generation: u64,
    pub lsn: u64,
}

/// Private shadow root. Each edit appends immutable pages but does not publish
/// a manifest or retain a transaction-size in-memory change list.
pub(crate) struct PagerWrite {
    inner: Arc<Mutex<Inner>>,
    base: PagerRoot,
    current: PagerRoot,
    failed: bool,
    identity: Arc<()>,
    edits: ShadowPages,
    /// Keys touched by this transaction, bounded so row-delta records stay
    /// small; an overflow falls back to a root-only WAL frame.
    delta_keys: Vec<Key>,
    delta_overflow: bool,
}

#[derive(Default)]
struct ShadowPages {
    /// Replaced pages may still belong to the committed tree. Only a durable
    /// new root can release them. Savepoints restore this list with the root.
    garbage: Vec<PageId>,
    /// Pages allocated exclusively to this transaction, including allocations
    /// on abandoned savepoint branches. A full rollback can release only these.
    private: Vec<PageId>,
}
impl ShadowPages {
    fn track(&mut self, id: PageId) -> PageId {
        // Bound the extra space used for previews and abandoned transactions
        // to 64 KiB of page IDs. Larger leftovers can be recovered by vacuum.
        if self.private.len() < 8192 {
            self.private.push(id);
        }
        id
    }
}

#[derive(Clone)]
enum GarbageSave {
    // Public savepoints can restore a different branch of the same transaction.
    Full(Vec<PageId>),
    // SQL statement marks are scoped and always restored in stack order.
    Prefix(usize),
}

#[derive(Clone)]
pub(crate) struct PagerSavepoint {
    identity: Arc<()>,
    root: PagerRoot,
    garbage: GarbageSave,
}
fn err(kind: StorageErrorKind, text: impl Into<String>) -> StorageError {
    StorageError::new(kind, text)
}
fn corrupt(text: &str) -> StorageError {
    err(StorageErrorKind::Corruption, text)
}
fn observe_recovery(observer: Option<&PagerObserver>, barrier: PagerBarrier) -> StorageResult<()> {
    match observer {
        Some(observe) => observe(barrier).map_err(|e| err(StorageErrorKind::Io, e.to_string())),
        None => Ok(()),
    }
}
impl PagedMap {
    pub fn open(path: &Path, options: PagerOptions) -> StorageResult<Self> {
        Self::open_mode_root(
            path,
            options,
            OpenMode::OpenOrCreate,
            false,
            None,
            None,
            PagerLimits::default(),
        )
    }
    /// Open with a per-instance observer that also sees recovery boundaries.
    pub fn open_with_observer(
        path: &Path,
        options: PagerOptions,
        observer: Option<PagerObserver>,
    ) -> StorageResult<Self> {
        Self::open_mode_root(
            path,
            options,
            OpenMode::OpenOrCreate,
            false,
            None,
            observer,
            PagerLimits::default(),
        )
    }
    /// Exclusively create a store while holding the destination owner lock.
    pub fn create_new(path: &Path, options: PagerOptions) -> StorageResult<Self> {
        Self::open_mode_root(
            path,
            options,
            OpenMode::CreateNew,
            false,
            None,
            None,
            PagerLimits::default(),
        )
    }
    pub(crate) fn open_shadow_with_limits(
        path: &Path,
        options: PagerOptions,
        mode: OpenMode,
        root: Option<PagerRoot>,
        observer: Option<PagerObserver>,
        limits: PagerLimits,
    ) -> StorageResult<Self> {
        Self::open_mode_root(path, options, mode, true, root, observer, limits)
    }
    fn open_mode_root(
        path: &Path,
        options: PagerOptions,
        mode: OpenMode,
        shadow: bool,
        authoritative: Option<PagerRoot>,
        observer: Option<PagerObserver>,
        limits: PagerLimits,
    ) -> StorageResult<Self> {
        ensure_persistent_platform()?;
        if options.cache_pages == 0 || options.max_value_bytes == 0 {
            return Err(err(
                StorageErrorKind::Limit,
                "pager budgets must be positive",
            ));
        }
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
            .canonicalize()?;
        let path = parent.join(
            path.file_name()
                .ok_or_else(|| corrupt("pager filename missing"))?,
        );
        for candidate in [&path, &sidecar(&path, ".lock"), &sidecar(&path, ".root")] {
            if std::fs::symlink_metadata(candidate).is_ok_and(|m| m.file_type().is_symlink()) {
                return Err(corrupt("pager symlinks are not supported"));
            }
        }
        let lock_path = sidecar(&path, ".lock");
        // Disk-engine writers are serialized by the journal owner lock. They
        // do not hold the page lock, so concurrent read snapshots can keep a
        // shared page lock for their lifetime; page reuse then probes for it.
        let lock = if shadow && !mode.is_read_only() {
            Some(
                private_options()
                    .read(true)
                    .write(true)
                    .create(mode.can_create())
                    .truncate(false)
                    .open(&lock_path)?,
            )
        } else {
            Some(mode.lock(&lock_path)?)
        };
        let result = (|| {
            if shadow && authoritative.is_some() && !path.try_exists()? {
                return Err(corrupt("journal references a missing page file"));
            }
            if mode == OpenMode::CreateNew && sidecar(&path, ".root").try_exists()? {
                return Err(err(
                    StorageErrorKind::NotCommitted,
                    "root destination already exists",
                ));
            }
            let (mut file, fresh) = mode.file(&path)?;
            if fresh {
                let mut h = [0u8; PAGE];
                h[..8].copy_from_slice(b"RUSQLPG2");
                h[8..12].copy_from_slice(&1u32.to_le_bytes());
                h[12..16].copy_from_slice(&(PAGE as u32).to_le_bytes());
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_err(|e| corrupt(&e.to_string()))?
                    .as_nanos();
                h[16..32].copy_from_slice(&now.to_le_bytes());
                let crc = checksum(&h[..32]);
                h[32..36].copy_from_slice(&crc.to_le_bytes());
                file.write_all(&h)?;
                file.sync_all()?;
                sync_directory(&parent)?;
            }
            reject_file_alias(&file)?;
            let length = file.metadata()?.len();
            if length < PAGE as u64 {
                return Err(corrupt("truncated page file"));
            }
            file.seek(SeekFrom::Start(0))?;
            let mut h = [0u8; PAGE];
            file.read_exact(&mut h)?;
            if &h[..8] != b"RUSQLPG2"
                || u32at(&h, 8) != 1
                || u32at(&h, 12) != PAGE as u32
                || u32at(&h, 32) != checksum(&h[..32])
                || h[36..].iter().any(|&byte| byte != 0)
            {
                return Err(corrupt("invalid page file header"));
            }
            let mut id = [0; 16];
            id.copy_from_slice(&h[16..32]);
            let (root, seq, lsn) = if shadow {
                match authoritative {
                    Some(root) => {
                        if root.id != id {
                            return Err(corrupt("journal root belongs to another page file"));
                        }
                        (root.root, root.generation, root.lsn)
                    }
                    None => (0, 0, 0),
                }
            } else {
                match File::open(sidecar(&path, ".root")) {
                    Ok(file) => {
                        let mut m = Vec::with_capacity(53);
                        file.take(53).read_to_end(&mut m)?;
                        if m.len() != 52
                            || &m[..8] != b"RUSQLP2\0"
                            || m[8..24] != id
                            || u32at(&m, 48) != checksum(&m[..48])
                        {
                            return Err(corrupt("invalid root manifest"));
                        }
                        (u64at(&m, 24), u64at(&m, 32), u64at(&m, 40))
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound && length == PAGE as u64 => {
                        let factory: IoFactory = Arc::new(|file| Ok(Box::new(FileIo::new(file))));
                        atomic_replace_with(
                            &sidecar(&path, ".root"),
                            &manifest_bytes(id, 0, 0, 0),
                            &factory,
                            &|barrier| {
                                if let Some(observe) = observer.as_ref() {
                                    observe(PagerBarrier::Root(barrier))?;
                                }
                                Ok(())
                            },
                        )?;
                        (0, 0, 0)
                    }
                    Err(e) => return Err(e.into()),
                }
            };
            if root != 0
                && root
                    .checked_mul(PAGE as u64)
                    .and_then(|v| v.checked_add(PAGE as u64))
                    .is_none_or(|v| v > length)
            {
                return Err(corrupt("root page outside file"));
            }
            if length % PAGE as u64 != 0 && !mode.is_read_only() {
                observe_recovery(observer.as_ref(), PagerBarrier::RecoveryBeforeTruncate)?;
                file.set_len(length / PAGE as u64 * PAGE as u64)?;
                observe_recovery(observer.as_ref(), PagerBarrier::RecoveryAfterTruncate)?;
                file.sync_all()?;
                observe_recovery(observer.as_ref(), PagerBarrier::RecoveryAfterTruncateSync)?;
            }
            Ok((file, id, root, seq, lsn))
        })();
        match result {
            Ok((file, id, root, seq, lsn)) => {
                let factory: IoFactory = Arc::new(|file| Ok(Box::new(FileIo::new(file))));
                let backend = factory(file.try_clone()?)?;
                let inner = Inner {
                    file,
                    backend,
                    factory,
                    observer,
                    lock,
                    cache: BTreeMap::new(),
                    recency: Default::default(),
                    tick: 0,
                    options,
                    path,
                    id,
                    shadow_failed: false,
                    free: BTreeSet::new(),
                    checkpoint_page: 0,
                    writers: 0,
                    live: Arc::new(AtomicUsize::new(0)),
                    partial_pages: shadow,
                    cache_budget_bytes: limits.max_cache_bytes,
                    cache_peak_bytes: 0,
                    free_reclaim_threshold: limits.free_reclaim_threshold,
                    free_reclaim_target: limits
                        .free_reclaim_target
                        .min(limits.free_reclaim_threshold),
                    reclaimed_pages: 0,
                    presence_on_snapshot: shadow && !mode.is_read_only(),
                    presence_failed: false,
                };
                let db = Self {
                    inner: Arc::new(Mutex::new(inner)),
                    root,
                    seq,
                    lsn,
                    poisoned: false,
                };
                if root != 0 {
                    db.snapshot().node(root)?;
                }
                Ok(db)
            }
            Err(e) => {
                if let Some(lock) = &lock {
                    let _ = lock.unlock();
                }
                Err(e)
            }
        }
    }
    /// Offline compaction into a new destination. The source and pinned roots
    /// remain intact; replacing an open store in place is deliberately forbidden.
    pub fn vacuum_to(&self, destination: &Path) -> StorageResult<Self> {
        if destination.exists() {
            return Err(err(
                StorageErrorKind::NotCommitted,
                "vacuum destination already exists",
            ));
        }
        let options = self
            .inner
            .lock()
            .map_err(|_| corrupt("pager lock poisoned"))?
            .options;
        let mut output = Self::create_new(destination, options)?;
        for row in self.snapshot().scan(None, None) {
            let (key, value) = row?;
            output.put(key, value, self.lsn, self.lsn)?;
        }
        Ok(output)
    }
    pub fn set_backend_factory(&mut self, factory: IoFactory) -> StorageResult<()> {
        if self.poisoned {
            return Err(err(
                StorageErrorKind::OutcomeUnknown,
                "pager requires recovery",
            ));
        }
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| corrupt("pager lock poisoned"))?;
        inner.backend = factory(inner.file.try_clone()?)?;
        inner.factory = factory;
        Ok(())
    }
    pub fn set_observer(&mut self, observer: Option<PagerObserver>) -> StorageResult<()> {
        self.inner
            .lock()
            .map_err(|_| corrupt("pager lock poisoned"))?
            .observer = observer;
        Ok(())
    }
    pub fn is_poisoned(&self) -> bool {
        self.poisoned || self.inner.lock().map_or(true, |inner| inner.shadow_failed)
    }
    pub fn snapshot(&self) -> PagedSnapshot {
        let presence = acquire_presence(&self.inner);
        PagedSnapshot {
            live: register_live(&self.inner),
            inner: self.inner.clone(),
            root: self.root,
            commit_seq: self.seq,
            lsn: self.lsn,
            presence,
        }
    }
    pub(crate) fn root_descriptor(&self) -> StorageResult<PagerRoot> {
        Ok(PagerRoot {
            id: self
                .inner
                .lock()
                .map_err(|_| corrupt("pager lock poisoned"))?
                .id,
            root: self.root,
            generation: self.seq,
            lsn: self.lsn,
        })
    }
    /// Check that a checkpoint root names a checksummed page in this file with a
    /// valid page layout and identity. Older writers could recycle this page
    /// for another kind or generation. Keep accepting those valid headers.
    pub(crate) fn validate_root_page(&mut self, root: PagerRoot) -> StorageResult<()> {
        if root.root == 0 {
            return Ok(());
        }
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| corrupt("pager lock poisoned"))?;
        if root.id != inner.id {
            return Err(corrupt("root belongs to another page file"));
        }
        inner.read(root.root)?;
        inner.checkpoint_page = root.root;
        Ok(())
    }
    pub(crate) fn protect_checkpoint(&self, root: PagerRoot) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        debug_assert_eq!(inner.id, root.id);
        inner.checkpoint_page = root.root;
    }
    pub(crate) fn begin_shadow(&self) -> StorageResult<PagerWrite> {
        if self.is_poisoned() {
            return Err(err(
                StorageErrorKind::OutcomeUnknown,
                "pager requires recovery",
            ));
        }
        let base = self.root_descriptor()?;
        let generation = base
            .generation
            .checked_add(1)
            .ok_or_else(|| corrupt("page generation exhausted"))?;
        self.inner
            .lock()
            .map_err(|_| corrupt("pager lock poisoned"))?
            .writers += 1;
        Ok(PagerWrite {
            inner: self.inner.clone(),
            base,
            current: PagerRoot { generation, ..base },
            failed: false,
            identity: Arc::new(()),
            edits: ShadowPages::default(),
            delta_keys: Vec::new(),
            delta_overflow: false,
        })
    }
    pub(crate) fn snapshot_at(&self, root: PagerRoot) -> StorageResult<PagedSnapshot> {
        self.snapshot_at_with_presence(root, true)
    }
    /// Internal snapshot dropped before the pager closes; skips cross-process
    /// presence registration.
    pub(crate) fn snapshot_at_transient(&self, root: PagerRoot) -> StorageResult<PagedSnapshot> {
        self.snapshot_at_with_presence(root, false)
    }
    fn snapshot_at_with_presence(
        &self,
        root: PagerRoot,
        with_presence: bool,
    ) -> StorageResult<PagedSnapshot> {
        {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| corrupt("pager lock poisoned"))?;
            if root.id != inner.id {
                return Err(corrupt("root belongs to another page file"));
            }
            if root.root != 0 {
                inner.node_at(root.root, root.generation, root.lsn)?;
            }
        }
        Ok(PagedSnapshot {
            live: register_live(&self.inner),
            inner: self.inner.clone(),
            root: root.root,
            commit_seq: root.generation,
            lsn: root.lsn,
            presence: if with_presence {
                acquire_presence(&self.inner)
            } else {
                None
            },
        })
    }
    /// Called after the root descriptor has a durable journal receipt. Update
    /// the live root before attempting its redundant manifest, so a manifest
    /// failure cannot revoke the journal's committed decision.
    pub(crate) fn install_shadow(&mut self, root: PagerRoot) -> StorageResult<()> {
        self.root = root.root;
        self.seq = root.generation;
        self.lsn = root.lsn;
        self.poisoned = true;
        self.write_manifest(root)?;
        self.poisoned = false;
        Ok(())
    }
    /// Install the live root without publishing the redundant manifest. The
    /// journal root descriptor is authoritative; a later checkpoint, clean
    /// close or writable open repairs the older manifest.
    pub(crate) fn install_shadow_deferred(&mut self, root: PagerRoot) -> StorageResult<()> {
        let inner = self
            .inner
            .lock()
            .map_err(|_| corrupt("pager lock poisoned"))?;
        if root.id != inner.id {
            return Err(corrupt("root belongs to another page file"));
        }
        self.root = root.root;
        self.seq = root.generation;
        self.lsn = root.lsn;
        Ok(())
    }
    /// Atomically publish the redundant root manifest for `root`.
    pub(crate) fn write_manifest(&mut self, root: PagerRoot) -> StorageResult<()> {
        let inner = self
            .inner
            .lock()
            .map_err(|_| corrupt("pager lock poisoned"))?;
        if root.id != inner.id {
            return Err(corrupt("root belongs to another page file"));
        }
        inner.observe(PagerBarrier::BeforeRootPublish)?;
        atomic_replace_with(
            &sidecar(&inner.path, ".root"),
            &manifest_bytes(root.id, root.root, root.generation, root.lsn),
            &inner.factory,
            &|barrier| inner.observe_io(PagerBarrier::Root(barrier)),
        )
        .map_err(unknown)?;
        inner.observe(PagerBarrier::AfterRootPublish)?;
        Ok(())
    }
    pub fn cached_pages(&self) -> usize {
        self.inner.lock().map(|i| i.cache.len()).unwrap_or(0)
    }
    /// Current pager cache and free-page accounting.
    pub fn stats(&self) -> PagerStats {
        self.inner
            .lock()
            .map(|inner| inner.stats())
            .unwrap_or_default()
    }
    /// Update cache and free-page reclamation budgets on this pager.
    pub fn set_limits(&self, limits: PagerLimits) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.apply_limits(limits);
        }
    }
    /// Pages the live connection may reuse in place. Only the open handle has
    /// this list; a fresh process rebuilds it as transactions release pages.
    pub(crate) fn free_pages(&self) -> Vec<PageId> {
        self.inner
            .lock()
            .map(|inner| inner.free.iter().copied().collect())
            .unwrap_or_default()
    }
    pub fn put(
        &mut self,
        key: Key,
        value: Vec<u8>,
        page_lsn: u64,
        durable_lsn: u64,
    ) -> StorageResult<u64> {
        self.change(key, Some(value), page_lsn, durable_lsn)
    }
    pub fn remove(&mut self, key: Key, page_lsn: u64, durable_lsn: u64) -> StorageResult<u64> {
        self.change(key, None, page_lsn, durable_lsn)
    }
    fn change(
        &mut self,
        key: Key,
        value: Option<Vec<u8>>,
        page_lsn: u64,
        durable_lsn: u64,
    ) -> StorageResult<u64> {
        if self.poisoned {
            return Err(err(
                StorageErrorKind::OutcomeUnknown,
                "pager requires reopen after interrupted write",
            ));
        }
        if page_lsn > durable_lsn {
            return Err(err(
                StorageErrorKind::NotCommitted,
                "pageLSN exceeds durable WAL prefix",
            ));
        }
        if page_lsn < self.lsn {
            return Err(err(
                StorageErrorKind::NotCommitted,
                "pageLSN must not move backwards",
            ));
        }
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| corrupt("pager lock poisoned"))?;
        if value
            .as_ref()
            .is_some_and(|v| v.len() > inner.options.max_value_bytes)
        {
            return Err(err(StorageErrorKind::Limit, "value exceeds pager limit"));
        }
        // Any two separators must fit a branch, so future root promotion can
        // always reduce the number of children. A leaf-only fit is insufficient.
        if !key_fits(&key) {
            return Err(err(
                StorageErrorKind::Limit,
                "index key does not fit a page",
            ));
        }
        let next = self
            .seq
            .checked_add(1)
            .ok_or_else(|| corrupt("page generation exhausted"))?;
        self.poisoned = true;
        let reference = if let Some(value) = value {
            let mut next_page: PageId = 0;
            for chunk in value.chunks(PAYLOAD - 8).rev() {
                let mut bytes = next_page.to_le_bytes().to_vec();
                bytes.extend_from_slice(chunk);
                next_page = inner.append(3, &bytes, next, page_lsn)?;
            }
            ValueRef {
                page: next_page,
                len: value.len() as u64,
                deleted: false,
                inline: None,
            }
        } else {
            ValueRef {
                page: 0,
                len: 0,
                deleted: true,
                inline: None,
            }
        };
        let mut children = if self.root == 0 {
            write_nodes(
                &mut inner,
                Node::Leaf(vec![(key, reference)]),
                next,
                page_lsn,
                None,
            )?
        } else {
            insert(
                &mut inner, self.root, key, reference, next, page_lsn, 0, None,
            )?
        };
        while children.len() > 1 {
            children = write_nodes(&mut inner, Node::Branch(children), next, page_lsn, None)?;
        }
        let root = children[0].1;
        inner.observe(PagerBarrier::BeforeDataSync)?;
        inner.backend.sync_all().map_err(unknown)?;
        inner.observe(PagerBarrier::AfterDataSync)?;
        let mut manifest = b"RUSQLP2\0".to_vec();
        manifest.extend_from_slice(&inner.id);
        manifest.extend_from_slice(&root.to_le_bytes());
        manifest.extend_from_slice(&next.to_le_bytes());
        manifest.extend_from_slice(&page_lsn.to_le_bytes());
        manifest.extend_from_slice(&checksum(&manifest).to_le_bytes());
        inner.observe(PagerBarrier::BeforeRootPublish)?;
        atomic_replace_with(
            &sidecar(&inner.path, ".root"),
            &manifest,
            &inner.factory,
            &|barrier| inner.observe_io(PagerBarrier::Root(barrier)),
        )
        .map_err(unknown)?;
        inner.observe(PagerBarrier::AfterRootPublish)?;
        self.root = root;
        self.seq = next;
        self.lsn = page_lsn;
        self.poisoned = false;
        Ok(next)
    }
}

fn ensure_persistent_platform() -> StorageResult<()> {
    Ok(())
}
fn unknown(e: io::Error) -> StorageError {
    err(StorageErrorKind::OutcomeUnknown, e.to_string())
}
impl Inner {
    fn cached_bytes(&self) -> usize {
        self.cache.values().fold(0usize, |total, entry| {
            let decoded = entry.decoded.as_ref().map_or(0, |node| {
                DECODED_ALLOC_BYTES.saturating_add(node.heap_bytes())
            });
            total
                .saturating_add(PAGE_ALLOC_BYTES)
                .saturating_add(decoded)
        })
    }
    fn update_cache_peak(&mut self) {
        let used = self.cached_bytes();
        self.cache_peak_bytes = self.cache_peak_bytes.max(used);
    }
    /// Evict one unpinned cache entry, preferring the queue with spare room.
    /// Returns false when every candidate is pinned or excluded.
    fn evict_cache_entry(&mut self, exclude: Option<PageId>) -> bool {
        let reserved = self
            .options
            .cache_pages
            .div_ceil(8)
            .max(2)
            .min(self.options.cache_pages.div_ceil(2));
        let first = usize::from(self.recency[0].len() < reserved);
        for queue in [first, 1 - first] {
            let victim = self.recency[queue]
                .iter()
                .find(|(_, page)| {
                    Some(*page) != exclude
                        && self
                            .cache
                            .get(page)
                            .is_some_and(|entry| Arc::strong_count(&entry.bytes) == 1)
                })
                .copied();
            if let Some(key) = victim {
                self.recency[queue].remove(&key);
                self.cache.remove(&key.1);
                return true;
            }
        }
        false
    }
    fn apply_limits(&mut self, limits: PagerLimits) {
        self.cache_budget_bytes = limits.max_cache_bytes;
        self.free_reclaim_threshold = limits.free_reclaim_threshold;
        self.free_reclaim_target = limits
            .free_reclaim_target
            .min(limits.free_reclaim_threshold);
        while self.cached_bytes() > self.cache_budget_bytes && !self.cache.is_empty() {
            if !self.evict_cache_entry(None) {
                break;
            }
        }
    }
    fn stats(&self) -> PagerStats {
        PagerStats {
            cached_pages: self.cache.len(),
            cache_bytes: self.cached_bytes(),
            cache_peak_bytes: self.cache_peak_bytes.max(self.cached_bytes()),
            cache_limit_bytes: self.cache_budget_bytes,
            free_pages: self.free.len(),
            reclaimed_pages: self.reclaimed_pages,
            free_reclaim_threshold: self.free_reclaim_threshold,
            free_reclaim_target: self.free_reclaim_target,
        }
    }
    /// Truncate trailing free pages when the free list exceeds the configured
    /// threshold. Only pages no live reader can reach are eligible: callers
    /// invoke this while no snapshots are alive. Non-tail free pages remain on
    /// the free list for in-place reuse.
    fn reclaim_tail(&mut self) {
        if self.free.len() < self.free_reclaim_threshold {
            return;
        }
        let Ok(metadata) = self.file.metadata() else {
            return;
        };
        let length = metadata.len();
        if length <= PAGE as u64 || length % PAGE as u64 != 0 {
            return;
        }
        let mut last = length / PAGE as u64;
        let mut removed = Vec::new();
        while last > 1
            && self.free.len() > self.free_reclaim_target
            && self.free.contains(&(last - 1))
            && last - 1 != self.checkpoint_page
        {
            let page = last - 1;
            self.free.remove(&page);
            if let Some(entry) = self.cache.remove(&page) {
                self.recency[queue(entry.bytes[4])].remove(&(entry.tick, page));
            }
            removed.push(page);
            last -= 1;
        }
        if removed.is_empty() {
            return;
        }
        match self.backend.set_len(last * PAGE as u64) {
            Ok(()) => {
                self.reclaimed_pages = self.reclaimed_pages.saturating_add(removed.len() as u64);
            }
            Err(_) => {
                self.free.extend(removed);
            }
        }
    }
    fn observe_io(&self, barrier: PagerBarrier) -> io::Result<()> {
        if let Some(observer) = &self.observer {
            observer(barrier)?;
        }
        Ok(())
    }
    fn observe(&self, barrier: PagerBarrier) -> StorageResult<()> {
        self.observe_io(barrier).map_err(unknown)
    }
    fn read(&mut self, id: PageId) -> StorageResult<Arc<[u8; PAGE]>> {
        if id == 0 {
            return Err(corrupt("null page reference"));
        }
        self.tick = self.tick.wrapping_add(1);
        if let Some(page) = self.cache.get_mut(&id) {
            let queue = &mut self.recency[queue(page.bytes[4])];
            queue.remove(&(page.tick, id));
            page.tick = self.tick;
            queue.insert((self.tick, id));
            CACHE_HITS.fetch_add(1, AtomicOrdering::Relaxed);
            return Ok(page.bytes.clone());
        }
        CACHE_MISSES.fetch_add(1, AtomicOrdering::Relaxed);
        loop {
            let over_pages = self.cache.len() >= self.options.cache_pages;
            let over_bytes =
                self.cached_bytes().saturating_add(PAGE_ALLOC_BYTES) > self.cache_budget_bytes;
            if !over_pages && !over_bytes {
                break;
            }
            if self.cache.is_empty() {
                break;
            }
            if !self.evict_cache_entry(None) {
                return Err(err(
                    StorageErrorKind::Limit,
                    if over_bytes {
                        "resource budget exceeded: decode cache"
                    } else {
                        "all cached pages are pinned"
                    },
                ));
            }
        }
        if self.cached_bytes().saturating_add(PAGE_ALLOC_BYTES) > self.cache_budget_bytes {
            return Err(err(
                StorageErrorKind::Limit,
                "resource budget exceeded: decode cache",
            ));
        }
        let offset = id
            .checked_mul(PAGE as u64)
            .ok_or_else(|| corrupt("page offset overflow"))?;
        // The positional read already reports short files. Avoid a separate
        // stat syscall on every cache miss and classify EOF as corruption.
        if offset
            .checked_add(PAGE as u64)
            .is_none_or(|end| end > i64::MAX as u64)
        {
            return Err(corrupt("page outside file"));
        }
        let mut bytes = [0u8; PAGE];
        read_exact_at(self.backend.as_mut(), offset, &mut bytes).map_err(|error| {
            if error.kind() == io::ErrorKind::UnexpectedEof {
                corrupt("page outside file")
            } else {
                error.into()
            }
        })?;
        if &bytes[..4] != b"PGV2"
            || !matches!(bytes[4], 1..=5)
            || bytes[5..8].iter().any(|&byte| byte != 0)
            || u64at(&bytes, 8) != id
            || bytes[32..36].iter().any(|&byte| byte != 0)
            || u32at(&bytes, 36) as usize > PAYLOAD
            || u32at(&bytes, 40) != page_checksum(&bytes)
            || bytes[44..48].iter().any(|&byte| byte != 0)
        {
            return Err(corrupt("page identity/checksum mismatch"));
        }
        let page = Arc::new(bytes);
        self.cache.insert(
            id,
            CachedPage {
                bytes: page.clone(),
                decoded: None,
                tick: self.tick,
            },
        );
        self.recency[queue(page[4])].insert((self.tick, id));
        self.update_cache_peak();
        Ok(page)
    }
    fn append(
        &mut self,
        kind: u8,
        payload: &[u8],
        generation: u64,
        lsn: u64,
    ) -> StorageResult<PageId> {
        if payload.len() > PAYLOAD {
            return Err(err(StorageErrorKind::Limit, "page payload too large"));
        }
        let len = self.file.metadata()?.len();
        if len % PAGE as u64 != 0 {
            return Err(corrupt("incomplete tail requires reopen"));
        }
        let id = len / PAGE as u64;
        let page = encode_page(id, kind, payload, generation, lsn)?;
        self.observe(PagerBarrier::BeforePageWrite)?;
        if self.partial_pages {
            let next = len
                .checked_add(PAGE as u64)
                .ok_or_else(|| corrupt("page file length overflow"))?;
            self.backend.set_len(next).map_err(unknown)?;
            let used = 48 + payload.len();
            write_all_at(self.backend.as_mut(), len, &page[..used]).map_err(unknown)?;
        } else {
            write_all_at(self.backend.as_mut(), len, &page).map_err(unknown)?;
        }
        self.observe(PagerBarrier::AfterPageWrite)?;
        Ok(id)
    }
    fn overwrite(
        &mut self,
        id: PageId,
        kind: u8,
        payload: &[u8],
        generation: u64,
        lsn: u64,
    ) -> StorageResult<()> {
        if id == 0 {
            return Err(corrupt("null page reference"));
        }
        let offset = id
            .checked_mul(PAGE as u64)
            .ok_or_else(|| corrupt("page offset overflow"))?;
        let len = self.file.metadata()?.len();
        if offset.checked_add(PAGE as u64).is_none_or(|end| end > len) {
            return Err(corrupt("reused page outside file"));
        }
        let page = encode_page(id, kind, payload, generation, lsn)?;
        let mut old = [0u8; PAGE];
        let have_old =
            self.partial_pages && read_exact_at(self.backend.as_mut(), offset, &mut old).is_ok();
        self.observe(PagerBarrier::BeforePageWrite)?;
        if have_old {
            for (start, end) in [(0usize, 48usize), (48usize, PAGE)] {
                let mut first = start;
                while first < end && old[first] == page[first] {
                    first += 1;
                }
                if first == end {
                    continue;
                }
                let mut last = end;
                while last > first && old[last - 1] == page[last - 1] {
                    last -= 1;
                }
                write_all_at(
                    self.backend.as_mut(),
                    offset + first as u64,
                    &page[first..last],
                )
                .map_err(unknown)?;
            }
        } else {
            write_all_at(self.backend.as_mut(), offset, &page).map_err(unknown)?;
        }
        self.observe(PagerBarrier::AfterPageWrite)?;
        if let Some(entry) = self.cache.remove(&id) {
            self.recency[queue(entry.bytes[4])].remove(&(entry.tick, id));
        }
        Ok(())
    }
    fn node(&mut self, id: PageId) -> StorageResult<Node> {
        let page = self.read(id)?;
        // Writers need ownership of the edited node. Reuse the decoded copy
        // when a previous lookup warmed this path and no cursor retains it.
        if let Some(node) = self.cache.get_mut(&id).and_then(|p| p.decoded.take()) {
            match Arc::try_unwrap(node) {
                Ok(ReadNode::Full(node)) => return Ok(node),
                Err(shared) => {
                    if let ReadNode::Full(node) = shared.as_ref() {
                        return Ok(node.clone());
                    }
                }
                Ok(ReadNode::Flat(_)) => {}
            }
        }
        Self::decode_checked(
            id,
            page[4],
            &page[48..48 + u32at(page.as_ref(), 36) as usize],
        )
    }
    fn decode_checked(id: PageId, kind: u8, payload: &[u8]) -> StorageResult<Node> {
        let node = decode_node(kind, payload)?;
        if let Node::Branch(children) = &node {
            // Immutable children are allocated before their parent. This also
            // rejects cycles without maintaining an unbounded visited set.
            let mut seen = BTreeSet::new();
            if children
                .iter()
                .any(|(_, child)| *child >= id || !seen.insert(*child))
            {
                return Err(corrupt("child is duplicate or not older than parent"));
            }
        }
        if let Node::Leaf(entries) = &node {
            if entries.iter().any(|(_, value)| {
                value.page >= id || (value.page == 0 && value.inline.is_none()) != (value.len == 0)
            }) {
                return Err(corrupt("value reference is not older than its leaf"));
            }
        }
        Ok(node)
    }
    fn node_at(&mut self, id: PageId, seq: u64, lsn: u64) -> StorageResult<Arc<ReadNode>> {
        let page = self.read(id)?;
        if u64at(page.as_ref(), 16) > seq || u64at(page.as_ref(), 24) > lsn {
            return Err(corrupt("page exceeds snapshot frontier"));
        }
        // A cached parse never bypasses the requesting snapshot's frontier.
        if let Some(node) = self.cache.get(&id).and_then(|entry| entry.decoded.clone()) {
            return Ok(node);
        }
        let node = Arc::new(ReadNode::decode(
            id,
            page[4],
            &page[48..48 + u32at(page.as_ref(), 36) as usize],
        )?);
        let decoded_cost = DECODED_ALLOC_BYTES.saturating_add(node.heap_bytes());
        while self.cached_bytes().saturating_add(decoded_cost) > self.cache_budget_bytes
            && self.cache.len() > 1
        {
            if !self.evict_cache_entry(Some(id)) {
                break;
            }
        }
        if self.cached_bytes().saturating_add(decoded_cost) > self.cache_budget_bytes {
            return Err(err(
                StorageErrorKind::Limit,
                "resource budget exceeded: decode cache",
            ));
        }
        let entry = self.cache.get_mut(&id).expect("read populated cache");
        entry.decoded = Some(node.clone());
        self.update_cache_peak();
        Ok(node)
    }
    fn value(&mut self, r: &ValueRef, seq: u64, lsn: u64) -> StorageResult<Vec<u8>> {
        let len = usize::try_from(r.len).map_err(|_| corrupt("value length overflow"))?;
        if len > self.options.max_value_bytes {
            return Err(err(
                StorageErrorKind::Limit,
                "stored value exceeds load budget",
            ));
        }
        if let Some(bytes) = &r.inline {
            return Ok(bytes.to_vec());
        }
        let mut output = Vec::with_capacity(len);
        let mut id = r.page;
        let mut seen = 0;
        while id != 0 {
            seen += 1;
            if seen > len.div_ceil(PAYLOAD - 8).max(1) {
                return Err(corrupt("overflow chain cycle/length mismatch"));
            }
            let p = self.read(id)?;
            let n = u32at(p.as_ref(), 36) as usize;
            if u64at(p.as_ref(), 16) > seq || u64at(p.as_ref(), 24) > lsn {
                return Err(corrupt("overflow page exceeds snapshot frontier"));
            }
            if p[4] != 3 || n < 8 {
                return Err(corrupt("invalid overflow page"));
            }
            if output.len().checked_add(n - 8).is_none_or(|v| v > len) {
                return Err(corrupt("overflow value exceeds declared length"));
            }
            output.extend_from_slice(&p[56..48 + n]);
            let next = u64at(p.as_ref(), 48);
            if next >= id {
                return Err(corrupt("overflow chain is not backwards"));
            }
            id = next;
        }
        if output.len() != len {
            return Err(corrupt("incomplete overflow value"));
        }
        Ok(output)
    }
}
impl PagedSnapshot {
    /// Current pager cache and free-page accounting.
    pub fn stats(&self) -> PagerStats {
        self.inner
            .lock()
            .map(|inner| inner.stats())
            .unwrap_or_default()
    }
    /// Update cache and free-page reclamation budgets on this pager.
    pub fn set_limits(&self, limits: PagerLimits) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.apply_limits(limits);
        }
    }
    fn node(&self, id: PageId) -> StorageResult<Arc<ReadNode>> {
        self.inner
            .lock()
            .map_err(|_| corrupt("pager lock poisoned"))?
            .node_at(id, self.commit_seq, self.lsn)
    }
    pub fn get(&self, key: &[Value]) -> StorageResult<Option<Vec<u8>>> {
        let mut id = self.root;
        let mut depth = 0;
        while id != 0 {
            depth += 1;
            if depth > 64 {
                return Err(corrupt("tree depth/cycle limit exceeded"));
            }
            let node = self.node(id)?;
            if node.leaf() {
                let i = node.bound(key, false);
                if i == node.len() || !node.compare(i, key).is_eq() || node.value(i).deleted {
                    return Ok(None);
                }
                return self
                    .inner
                    .lock()
                    .map_err(|_| corrupt("pager lock poisoned"))?
                    .value(node.value(i), self.commit_seq, self.lsn)
                    .map(Some);
            }
            id = node.child(node.bound(key, true).saturating_sub(1));
        }
        Ok(None)
    }
    pub fn scan(&self, lower: Option<Key>, upper: Option<Key>) -> RangeCursor {
        RangeCursor {
            snapshot: self.clone(),
            stack: if self.root == 0 {
                vec![]
            } else {
                vec![(self.root, 0)]
            },
            pending: None,
            reverse: false,
            lower,
            upper,
            failed: false,
        }
    }
    /// Visit the same half-open range as scan, starting at the highest key.
    /// Only the search path and pending siblings are kept by the cursor.
    pub fn scan_reverse(&self, lower: Option<Key>, upper: Option<Key>) -> RangeCursor {
        let mut cursor = self.scan(lower, upper);
        cursor.reverse = true;
        cursor
    }
}
impl PagerWrite {
    pub(crate) fn base(&self) -> PagerRoot {
        self.base
    }
    pub(crate) fn generation(&self) -> u64 {
        self.current.generation
    }
    pub(crate) fn snapshot(&self) -> PagedSnapshot {
        self.snapshot_with_presence(true)
    }
    /// Internal snapshot dropped before the connection closes; skips the
    /// cross-process presence lock.
    pub(crate) fn snapshot_transient(&self) -> PagedSnapshot {
        self.snapshot_with_presence(false)
    }
    fn snapshot_with_presence(&self, with_presence: bool) -> PagedSnapshot {
        PagedSnapshot {
            live: register_live(&self.inner),
            inner: self.inner.clone(),
            root: self.current.root,
            commit_seq: self.current.generation,
            lsn: self.current.lsn,
            presence: if with_presence {
                acquire_presence(&self.inner)
            } else {
                None
            },
        }
    }
    pub(crate) fn savepoint(&self) -> PagerSavepoint {
        PagerSavepoint {
            identity: self.identity.clone(),
            root: self.current,
            garbage: GarbageSave::Full(self.edits.garbage.clone()),
        }
    }
    pub(crate) fn statement_savepoint(&self) -> PagerSavepoint {
        PagerSavepoint {
            identity: self.identity.clone(),
            root: self.current,
            garbage: GarbageSave::Prefix(self.edits.garbage.len()),
        }
    }
    pub(crate) fn restore(&mut self, savepoint: &PagerSavepoint) -> StorageResult<()> {
        if !Arc::ptr_eq(&self.identity, &savepoint.identity)
            || savepoint.root.generation != self.current.generation
        {
            return Err(corrupt("savepoint belongs to another transaction"));
        }
        if self.failed {
            return Err(err(
                StorageErrorKind::NotCommitted,
                "private page transaction failed",
            ));
        }
        match &savepoint.garbage {
            GarbageSave::Full(pages) => self.edits.garbage.clone_from(pages),
            GarbageSave::Prefix(n) if *n <= self.edits.garbage.len() => {
                self.edits.garbage.truncate(*n)
            }
            GarbageSave::Prefix(_) => return Err(corrupt("expired statement savepoint")),
        }
        self.current = savepoint.root;
        Ok(())
    }
    /// Take the bounded row-level keys recorded for the commit WAL delta
    /// frame. An overflow reports that the commit must fall back to a plain
    /// root record.
    pub(crate) fn take_delta_keys(&mut self) -> (Vec<Vec<Value>>, bool) {
        let overflow = self.delta_overflow;
        self.delta_overflow = false;
        (std::mem::take(&mut self.delta_keys), overflow)
    }
    /// Release pages orphaned by this transaction after its root descriptor
    /// is durable. Live snapshot readers may still reach shadow pages, so any
    /// reader suppresses reuse; those pages stay on disk for offline vacuum.
    /// `writer_limit` may be 2 for a rebased commit that supersedes its own
    /// still-open pager handle when no other writer transaction is active.
    pub(crate) fn release_freed(&mut self, writer_limit: usize) {
        if self.edits.garbage.is_empty() {
            return;
        }
        if let Ok(mut inner) = self.inner.lock() {
            if inner.writers <= writer_limit.max(1)
                && inner.live.load(AtomicOrdering::SeqCst) == 0
                && !inner.presence_failed
                && no_external_readers(&inner.path)
            {
                inner.free.extend(self.edits.garbage.drain(..));
                inner.reclaim_tail();
            } else {
                // An external read snapshot may still reach these pages; keep
                // them on disk for offline vacuum instead of overwriting them.
                self.edits.garbage.clear();
            }
        }
    }
    pub(crate) fn change(&mut self, key: Key, value: Option<Vec<u8>>) -> StorageResult<()> {
        self.change_private(key, value).map_err(|mut error| {
            // Private pages have no journal decision yet. Partial physical I/O
            // may fence this store, but cannot have committed a logical root.
            if error.kind == StorageErrorKind::OutcomeUnknown {
                error.kind = StorageErrorKind::NotCommitted;
            }
            error
        })
    }
    fn change_private(&mut self, key: Key, value: Option<Vec<u8>>) -> StorageResult<()> {
        if self.failed {
            return Err(err(
                StorageErrorKind::NotCommitted,
                "private page transaction failed",
            ));
        }
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| corrupt("pager lock poisoned"))?;
        if value
            .as_ref()
            .is_some_and(|v| v.len() > inner.options.max_value_bytes)
        {
            return Err(err(StorageErrorKind::Limit, "value exceeds pager limit"));
        }
        if !key_fits(&key) {
            return Err(err(
                StorageErrorKind::Limit,
                "index key does not fit a page",
            ));
        }
        if self.delta_overflow || self.delta_keys.len() >= MAX_DELTA_KEYS {
            self.delta_overflow = true;
        } else {
            self.delta_keys.push(key.clone());
        }
        // Shadow pages are unreachable from a committed root until their root
        // descriptor is journaled. Their sequence is already fixed; the WAL
        // LSN is not needed to order private page writes.
        self.failed = true;
        let reference = write_value(&mut inner, value, self.current, &mut self.edits)?;
        let mut children = if self.current.root == 0 {
            write_nodes(
                &mut inner,
                Node::Leaf(vec![(key, reference)]),
                self.current.generation,
                self.current.lsn,
                Some(&mut self.edits),
            )?
        } else {
            insert(
                &mut inner,
                self.current.root,
                key,
                reference,
                self.current.generation,
                self.current.lsn,
                0,
                Some(&mut self.edits),
            )?
        };
        while children.len() > 1 {
            children = write_nodes(
                &mut inner,
                Node::Branch(children),
                self.current.generation,
                self.current.lsn,
                Some(&mut self.edits),
            )?;
        }
        self.current.root = children[0].1;
        self.failed = false;
        Ok(())
    }
    pub(crate) fn prepare(&mut self) -> StorageResult<PagerRoot> {
        self.prepare_with_sync(true)
    }
    /// Prepare the private root. When `sync` is false (PRAGMA synchronous=OFF)
    /// page writes are published without a device flush; the journal durability
    /// policy still controls when the commit becomes durable.
    pub(crate) fn prepare_with_sync(&mut self, sync: bool) -> StorageResult<PagerRoot> {
        // Before the descriptor can reach the WAL or a migration checkpoint,
        // permanently disarm rollback reuse. A failed publication may have
        // an unknown outcome. Only release_freed may reclaim pages from here.
        self.edits.private.clear();
        if self.failed {
            return Err(err(
                StorageErrorKind::NotCommitted,
                "private page transaction failed",
            ));
        }
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| corrupt("pager lock poisoned"))?;
        if sync {
            inner
                .observe_io(PagerBarrier::BeforeDataSync)
                .map_err(|e| err(StorageErrorKind::NotCommitted, e.to_string()))?;
            inner
                .backend
                .sync_all()
                .map_err(|e| err(StorageErrorKind::NotCommitted, e.to_string()))?;
            inner
                .observe_io(PagerBarrier::AfterDataSync)
                .map_err(|e| err(StorageErrorKind::NotCommitted, e.to_string()))?;
        }
        Ok(self.current)
    }
}
impl Drop for PagerWrite {
    fn drop(&mut self) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.writers -= 1;
            if self.failed {
                inner.shadow_failed = true;
            } else if !self.edits.private.is_empty()
                && !inner.shadow_failed
                && inner.live.load(AtomicOrdering::SeqCst) == 0
            {
                // An unpublished snapshot may outlive its writer. Never
                // overwrite a page that a cursor could still reach.
                inner.free.extend(self.edits.private.drain(..));
            }
            if inner.writers == 0 && inner.live.load(AtomicOrdering::SeqCst) == 0 {
                inner.reclaim_tail();
            }
        }
    }
}
impl Iterator for RangeCursor {
    type Item = StorageResult<(Key, Vec<u8>)>;
    fn next(&mut self) -> Option<Self::Item> {
        self.next_entry(|snapshot, key, r| {
            let bytes = snapshot
                .inner
                .lock()
                .map_err(|_| corrupt("pager lock poisoned"))?
                .value(r, snapshot.commit_seq, snapshot.lsn)?;
            Ok((key.into_owned(), bytes))
        })
    }
}
impl RangeCursor {
    /// Visit a live leaf entry without reading its overflow chain. The key
    /// borrow ends before the next cursor advance.
    pub(crate) fn next_size<T>(
        &mut self,
        map: impl FnOnce(&[Value], u64) -> T,
    ) -> Option<StorageResult<T>> {
        self.next_entry(|_, key, r| Ok(map(key.as_ref(), r.len)))
    }
    fn next_entry<T>(
        &mut self,
        map: impl FnOnce(&PagedSnapshot, std::borrow::Cow<'_, [Value]>, &ValueRef) -> StorageResult<T>,
    ) -> Option<StorageResult<T>> {
        if self.failed {
            return None;
        }
        loop {
            if let Some((node, positions)) = &mut self.pending {
                let next = if self.reverse {
                    positions.next_back()
                } else {
                    positions.next()
                };
                let Some(i) = next else {
                    self.pending = None;
                    continue;
                };
                let r = node.value(i);
                if r.deleted {
                    continue;
                }
                let result = map(&self.snapshot, node.key(i), r);
                if result.is_err() {
                    self.failed = true;
                }
                return Some(result);
            }
            let (id, depth) = self.stack.pop()?;
            if depth > 64 {
                self.failed = true;
                return Some(Err(corrupt("tree depth/cycle limit exceeded")));
            }
            let node = match self.snapshot.node(id) {
                Ok(node) => node,
                Err(e) => {
                    self.failed = true;
                    return Some(Err(e));
                }
            };
            let end = self
                .upper
                .as_ref()
                .map_or(node.len(), |key| node.bound(key, false));
            if node.leaf() {
                let first = self.lower.as_ref().map_or(0, |key| node.bound(key, false));
                self.pending = Some((node, first..end));
            } else {
                let first = self
                    .lower
                    .as_ref()
                    .map_or(0, |key| node.bound(key, true).saturating_sub(1));
                // The stack is LIFO. In reverse order, visit the last child first.
                let children = (first..end).map(|i| (node.child(i), depth + 1));
                if self.reverse {
                    self.stack.extend(children);
                } else {
                    self.stack.extend(children.rev());
                }
                if self.stack.len() > 4096 {
                    self.failed = true;
                    return Some(Err(corrupt("tree traversal stack limit")));
                }
            }
        }
    }
}
#[allow(clippy::too_many_arguments)]
fn insert(
    inner: &mut Inner,
    id: PageId,
    key: Key,
    value: ValueRef,
    generation: u64,
    lsn: u64,
    depth: usize,
    mut edits: Option<&mut ShadowPages>,
) -> StorageResult<Vec<(Key, PageId)>> {
    if depth > 64 {
        return Err(corrupt("tree insertion depth/cycle limit"));
    }
    let node = match inner.node(id)? {
        Node::Leaf(mut entries) => {
            match entries.binary_search_by(|(k, _)| k.cmp(&key)) {
                Ok(i) => {
                    if let Some(edit) = &mut edits {
                        let old = std::mem::replace(&mut entries[i].1, value);
                        free_value_chain(inner, &old, &mut edit.garbage)?;
                        edit.garbage.push(id);
                    } else {
                        entries[i].1 = value;
                    }
                }
                Err(i) => {
                    entries.insert(i, (key, value));
                    if let Some(edit) = &mut edits {
                        edit.garbage.push(id);
                    }
                }
            }
            if edits.is_some() && entries.iter().any(|(_, value)| !value.deleted) {
                entries.retain(|(_, value)| !value.deleted);
            }
            Node::Leaf(entries)
        }
        Node::Branch(mut children) => {
            let i = children
                .partition_point(|(k, _)| k <= &key)
                .saturating_sub(1);
            let split = insert(
                inner,
                children[i].1,
                key,
                value,
                generation,
                lsn,
                depth + 1,
                edits.as_deref_mut(),
            )?;
            children.splice(i..=i, split);
            if let Some(edit) = &mut edits {
                edit.garbage.push(id);
            }
            Node::Branch(children)
        }
    };
    write_nodes(inner, node, generation, lsn, edits)
}
fn write_value(
    inner: &mut Inner,
    value: Option<Vec<u8>>,
    root: PagerRoot,
    edits: &mut ShadowPages,
) -> StorageResult<ValueRef> {
    let reference = if value
        .as_ref()
        .is_some_and(|v| !v.is_empty() && v.len() <= packed_nodes::INLINE)
    {
        let value = value.unwrap();
        ValueRef {
            page: 0,
            len: value.len() as u64,
            deleted: false,
            inline: Some(Arc::from(value)),
        }
    } else if let Some(value) = value {
        let mut page: u64 = 0;
        for chunk in value.chunks(PAYLOAD - 8).rev() {
            let mut bytes = page.to_le_bytes().to_vec();
            bytes.extend_from_slice(chunk);
            page = alloc_page(
                inner,
                3,
                &bytes,
                page,
                root.generation,
                root.lsn,
                Some(edits),
            )?;
        }
        ValueRef {
            page,
            len: value.len() as u64,
            deleted: false,
            inline: None,
        }
    } else {
        ValueRef {
            page: 0,
            len: 0,
            deleted: true,
            inline: None,
        }
    };
    Ok(reference)
}
fn write_nodes(
    inner: &mut Inner,
    node: Node,
    generation: u64,
    lsn: u64,
    mut edits: Option<&mut ShadowPages>,
) -> StorageResult<Vec<(Key, PageId)>> {
    // A map opened on a mixed tree must retain inline values when copying
    // a leaf through the standalone write API as well.
    let inline = matches!(&node, Node::Leaf(entries) if entries.iter().any(|(_, value)| value.inline.is_some()));
    let (kind, data) = if edits.is_some() || inline {
        packed_nodes::encode(&node)?
    } else {
        encode_node(&node)?
    };
    if data.len() <= PAYLOAD {
        let key = first_key(&node);
        let min = node_min(&node);
        let id = alloc_page(inner, kind, &data, min, generation, lsn, edits)?;
        return Ok(vec![(key, id)]);
    }
    let (a, b) = match node {
        Node::Leaf(mut entries) => {
            let rest = entries.split_off(entries.len() / 2);
            (Node::Leaf(entries), Node::Leaf(rest))
        }
        Node::Branch(mut entries) => {
            let rest = entries.split_off(entries.len() / 2);
            (Node::Branch(entries), Node::Branch(rest))
        }
    };
    let mut output = write_nodes(inner, a, generation, lsn, edits.as_deref_mut())?;
    output.extend(write_nodes(inner, b, generation, lsn, edits)?);
    Ok(output)
}
/// Highest page referenced by a node. Reused page ids must stay above it so
/// immutable-child ordering invariants keep holding after in-place reuse.
fn node_min(node: &Node) -> PageId {
    match node {
        Node::Leaf(entries) => entries
            .iter()
            .map(|(_, r)| if r.deleted { 0 } else { r.page })
            .max()
            .unwrap_or(0),
        Node::Branch(children) => children.iter().map(|(_, id)| *id).max().unwrap_or(0),
    }
}
/// Allocate a page: reuse the smallest free page above `min` when allowed,
/// otherwise append to the file.
fn alloc_page(
    inner: &mut Inner,
    kind: u8,
    payload: &[u8],
    min: PageId,
    generation: u64,
    lsn: u64,
    edits: Option<&mut ShadowPages>,
) -> StorageResult<PageId> {
    if payload.len() > PAYLOAD {
        return Err(err(StorageErrorKind::Limit, "page payload too large"));
    }
    if let Some(edits) = edits {
        if let Some(id) = inner
            .free
            .range((RangeBound::Excluded(min), RangeBound::Unbounded))
            .find(|&&id| id != inner.checkpoint_page)
            .copied()
        {
            inner.free.remove(&id);
            inner.overwrite(id, kind, payload, generation, lsn)?;
            return Ok(edits.track(id));
        }
        let id = inner.append(kind, payload, generation, lsn)?;
        return Ok(edits.track(id));
    }
    inner.append(kind, payload, generation, lsn)
}
/// Collect every overflow page of a replaced value so it can be reclaimed.
fn free_value_chain(
    inner: &mut Inner,
    value: &ValueRef,
    garbage: &mut Vec<PageId>,
) -> StorageResult<()> {
    if value.deleted || value.page == 0 {
        return Ok(());
    }
    let limit = usize::try_from(value.len)
        .unwrap_or(usize::MAX)
        .div_ceil(PAYLOAD - 8)
        .max(1);
    let mut id = value.page;
    let mut seen = 0usize;
    while id != 0 {
        seen += 1;
        if seen > limit {
            return Err(corrupt("overflow chain cycle/length mismatch"));
        }
        garbage.push(id);
        let p = inner.read(id)?;
        if p[4] != 3 {
            return Err(corrupt("invalid overflow page"));
        }
        let next = u64at(p.as_ref(), 48);
        if next >= id {
            return Err(corrupt("overflow chain is not backwards"));
        }
        id = next;
    }
    Ok(())
}
/// Register this disk-writer snapshot in the shared page owner lock. Ordinary
/// snapshots from the connection use it to mark page reachability across
/// connections and after the writer handle closes. If registration fails the
/// pager disables page reuse for its lifetime instead of guessing.
fn acquire_presence(inner: &Arc<Mutex<Inner>>) -> Option<Arc<ReaderLease>> {
    let (needed, path) = {
        let guard = inner.lock().ok()?;
        (guard.presence_on_snapshot, guard.path.clone())
    };
    if !needed {
        return None;
    }
    let lock_path = sidecar(&path, ".lock");
    if let Ok(file) = private_options().read(true).open(&lock_path) {
        if file.lock_shared().is_ok() {
            return Some(Arc::new(ReaderLease(file)));
        }
    }
    // Registration failed. Disable reuse for this pager and fall back to a
    // shared lock on the pager's own page-lock descriptor so snapshots that
    // outlive this connection still block page reuse in later writers.
    if let Ok(mut guard) = inner.lock() {
        guard.presence_failed = true;
        if let Some(lock) = &guard.lock {
            let _ = lock.lock_shared();
        }
    }
    None
}
/// True when no external process or reader connection holds the page owner
/// lock. Readers keep it shared for their snapshot lifetime; a writer probe
/// takes it exclusively only for this check and never holds it afterwards.
fn no_external_readers(page_path: &Path) -> bool {
    let lock_path = sidecar(page_path, ".lock");
    let Ok(file) = private_options().read(true).write(true).open(&lock_path) else {
        return false;
    };
    if file.try_lock().is_err() {
        return false;
    }
    let _ = file.unlock();
    true
}
fn register_live(inner: &Arc<Mutex<Inner>>) -> Arc<AtomicUsize> {
    let live = match inner.lock() {
        Ok(inner) => inner.live.clone(),
        Err(_) => Arc::new(AtomicUsize::new(0)),
    };
    live.fetch_add(1, AtomicOrdering::SeqCst);
    live
}
fn first_key(node: &Node) -> Key {
    match node {
        Node::Leaf(e) => e[0].0.clone(),
        Node::Branch(e) => e[0].0.clone(),
    }
}
// Keep the separator limit identical across individual, batched and legacy
// writes. The packed form never uses more bytes than the original format.
pub(crate) fn key_fits(key: &[Value]) -> bool {
    let mut left = (PAYLOAD - 4) / 2 - 8 - 4;
    for value in key {
        let Some(remaining) = left.checked_sub(value.encoded_len().saturating_add(4)) else {
            return false;
        };
        left = remaining;
    }
    true
}
fn encode_key(key: &[Value]) -> StorageResult<Vec<u8>> {
    let mut b = Vec::new();
    b.extend_from_slice(&(key.len() as u32).to_le_bytes());
    for v in key {
        let s = v.encode();
        let n = u32::try_from(s.len())
            .map_err(|_| err(StorageErrorKind::Limit, "key value too large"))?;
        b.extend_from_slice(&n.to_le_bytes());
        b.extend_from_slice(s.as_bytes());
    }
    Ok(b)
}
fn encode_node(node: &Node) -> StorageResult<(u8, Vec<u8>)> {
    let mut b = Vec::new();
    match node {
        Node::Leaf(entries) => {
            b.extend_from_slice(&(entries.len() as u32).to_le_bytes());
            for (key, r) in entries {
                b.extend(encode_key(key)?);
                b.extend_from_slice(&r.page.to_le_bytes());
                b.extend_from_slice(&r.len.to_le_bytes());
                b.push(u8::from(r.deleted));
            }
            Ok((1, b))
        }
        Node::Branch(entries) => {
            b.extend_from_slice(&(entries.len() as u32).to_le_bytes());
            for (key, id) in entries {
                b.extend(encode_key(key)?);
                b.extend_from_slice(&id.to_le_bytes());
            }
            Ok((2, b))
        }
    }
}
struct Decoder<'a> {
    bytes: &'a [u8],
    at: usize,
}
impl<'a> Decoder<'a> {
    fn take(&mut self, n: usize) -> StorageResult<&'a [u8]> {
        let end = self
            .at
            .checked_add(n)
            .filter(|e| *e <= self.bytes.len())
            .ok_or_else(|| corrupt("truncated page record"))?;
        let s = &self.bytes[self.at..end];
        self.at = end;
        Ok(s)
    }
    fn u32(&mut self) -> StorageResult<u32> {
        Ok(u32at(self.take(4)?, 0))
    }
    fn u64(&mut self) -> StorageResult<u64> {
        Ok(u64at(self.take(8)?, 0))
    }
    fn key(&mut self) -> StorageResult<Key> {
        let n = self.u32()? as usize;
        if n > self.bytes.len() / 4 {
            return Err(corrupt("invalid key arity"));
        }
        let mut key = Vec::with_capacity(n);
        for _ in 0..n {
            let length = self.u32()? as usize;
            let s = std::str::from_utf8(self.take(length)?)
                .map_err(|_| corrupt("invalid key encoding"))?;
            key.push(Value::decode(s).map_err(|e| corrupt(&e.to_string()))?);
        }
        Ok(key)
    }
}
fn decode_node(kind: u8, data: &[u8]) -> StorageResult<Node> {
    if matches!(kind, packed_nodes::LEAF | packed_nodes::BRANCH) {
        return packed_nodes::decode(kind, data);
    }
    let mut d = Decoder { bytes: data, at: 0 };
    let n = d.u32()? as usize;
    if n == 0 || n > PAYLOAD / 8 {
        return Err(corrupt("invalid tree node count"));
    }
    let mut previous: Option<Key> = None;
    let mut leaf = Vec::new();
    let mut children = Vec::new();
    for _ in 0..n {
        let key = d.key()?;
        if !key_fits(&key) {
            return Err(corrupt("stored key exceeds separator limit"));
        }
        if previous.as_ref().is_some_and(|p| p >= &key) {
            return Err(corrupt("unordered/duplicate tree keys"));
        }
        previous = Some(key.clone());
        let page = d.u64()?;
        match kind {
            1 => {
                let len = d.u64()?;
                let flag = d.take(1)?[0];
                if flag > 1 || (flag == 1 && (page != 0 || len != 0)) {
                    return Err(corrupt("invalid value reference"));
                }
                leaf.push((
                    key,
                    ValueRef {
                        page,
                        len,
                        deleted: flag == 1,
                        inline: None,
                    },
                ));
            }
            2 => {
                if page == 0 {
                    return Err(corrupt("null child page"));
                }
                children.push((key, page));
            }
            _ => return Err(corrupt("invalid tree page type")),
        }
    }
    if d.at != data.len() {
        return Err(corrupt("trailing tree node bytes"));
    }
    if kind == 1 {
        Ok(Node::Leaf(leaf))
    } else {
        Ok(Node::Branch(children))
    }
}
fn encode_page(
    id: PageId,
    kind: u8,
    payload: &[u8],
    generation: u64,
    lsn: u64,
) -> StorageResult<[u8; PAGE]> {
    if payload.len() > PAYLOAD {
        return Err(err(StorageErrorKind::Limit, "page payload too large"));
    }
    let mut page = [0u8; PAGE];
    page[..4].copy_from_slice(b"PGV2");
    page[4] = kind;
    page[8..16].copy_from_slice(&id.to_le_bytes());
    page[16..24].copy_from_slice(&generation.to_le_bytes());
    page[24..32].copy_from_slice(&lsn.to_le_bytes());
    page[36..40].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    page[48..48 + payload.len()].copy_from_slice(payload);
    let crc = checksum(&page); // The checksum field is still zero.
    page[40..44].copy_from_slice(&crc.to_le_bytes());
    Ok(page)
}
fn page_checksum(b: &[u8; PAGE]) -> u32 {
    let head = super::wal::extend_checksum(checksum(&b[..40]), &[0; 4]);
    super::wal::extend_checksum(head, &b[44..])
}
fn u32at(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + 4].try_into().expect("checked page layout"))
}
fn u64at(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(b[i..i + 8].try_into().expect("checked page layout"))
}
fn manifest_bytes(id: [u8; 16], root: u64, seq: u64, lsn: u64) -> Vec<u8> {
    let mut b = b"RUSQLP2\0".to_vec();
    b.extend_from_slice(&id);
    b.extend_from_slice(&root.to_le_bytes());
    b.extend_from_slice(&seq.to_le_bytes());
    b.extend_from_slice(&lsn.to_le_bytes());
    b.extend_from_slice(&checksum(&b).to_le_bytes());
    b
}
