//! Versioned, checksummed redo log. Acknowledgements follow a successful sync.
//!
//! One owner holds the persistent sidecar lock. Checkpoint replacement precedes
//! WAL rotation, so either old or new WAL is sufficient after an interruption.
//! This layer stores opaque transaction bytes; SQL atomicity belongs to v2.
use super::io::{write_all_at, FileIo, IoBackend};
use super::verify::StorageReport;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

const MAGIC: &[u8; 8] = b"RUSQLW2\0";
const CHECKPOINT_MAGIC: &[u8; 8] = b"RUSQLC2\0";
const HEADER: usize = 64;
const FRAME: usize = 40;
const TRAILER: usize = 24;
static TEMP_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StorageErrorKind {
    NotCommitted,
    OutcomeUnknown,
    Corruption,
    Busy,
    Limit,
    Io,
    Conflict,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StorageError {
    pub kind: StorageErrorKind,
    pub message: String,
}
impl StorageError {
    pub fn new(kind: StorageErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}
impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl std::error::Error for StorageError {}
impl From<io::Error> for StorageError {
    fn from(e: io::Error) -> Self {
        Self::new(StorageErrorKind::Io, e.to_string())
    }
}
pub type StorageResult<T> = Result<T, StorageError>;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommitReceipt {
    pub tx_id: u64,
    pub commit_seq: u64,
    pub durable_lsn: u64,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommittedRecord {
    pub tx_id: u64,
    pub commit_seq: u64,
    pub payload: Vec<u8>,
}
#[derive(Clone, Debug, Default)]
pub struct Recovery {
    pub checkpoint: Option<Vec<u8>>,
    pub checkpoint_seq: u64,
    pub commits: Vec<CommittedRecord>,
}

/// A per-instance hook used for deterministic fault/crash tests. It never
/// changes process-global environment or the ordering of the actual barriers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WalBarrier {
    BeforeWrite,
    AfterHeader,
    AfterPayload,
    AfterMarker,
    BeforeSync,
    AfterSync,
    BeforeCheckpointPublish,
    Checkpoint(ReplaceBarrier),
    AfterCheckpointPublish,
    BeforeWalRotation,
    Rotation(ReplaceBarrier),
    AfterWalRotation,
    RecoveryBeforeTruncate,
    RecoveryAfterTruncate,
    RecoveryAfterTruncateSync,
}
/// Every physical boundary in an atomic sidecar replacement. Observers are
/// local to the owning store; a callback error fences further mutation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplaceBarrier {
    BeforeWrite,
    AfterWrite,
    BeforeSync,
    AfterSync,
    BeforeRename,
    AfterRename,
    BeforeDirectorySync,
    AfterDirectorySync,
}
pub type IoFactory = Arc<dyn Fn(File) -> io::Result<Box<dyn IoBackend + Send>> + Send + Sync>;
pub type Observer = Arc<dyn Fn(WalBarrier) -> io::Result<()> + Send + Sync>;
type ReplayVisitor<'a> = dyn FnMut(u64, u64, u64, &[u8]) -> StorageResult<()> + 'a;

/// One policy for both the journal and the pager. A shared reader must
/// never create a lock file, initialize a store or repair recovery tails.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum OpenMode {
    OpenOrCreate,
    CreateNew,
    Existing,
    ReadOnly,
    /// Read-only snapshot that coexists with a disk writer. It holds a shared
    /// page owner lock and serializes only the journal scan with the commit gate.
    ReadOnlyCoexist,
}
impl OpenMode {
    pub(crate) fn can_create(self) -> bool {
        matches!(self, Self::OpenOrCreate | Self::CreateNew)
    }
    pub(crate) fn is_read_only(self) -> bool {
        matches!(self, Self::ReadOnly | Self::ReadOnlyCoexist)
    }
    pub(crate) fn lock(self, path: &Path) -> StorageResult<File> {
        let lock = private_options()
            .read(true)
            .write(!self.is_read_only())
            .create(self.can_create())
            .truncate(false)
            .open(path)?;
        if self == Self::ReadOnlyCoexist {
            // A writer probes this lock exclusively for a few instructions when
            // deciding page reuse; retry briefly so that probe does not surface
            // as a spurious Busy. A legacy writer holding it for its lifetime
            // still reports Busy after the short grace period.
            let started = std::time::Instant::now();
            loop {
                match lock.try_lock_shared() {
                    Ok(()) => break,
                    Err(std::fs::TryLockError::WouldBlock)
                        if started.elapsed() < std::time::Duration::from_millis(50) =>
                    {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                    Err(e) => {
                        return Err(StorageError::new(
                            StorageErrorKind::Busy,
                            format!("database lock unavailable: {e}"),
                        ));
                    }
                }
            }
            return Ok(lock);
        }
        let locked: io::Result<()> = if self == Self::ReadOnly {
            lock.try_lock_shared()
                .map_err(|e| io::Error::other(e.to_string()))
        } else {
            lock.try_lock().map_err(|e| io::Error::other(e.to_string()))
        };
        locked.map_err(|e| {
            StorageError::new(
                StorageErrorKind::Busy,
                format!("database lock unavailable: {e}"),
            )
        })?;
        Ok(lock)
    }
    /// Return the handle and whether a header needs to be initialized.
    pub(crate) fn file(self, path: &Path) -> StorageResult<(File, bool)> {
        if self.can_create() {
            match private_options()
                .read(true)
                .write(true)
                .create_new(true)
                .open(path)
            {
                Ok(file) => return Ok((file, true)),
                Err(e)
                    if self == Self::OpenOrCreate && e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }
        let file = private_options()
            .read(true)
            .write(!self.is_read_only())
            .open(path)?;
        Ok((file, false))
    }
}

/// Holds the transient disk commit gate. The lock is released on drop even
/// when a commit or recovery path returns early with an error.
struct GateHold(Arc<File>);
impl Drop for GateHold {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}
/// A stalled writer or reader must not block another connection forever. Gate
/// sections are short, so a bounded wait tolerates scheduling delays and probe
/// races without hanging the caller; actual timeouts report `Busy`.
const GATE_WAIT: std::time::Duration = std::time::Duration::from_secs(10);
fn lock_gate(gate: &Arc<File>, shared: bool) -> StorageResult<GateHold> {
    let started = std::time::Instant::now();
    loop {
        let result = if shared {
            gate.try_lock_shared()
        } else {
            gate.try_lock()
        };
        match result {
            Ok(()) => return Ok(GateHold(gate.clone())),
            Err(std::fs::TryLockError::WouldBlock) if started.elapsed() < GATE_WAIT => {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            Err(error) => {
                return Err(StorageError::new(
                    StorageErrorKind::Busy,
                    format!("database commit gate unavailable: {error}"),
                ));
            }
        }
    }
}
fn check_gate_file(file: &File) -> StorageResult<()> {
    if !file.metadata()?.is_file() {
        return Err(StorageError::new(
            StorageErrorKind::Io,
            "database commit gate must be a regular file",
        ));
    }
    reject_file_alias(file)
}

pub struct DurableLog {
    path: PathBuf,
    file: File,
    backend: Box<dyn IoBackend + Send>,
    factory: IoFactory,
    lock: Option<File>,
    gate: Option<Arc<File>>,
    database_id: [u8; 16],
    seq: u64,
    durable_lsn: u64,
    synced_lsn: u64,
    recovery_bytes: usize,
    max_payload: usize,
    poisoned: bool,
    sync_commits: bool,
    observer: Option<Observer>,
}
impl fmt::Debug for DurableLog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DurableLog")
            .field("path", &self.path)
            .field("seq", &self.seq)
            .field("poisoned", &self.poisoned)
            .finish()
    }
}
impl Drop for DurableLog {
    fn drop(&mut self) {
        if let Some(lock) = &self.lock {
            let _ = lock.unlock();
        }
    }
}

impl DurableLog {
    pub fn open(path: &Path, max_payload_bytes: usize) -> StorageResult<(Self, Recovery)> {
        Self::open_mode_replay(
            path,
            max_payload_bytes,
            OpenMode::OpenOrCreate,
            None,
            None,
            false,
        )
    }
    /// Open with a per-instance observer that also sees recovery boundaries.
    pub fn open_with_observer(
        path: &Path,
        max_payload_bytes: usize,
        observer: Option<Observer>,
    ) -> StorageResult<(Self, Recovery)> {
        Self::open_mode_replay(
            path,
            max_payload_bytes,
            OpenMode::OpenOrCreate,
            None,
            observer,
            false,
        )
    }
    /// Replay records one at a time without retaining the log in memory. The
    /// checkpoint remains bounded by `max_payload_bytes`; disk-root journals
    /// also bound row-level delta frames by the same payload limit. Disk opens
    /// also coordinate the commit gate so read-only snapshots can coexist with
    /// a live writer without seeing a partial frame or rotation.
    pub(crate) fn open_replay(
        path: &Path,
        max_payload_bytes: usize,
        mode: OpenMode,
        replay: &mut ReplayVisitor<'_>,
        observer: Option<Observer>,
    ) -> StorageResult<(Self, Recovery)> {
        Self::open_mode_replay(path, max_payload_bytes, mode, Some(replay), observer, true)
    }
    /// Create under the ownership lock without ever adopting an existing file.
    pub fn create_new(path: &Path, max_payload_bytes: usize) -> StorageResult<(Self, Recovery)> {
        Self::open_mode_replay(
            path,
            max_payload_bytes,
            OpenMode::CreateNew,
            None,
            None,
            false,
        )
    }
    fn open_mode_replay(
        path: &Path,
        max_payload_bytes: usize,
        mode: OpenMode,
        mut replay: Option<&mut ReplayVisitor<'_>>,
        observer: Option<Observer>,
        gated: bool,
    ) -> StorageResult<(Self, Recovery)> {
        ensure_persistent_platform()?;
        if max_payload_bytes == 0 {
            return Err(StorageError::new(
                StorageErrorKind::Limit,
                "WAL payload limit must be positive",
            ));
        }
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let parent = parent.canonicalize()?;
        let path = parent.join(path.file_name().ok_or_else(|| {
            StorageError::new(StorageErrorKind::Io, "database path needs a file name")
        })?);
        reject_symlink(&path)?;
        let lock_path = sidecar(&path, ".lock");
        reject_symlink(&lock_path)?;
        let gate_path = sidecar(&path, ".gate.lock");
        let (lock, gate, gate_hold) = if !gated {
            (Some(mode.lock(&lock_path)?), None, None)
        } else if mode == OpenMode::ReadOnlyCoexist {
            reject_symlink(&gate_path)?;
            let gate = private_options()
                .read(true)
                .create(false)
                .open(&gate_path)
                .map_err(|e| {
                    StorageError::new(
                        StorageErrorKind::Busy,
                        format!("database commit gate unavailable: {e}"),
                    )
                })?;
            check_gate_file(&gate)?;
            let gate = Arc::new(gate);
            let hold = lock_gate(&gate, true)?;
            (None, Some(gate), Some(hold))
        } else if mode.is_read_only() {
            (Some(mode.lock(&lock_path)?), None, None)
        } else {
            let lock = mode.lock(&lock_path)?;
            reject_symlink(&gate_path)?;
            let gate = private_options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&gate_path)?;
            check_gate_file(&gate)?;
            let gate = Arc::new(gate);
            let hold = lock_gate(&gate, false)?;
            (Some(lock), Some(gate), Some(hold))
        };
        let result = (|| {
            if mode == OpenMode::CreateNew && sidecar(&path, ".checkpoint").try_exists()? {
                return Err(StorageError::new(
                    StorageErrorKind::NotCommitted,
                    "checkpoint destination already exists",
                ));
            }
            let (mut file, fresh) = mode.file(&path)?;
            if fresh {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_err(|e| StorageError::new(StorageErrorKind::Io, e.to_string()))?
                    .as_nanos();
                let id = (now
                    ^ ((std::process::id() as u128) << 64)
                    ^ TEMP_ID.fetch_add(1, Ordering::Relaxed) as u128)
                    .to_le_bytes();
                file.write_all(&header(id, 0, HEADER as u64))?;
                file.sync_all()?;
                sync_directory(&parent)?;
            }
            reject_file_alias(&file)?;
            if !file.metadata()?.is_file() {
                return Err(corrupt("database must be a regular file"));
            }
            file.seek(SeekFrom::Start(0))?;
            let mut bytes = [0; HEADER];
            file.read_exact(&mut bytes)
                .map_err(|_| corrupt("truncated or legacy WAL header"))?;
            let (id, base_seq, base_lsn) = decode_header(&bytes)?;
            let checkpoint_path = sidecar(&path, ".checkpoint");
            reject_symlink(&checkpoint_path)?;
            let mut recovery = read_checkpoint(&checkpoint_path, id, max_payload_bytes)?;
            if base_seq > recovery.checkpoint_seq {
                return Err(corrupt("WAL depends on a missing/older checkpoint"));
            }
            let length = file.metadata()?.len();
            let mut offset = HEADER as u64;
            let mut seq = base_seq;
            let mut recovered_bytes = 0usize;
            let recovery_limit = max_payload_bytes
                .saturating_mul(64)
                .clamp(1024 * 1024, 256 * 1024 * 1024);
            while offset < length {
                let remaining = length - offset;
                if remaining < (FRAME + TRAILER) as u64 {
                    break;
                }
                let mut h = [0; FRAME];
                file.read_exact(&mut h)?;
                if !valid_frame_header(&h) {
                    // A torn final frame can carry a full-length header whose
                    // fields no longer validate; drop it only when its declared
                    // extent ends at EOF so corruption before the tail still
                    // fails closed.
                    if frame_extent(&h, max_payload_bytes)
                        .and_then(|full| offset.checked_add(full))
                        .is_some_and(|end| end == length)
                    {
                        break;
                    }
                    return Err(corrupt("invalid WAL frame header"));
                }
                let n =
                    usize::try_from(u64_at(&h, 8)).map_err(|_| corrupt("frame length overflow"))?;
                if n > max_payload_bytes {
                    return Err(StorageError::new(
                        StorageErrorKind::Limit,
                        "WAL frame exceeds payload limit",
                    ));
                }
                let full = (FRAME as u64)
                    .checked_add(n as u64)
                    .and_then(|v| v.checked_add(TRAILER as u64))
                    .ok_or_else(|| corrupt("frame size overflow"))?;
                if remaining < full {
                    break;
                }
                let tx_id = u64_at(&h, 16);
                let commit_seq = u64_at(&h, 24);
                if seq.checked_add(1) != Some(commit_seq) {
                    return Err(corrupt("noncontiguous WAL commit sequence"));
                }
                let next_recovered =
                    recovered_bytes.checked_add(full as usize).ok_or_else(|| {
                        StorageError::new(StorageErrorKind::Limit, "recovery size overflow")
                    })?;
                if replay.is_none() && next_recovered > recovery_limit {
                    return Err(StorageError::new(
                        StorageErrorKind::Limit,
                        "WAL recovery budget exceeded; checkpoint more frequently",
                    ));
                }
                let mut payload = vec![0; n];
                file.read_exact(&mut payload)?;
                let mut tail = [0; TRAILER];
                file.read_exact(&mut tail)?;
                if &tail[..4] != b"CMIT"
                    || u64_at(&tail, 4) != tx_id
                    || u64_at(&tail, 12) != commit_seq
                    || u32_at(&tail, 20) != checksum_parts(&[&h, &payload])
                {
                    if offset.checked_add(full) == Some(length) {
                        break;
                    }
                    return Err(corrupt("invalid WAL commit marker/checksum"));
                }
                recovered_bytes = next_recovered;
                if commit_seq > recovery.checkpoint_seq {
                    if let Some(replay) = replay.as_mut() {
                        let lsn = base_lsn
                            .checked_add(offset + full - HEADER as u64)
                            .ok_or_else(|| corrupt("LSN overflow"))?;
                        replay(tx_id, commit_seq, lsn, &payload)?;
                    } else {
                        recovery.commits.push(CommittedRecord {
                            tx_id,
                            commit_seq,
                            payload,
                        });
                    }
                }
                seq = commit_seq;
                offset += full;
            }
            if seq < recovery.checkpoint_seq {
                return Err(corrupt("incomplete WAL before checkpoint frontier"));
            }
            if offset < length && !mode.is_read_only() {
                observe_recovery(observer.as_ref(), WalBarrier::RecoveryBeforeTruncate)?;
                file.set_len(offset)?;
                observe_recovery(observer.as_ref(), WalBarrier::RecoveryAfterTruncate)?;
                file.sync_all()?;
                observe_recovery(observer.as_ref(), WalBarrier::RecoveryAfterTruncateSync)?;
            }
            file.seek(SeekFrom::Start(offset))?;
            Ok((
                file,
                id,
                seq.max(recovery.checkpoint_seq),
                base_lsn
                    .checked_add(offset - HEADER as u64)
                    .ok_or_else(|| corrupt("LSN overflow"))?,
                recovered_bytes,
                recovery,
            ))
        })();
        drop(gate_hold);
        match result {
            Ok((file, database_id, seq, durable_lsn, recovery_bytes, recovery)) => {
                let factory: IoFactory = Arc::new(|file| Ok(Box::new(FileIo::new(file))));
                let backend = factory(file.try_clone()?)?;
                Ok((
                    Self {
                        path,
                        file,
                        backend,
                        factory,
                        lock,
                        gate,
                        database_id,
                        seq,
                        durable_lsn,
                        synced_lsn: durable_lsn,
                        recovery_bytes,
                        max_payload: max_payload_bytes,
                        poisoned: false,
                        sync_commits: true,
                        observer,
                    },
                    recovery,
                ))
            }
            Err(error) => {
                if let Some(lock) = &lock {
                    let _ = lock.unlock();
                }
                Err(error)
            }
        }
    }
    /// Select a backend only while no operation is in flight. The factory must
    /// preserve the supplied file's identity and complete operations before return.
    pub fn set_backend_factory(&mut self, factory: IoFactory) -> StorageResult<()> {
        if self.poisoned {
            return Err(StorageError::new(
                StorageErrorKind::OutcomeUnknown,
                "connection requires recovery",
            ));
        }
        let backend = factory(self.file.try_clone()?)?;
        self.backend = backend;
        self.factory = factory;
        Ok(())
    }
    pub fn set_observer(&mut self, observer: Option<Observer>) {
        self.observer = observer;
    }
    /// Whether `append` syncs the journal before acknowledging a commit.
    pub(crate) fn set_sync_commits(&mut self, sync: bool) {
        self.sync_commits = sync;
    }
    pub(crate) fn sync_commits(&self) -> bool {
        self.sync_commits
    }
    /// LSN known durable after the last explicit journal sync or recovery.
    pub(crate) fn synced_lsn(&self) -> u64 {
        self.synced_lsn
    }
    /// Coalesced group sync: sync the journal once for every frame already
    /// written up to this point. Callers must serialize appends with this call.
    pub(crate) fn sync_to(&mut self, lsn: u64) -> StorageResult<()> {
        if self.synced_lsn >= lsn {
            return Ok(());
        }
        if self.poisoned {
            return Err(StorageError::new(
                StorageErrorKind::OutcomeUnknown,
                "connection requires recovery",
            ));
        }
        self.observe(WalBarrier::BeforeSync)
            .map_err(|e| StorageError::new(StorageErrorKind::OutcomeUnknown, e.to_string()))?;
        self.poisoned = true;
        let result = (|| -> io::Result<()> {
            self.backend.sync_all()?;
            self.observe(WalBarrier::AfterSync)?;
            Ok(())
        })();
        result.map_err(|e| StorageError::new(StorageErrorKind::OutcomeUnknown, e.to_string()))?;
        self.synced_lsn = self.durable_lsn.max(lsn);
        self.poisoned = false;
        Ok(())
    }
    pub fn last_commit_seq(&self) -> u64 {
        self.seq
    }
    pub fn durable_lsn(&self) -> u64 {
        self.durable_lsn
    }
    pub fn needs_checkpoint(&self, payload_len: usize) -> bool {
        self.recovery_bytes
            .saturating_add(payload_len)
            .saturating_add(FRAME + TRAILER)
            > self
                .max_payload
                .saturating_mul(64)
                .clamp(1024 * 1024, 256 * 1024 * 1024)
    }
    pub fn database_id(&self) -> [u8; 16] {
        self.database_id
    }
    pub fn is_poisoned(&self) -> bool {
        self.poisoned
    }
    fn observe(&self, barrier: WalBarrier) -> io::Result<()> {
        if let Some(f) = &self.observer {
            f(barrier)?;
        }
        Ok(())
    }
    pub fn append(&mut self, tx_id: u64, payload: &[u8]) -> StorageResult<CommitReceipt> {
        if self.poisoned {
            return Err(StorageError::new(
                StorageErrorKind::OutcomeUnknown,
                "connection requires reopen/recovery",
            ));
        }
        if payload.len() > self.max_payload {
            return Err(StorageError::new(
                StorageErrorKind::Limit,
                "transaction exceeds WAL payload limit",
            ));
        }
        if self.needs_checkpoint(payload.len()) {
            return Err(StorageError::new(
                StorageErrorKind::Limit,
                "checkpoint required before accepting more WAL data",
            ));
        }
        let _gate = match &self.gate {
            Some(gate) => Some(lock_gate(gate, false)?),
            None => None,
        };
        let next_lsn = self
            .durable_lsn
            .checked_add((FRAME + TRAILER + payload.len()) as u64)
            .ok_or_else(|| StorageError::new(StorageErrorKind::NotCommitted, "LSN exhausted"))?;
        let seq = self.seq.checked_add(1).ok_or_else(|| {
            StorageError::new(StorageErrorKind::NotCommitted, "commit sequence exhausted")
        })?;
        let mut h = [0u8; FRAME];
        h[..4].copy_from_slice(b"TXN2");
        h[4..8].copy_from_slice(&1u32.to_le_bytes());
        h[8..16].copy_from_slice(&(payload.len() as u64).to_le_bytes());
        h[16..24].copy_from_slice(&tx_id.to_le_bytes());
        h[24..32].copy_from_slice(&seq.to_le_bytes());
        let crc = checksum(&h[..32]);
        h[32..36].copy_from_slice(&crc.to_le_bytes());
        let mut tail = [0u8; TRAILER];
        tail[..4].copy_from_slice(b"CMIT");
        tail[4..12].copy_from_slice(&tx_id.to_le_bytes());
        tail[12..20].copy_from_slice(&seq.to_le_bytes());
        tail[20..24].copy_from_slice(&checksum_parts(&[&h, payload]).to_le_bytes());
        self.observe(WalBarrier::BeforeWrite)
            .map_err(|e| StorageError::new(StorageErrorKind::NotCommitted, e.to_string()))?;
        let position = self.file.metadata()?.len();
        self.poisoned = true;
        let result = (|| -> io::Result<()> {
            write_all_at(self.backend.as_mut(), position, &h)?;
            self.observe(WalBarrier::AfterHeader)?;
            write_all_at(self.backend.as_mut(), position + FRAME as u64, payload)?;
            self.observe(WalBarrier::AfterPayload)?;
            write_all_at(
                self.backend.as_mut(),
                position + FRAME as u64 + payload.len() as u64,
                &tail,
            )?;
            self.observe(WalBarrier::AfterMarker)?;
            if self.sync_commits {
                self.observe(WalBarrier::BeforeSync)?;
                self.backend.sync_all()?;
                self.observe(WalBarrier::AfterSync)?;
            }
            Ok(())
        })();
        result.map_err(|e| StorageError::new(StorageErrorKind::OutcomeUnknown, e.to_string()))?;
        self.seq = seq;
        self.durable_lsn = next_lsn;
        if self.sync_commits {
            self.synced_lsn = next_lsn;
        }
        self.recovery_bytes += FRAME + TRAILER + payload.len();
        self.poisoned = false;
        Ok(CommitReceipt {
            tx_id,
            commit_seq: seq,
            durable_lsn: self.durable_lsn,
        })
    }
    /// Append several transaction payloads in order and issue at most one
    /// journal sync, letting concurrent writers share a commit durability point.
    pub fn append_group(&mut self, records: &[(u64, &[u8])]) -> StorageResult<Vec<CommitReceipt>> {
        if self.poisoned {
            return Err(StorageError::new(
                StorageErrorKind::OutcomeUnknown,
                "connection requires reopen/recovery",
            ));
        }
        if records.is_empty() {
            return Ok(Vec::new());
        }
        let limit = self
            .max_payload
            .saturating_mul(64)
            .clamp(1024 * 1024, 256 * 1024 * 1024);
        let mut frames = Vec::with_capacity(records.len());
        let mut seq = self.seq;
        let mut lsn = self.durable_lsn;
        let mut recovery_bytes = self.recovery_bytes;
        for (tx_id, payload) in records {
            if payload.len() > self.max_payload {
                return Err(StorageError::new(
                    StorageErrorKind::Limit,
                    "transaction exceeds WAL payload limit",
                ));
            }
            let add = FRAME + TRAILER + payload.len();
            let next_bytes = recovery_bytes.checked_add(add).ok_or_else(|| {
                StorageError::new(StorageErrorKind::Limit, "recovery size overflow")
            })?;
            if next_bytes > limit {
                return Err(StorageError::new(
                    StorageErrorKind::Limit,
                    "checkpoint required before accepting more WAL data",
                ));
            }
            seq = seq.checked_add(1).ok_or_else(|| {
                StorageError::new(StorageErrorKind::NotCommitted, "commit sequence exhausted")
            })?;
            let next_lsn = lsn.checked_add(add as u64).ok_or_else(|| {
                StorageError::new(StorageErrorKind::NotCommitted, "LSN exhausted")
            })?;
            frames.push((*tx_id, *payload, seq, next_lsn));
            lsn = next_lsn;
            recovery_bytes = next_bytes;
        }
        let _gate = match &self.gate {
            Some(gate) => Some(lock_gate(gate, false)?),
            None => None,
        };
        let observer = self.observer.clone();
        let observe = |barrier: WalBarrier| -> io::Result<()> {
            if let Some(callback) = &observer {
                callback(barrier)?;
            }
            Ok(())
        };
        let position = self.file.metadata()?.len();
        self.poisoned = true;
        let mut receipts = Vec::with_capacity(frames.len());
        let result = (|| -> io::Result<()> {
            let mut offset = position;
            for &(tx_id, payload, commit_seq, next_lsn) in &frames {
                let mut h = [0u8; FRAME];
                h[..4].copy_from_slice(b"TXN2");
                h[4..8].copy_from_slice(&1u32.to_le_bytes());
                h[8..16].copy_from_slice(&(payload.len() as u64).to_le_bytes());
                h[16..24].copy_from_slice(&tx_id.to_le_bytes());
                h[24..32].copy_from_slice(&commit_seq.to_le_bytes());
                let crc = checksum(&h[..32]);
                h[32..36].copy_from_slice(&crc.to_le_bytes());
                let mut tail = [0u8; TRAILER];
                tail[..4].copy_from_slice(b"CMIT");
                tail[4..12].copy_from_slice(&tx_id.to_le_bytes());
                tail[12..20].copy_from_slice(&commit_seq.to_le_bytes());
                tail[20..24].copy_from_slice(&checksum_parts(&[&h, payload]).to_le_bytes());
                observe(WalBarrier::BeforeWrite)?;
                write_all_at(self.backend.as_mut(), offset, &h)?;
                observe(WalBarrier::AfterHeader)?;
                write_all_at(self.backend.as_mut(), offset + FRAME as u64, payload)?;
                observe(WalBarrier::AfterPayload)?;
                write_all_at(
                    self.backend.as_mut(),
                    offset + FRAME as u64 + payload.len() as u64,
                    &tail,
                )?;
                observe(WalBarrier::AfterMarker)?;
                offset += (FRAME + TRAILER + payload.len()) as u64;
                receipts.push(CommitReceipt {
                    tx_id,
                    commit_seq,
                    durable_lsn: next_lsn,
                });
            }
            if self.sync_commits {
                observe(WalBarrier::BeforeSync)?;
                self.backend.sync_all()?;
                observe(WalBarrier::AfterSync)?;
            }
            Ok(())
        })();
        result.map_err(|e| StorageError::new(StorageErrorKind::OutcomeUnknown, e.to_string()))?;
        self.seq = seq;
        self.durable_lsn = lsn;
        if self.sync_commits {
            self.synced_lsn = lsn;
        }
        self.recovery_bytes = recovery_bytes;
        self.poisoned = false;
        Ok(receipts)
    }
    pub fn checkpoint(&mut self, payload: &[u8]) -> StorageResult<()> {
        if self.poisoned {
            return Err(StorageError::new(
                StorageErrorKind::OutcomeUnknown,
                "connection requires recovery",
            ));
        }
        if payload.len() > self.max_payload {
            return Err(StorageError::new(
                StorageErrorKind::Limit,
                "checkpoint exceeds payload limit",
            ));
        }
        let _gate = match &self.gate {
            Some(gate) => Some(lock_gate(gate, false)?),
            None => None,
        };
        let mut data = Vec::with_capacity(48 + payload.len());
        data.extend_from_slice(CHECKPOINT_MAGIC);
        data.extend_from_slice(&self.database_id);
        data.extend_from_slice(&self.seq.to_le_bytes());
        data.extend_from_slice(&(payload.len() as u64).to_le_bytes());
        data.extend_from_slice(payload);
        let crc = checksum(&data);
        data.extend_from_slice(b"DONE");
        data.extend_from_slice(&crc.to_le_bytes());
        self.observe(WalBarrier::BeforeCheckpointPublish)
            .map_err(StorageError::from)?;
        // From this point a failed rename/directory barrier can have committed a
        // new root. Preserve the old log and require recovery on any uncertainty.
        self.poisoned = true;
        let result = (|| -> io::Result<()> {
            atomic_replace_with(
                &sidecar(&self.path, ".checkpoint"),
                &data,
                &self.factory,
                &|barrier| self.observe(WalBarrier::Checkpoint(barrier)),
            )?;
            self.observe(WalBarrier::AfterCheckpointPublish)?;
            self.observe(WalBarrier::BeforeWalRotation)?;
            atomic_replace_with(
                &self.path,
                &header(self.database_id, self.seq, self.durable_lsn),
                &self.factory,
                &|barrier| self.observe(WalBarrier::Rotation(barrier)),
            )?;
            self.file = private_options().read(true).write(true).open(&self.path)?;
            self.backend = (self.factory)(self.file.try_clone()?)?;
            self.observe(WalBarrier::AfterWalRotation)?;
            Ok(())
        })();
        result.map_err(|e| StorageError::new(StorageErrorKind::OutcomeUnknown, e.to_string()))?;
        self.recovery_bytes = 0;
        self.synced_lsn = self.durable_lsn;
        self.poisoned = false;
        Ok(())
    }
}
impl DurableLog {
    /// One-time offline initialization at an imported source frontier.
    pub(crate) fn initialize_checkpoint(
        &mut self,
        sequence: u64,
        payload: &[u8],
    ) -> StorageResult<()> {
        if self.seq != 0
            || self.recovery_bytes != 0
            || self.file.metadata()?.len() != HEADER as u64
            || sidecar(&self.path, ".checkpoint").try_exists()?
            || sequence == 0
        {
            return Err(StorageError::new(
                StorageErrorKind::NotCommitted,
                "migration initialization requires a fresh log and positive sequence",
            ));
        }
        self.seq = sequence;
        self.checkpoint(payload)
    }
}
fn read_checkpoint(path: &Path, id: [u8; 16], max: usize) -> StorageResult<Recovery> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Recovery::default()),
        Err(e) => return Err(e.into()),
    };
    let length = file.metadata()?.len();
    if length > max as u64 + 48 {
        return Err(StorageError::new(
            StorageErrorKind::Limit,
            "checkpoint exceeds load limit",
        ));
    }
    let mut data = Vec::new();
    file.take(max as u64 + 49).read_to_end(&mut data)?;
    if data.len() < 48 || &data[..8] != CHECKPOINT_MAGIC || data[8..24] != id {
        return Err(corrupt("checkpoint identity/header mismatch"));
    }
    let n = usize::try_from(u64_at(&data, 32)).map_err(|_| corrupt("checkpoint size overflow"))?;
    if n > max
        || n.checked_add(48) != Some(data.len())
        || &data[40 + n..44 + n] != b"DONE"
        || u32_at(&data, 44 + n) != checksum(&data[..40 + n])
    {
        return Err(corrupt("incomplete/corrupt checkpoint"));
    }
    Ok(Recovery {
        checkpoint: Some(data[40..40 + n].to_vec()),
        checkpoint_seq: u64_at(&data, 24),
        commits: Vec::new(),
    })
}

/// Facts collected by the read-only journal verification walk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WalVerifyFacts {
    pub database_id: [u8; 16],
    pub base_seq: u64,
    pub frames: Vec<WalFrameFacts>,
    pub valid_end: u64,
    pub torn_bytes: u64,
}

/// One complete, checksummed journal frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WalFrameFacts {
    pub offset: u64,
    pub tx_id: u64,
    pub commit_seq: u64,
    pub lsn: u64,
    pub payload: Vec<u8>,
}

/// The validated checkpoint record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CheckpointFacts {
    pub database_id: [u8; 16],
    pub sequence: u64,
    pub payload: Vec<u8>,
}

/// Walk the journal without creating, truncating or rewriting it. Checks and
/// messages mirror `open_mode_replay`; every violated invariant is named in
/// `report`, and a torn tail is recorded as a repairable note.
pub(crate) fn verify_wal_file(
    path: &Path,
    max_payload: usize,
    report: &mut StorageReport,
) -> Option<WalVerifyFacts> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            report.record(
                "wal.missing",
                format!("no journal file at {}", path.display()),
            );
            return None;
        }
        Err(error) => {
            report.record("wal.unreadable", format!("{}: {error}", path.display()));
            return None;
        }
    };
    let length = match file.metadata() {
        Ok(meta) => meta.len(),
        Err(error) => {
            report.record("wal.unreadable", format!("{}: {error}", path.display()));
            return None;
        }
    };
    report.stats.wal_bytes = length;
    if length < HEADER as u64 {
        report.record(
            "wal.header",
            format!("journal header is truncated at {length} bytes"),
        );
        return None;
    }
    let mut header = [0u8; HEADER];
    if file.read_exact(&mut header).is_err() {
        report.record("wal.unreadable", "journal header read failed");
        return None;
    }
    if &header[..8] != MAGIC {
        report.record("wal.header", "journal magic is not RUSQLW2");
        return None;
    }
    if u32_at(&header, 8) != 1 || u32_at(&header, 12) != HEADER as u32 {
        report.record(
            "wal.header",
            "journal version or header size is unsupported",
        );
        return None;
    }
    if u32_at(&header, 48) != checksum(&header[..48]) || header[52..] != [0; 12] {
        report.record(
            "wal.header",
            "journal header checksum or padding is invalid",
        );
        return None;
    }
    let mut database_id = [0; 16];
    database_id.copy_from_slice(&header[16..32]);
    let base_seq = u64_at(&header, 32);
    let base_lsn = u64_at(&header, 40);
    let mut offset = HEADER as u64;
    let mut seq = base_seq;
    let mut frames = Vec::new();
    let mut valid_end = offset;
    let mut torn_bytes = 0u64;
    while offset < length {
        let remaining = length - offset;
        if remaining < (FRAME + TRAILER) as u64 {
            report.note(format!(
                "journal tail at offset {offset} is torn; recovery truncates it"
            ));
            torn_bytes = remaining;
            break;
        }
        let mut h = [0u8; FRAME];
        if file.read_exact(&mut h).is_err() {
            report.record("wal.unreadable", "journal frame header read failed");
            break;
        }
        if !valid_frame_header(&h) {
            if frame_extent(&h, max_payload)
                .and_then(|full| offset.checked_add(full))
                .is_some_and(|end| end == length)
            {
                report.note(format!(
                    "journal tail at offset {offset} is torn; recovery truncates it"
                ));
                torn_bytes = remaining;
                break;
            }
            report.record(
                "wal.frame.header",
                format!("frame header at offset {offset} is invalid"),
            );
            break;
        }
        let declared = u64_at(&h, 8);
        let Ok(n) = usize::try_from(declared) else {
            report.record(
                "wal.frame.length",
                format!("frame at offset {offset} declares an unrepresentable length {declared}"),
            );
            break;
        };
        if n > max_payload {
            report.record(
                "wal.frame.limit",
                format!("frame at offset {offset} declares {n} payload bytes; the limit is {max_payload}"),
            );
            break;
        }
        let Some(full) = (FRAME as u64)
            .checked_add(n as u64)
            .and_then(|v| v.checked_add(TRAILER as u64))
        else {
            report.record(
                "wal.frame.length",
                format!("frame size at offset {offset} overflows"),
            );
            break;
        };
        if remaining < full {
            report.note(format!(
                "journal tail at offset {offset} is torn; recovery truncates it"
            ));
            torn_bytes = remaining;
            break;
        }
        let tx_id = u64_at(&h, 16);
        let commit_seq = u64_at(&h, 24);
        if seq.checked_add(1) != Some(commit_seq) {
            report.record(
                "wal.frame.sequence",
                format!("frame at offset {offset} has commit sequence {commit_seq} after {seq}"),
            );
            break;
        }
        let mut payload = vec![0; n];
        let mut tail = [0u8; TRAILER];
        if file.read_exact(&mut payload).is_err() || file.read_exact(&mut tail).is_err() {
            report.record("wal.unreadable", "journal frame read failed");
            break;
        }
        let marker_ok =
            &tail[..4] == b"CMIT" && u64_at(&tail, 4) == tx_id && u64_at(&tail, 12) == commit_seq;
        let checksum_ok = u32_at(&tail, 20) == checksum_parts(&[&h, &payload]);
        if !marker_ok || !checksum_ok {
            if offset.checked_add(full) == Some(length) {
                report.note(format!(
                    "journal tail at offset {offset} is torn; recovery truncates it"
                ));
                torn_bytes = remaining;
                break;
            }
            if !marker_ok {
                report.record(
                    "wal.frame.trailer",
                    format!("frame at offset {offset} commit marker disagrees with its header"),
                );
            }
            if !checksum_ok {
                report.record(
                    "wal.frame.checksum",
                    format!("frame at offset {offset} payload checksum mismatch"),
                );
            }
            break;
        }
        let Some(lsn) = base_lsn.checked_add(offset + full - HEADER as u64) else {
            report.record(
                "wal.header",
                format!("frame at offset {offset} overflows the base LSN {base_lsn}"),
            );
            break;
        };
        let end = offset + full;
        frames.push(WalFrameFacts {
            offset,
            tx_id,
            commit_seq,
            lsn,
            payload,
        });
        seq = commit_seq;
        offset = end;
        valid_end = end;
    }
    report.stats.wal_frames = frames.len() as u64;
    Some(WalVerifyFacts {
        database_id,
        base_seq,
        frames,
        valid_end,
        torn_bytes,
    })
}

/// Walk the checkpoint record without rewriting it, naming every violated
/// invariant. A missing file is not a violation: checkpoints are optional.
pub(crate) fn verify_checkpoint_file(
    path: &Path,
    max_payload: usize,
    report: &mut StorageReport,
) -> Option<CheckpointFacts> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(error) => {
            report.record(
                "checkpoint.unreadable",
                format!("{}: {error}", path.display()),
            );
            return None;
        }
    };
    let length = match file.metadata() {
        Ok(meta) => meta.len(),
        Err(error) => {
            report.record(
                "checkpoint.unreadable",
                format!("{}: {error}", path.display()),
            );
            return None;
        }
    };
    let cap = max_payload as u64 + 48;
    if length > cap {
        report.record(
            "checkpoint.length",
            format!("checkpoint is {length} bytes; the limit is {cap}"),
        );
        return None;
    }
    let mut data = Vec::new();
    let mut reader = file.take(cap + 1);
    if reader.read_to_end(&mut data).is_err() {
        report.record("checkpoint.unreadable", "checkpoint read failed");
        return None;
    }
    if data.len() < 48 {
        report.record(
            "checkpoint.header",
            format!("checkpoint is truncated at {} bytes", data.len()),
        );
        return None;
    }
    if &data[..8] != CHECKPOINT_MAGIC {
        report.record("checkpoint.header", "checkpoint magic is not RUSQLC2");
        return None;
    }
    let mut database_id = [0; 16];
    database_id.copy_from_slice(&data[8..24]);
    let sequence = u64_at(&data, 24);
    let Some(n) = usize::try_from(u64_at(&data, 32)).ok() else {
        report.record("checkpoint.length", "checkpoint payload length overflows");
        return None;
    };
    if n > max_payload || n.checked_add(48) != Some(data.len()) {
        report.record(
            "checkpoint.length",
            format!(
                "checkpoint declares {n} payload bytes but is {} bytes",
                data.len()
            ),
        );
        return None;
    }
    if &data[40 + n..44 + n] != b"DONE" {
        report.record(
            "checkpoint.marker",
            "checkpoint completion marker is missing",
        );
        return None;
    }
    if u32_at(&data, 44 + n) != checksum(&data[..40 + n]) {
        report.record("checkpoint.checksum", "checkpoint checksum mismatch");
        return None;
    }
    Some(CheckpointFacts {
        database_id,
        sequence,
        payload: data[40..40 + n].to_vec(),
    })
}

fn header(id: [u8; 16], seq: u64, base_lsn: u64) -> [u8; HEADER] {
    let mut b = [0; HEADER];
    b[..8].copy_from_slice(MAGIC);
    b[8..12].copy_from_slice(&1u32.to_le_bytes());
    b[12..16].copy_from_slice(&(HEADER as u32).to_le_bytes());
    b[16..32].copy_from_slice(&id);
    b[32..40].copy_from_slice(&seq.to_le_bytes());
    b[40..48].copy_from_slice(&base_lsn.to_le_bytes());
    let crc = checksum(&b[..48]);
    b[48..52].copy_from_slice(&crc.to_le_bytes());
    b
}
fn decode_header(b: &[u8; HEADER]) -> StorageResult<([u8; 16], u64, u64)> {
    if &b[..8] != MAGIC
        || u32_at(b, 8) != 1
        || u32_at(b, 12) != HEADER as u32
        || u32_at(b, 48) != checksum(&b[..48])
        || b[52..] != [0; 12]
    {
        return Err(corrupt("unsupported or corrupt WAL header"));
    }
    let mut id = [0; 16];
    id.copy_from_slice(&b[16..32]);
    Ok((id, u64_at(b, 32), u64_at(b, 40)))
}
fn valid_frame_header(h: &[u8; FRAME]) -> bool {
    &h[..4] == b"TXN2"
        && u32_at(h, 4) == 1
        && u32_at(h, 32) == checksum(&h[..32])
        && u32_at(h, 36) == 0
}
fn frame_extent(h: &[u8; FRAME], max_payload: usize) -> Option<u64> {
    let n = usize::try_from(u64_at(h, 8)).ok()?;
    if n > max_payload {
        return None;
    }
    (FRAME as u64)
        .checked_add(n as u64)
        .and_then(|v| v.checked_add(TRAILER as u64))
}
fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().expect("checked frame layout"))
}
fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().expect("checked frame layout"))
}
fn corrupt(message: &str) -> StorageError {
    StorageError::new(StorageErrorKind::Corruption, message)
}
fn observe_recovery(observer: Option<&Observer>, barrier: WalBarrier) -> StorageResult<()> {
    match observer {
        Some(observe) => observe(barrier).map_err(StorageError::from),
        None => Ok(()),
    }
}
pub fn checksum(bytes: &[u8]) -> u32 {
    extend_checksum(0, bytes)
}
fn checksum_parts(parts: &[&[u8]]) -> u32 {
    parts
        .iter()
        .fold(0, |prior, bytes| extend_checksum(prior, bytes))
}

// Reflected CRC-32C, slicing by eight. Generate the tables at compile time
// from the same Castagnoli polynomial used in all existing WAL/page formats.
static CRC_TABLE: [[u32; 256]; 8] = {
    let mut table = [[0; 256]; 8];
    let mut byte = 0;
    while byte < 256 {
        let mut state = byte as u32;
        let mut slice = 0;
        while slice < 8 {
            let mut bit = 0;
            while bit < 8 {
                state = (state >> 1) ^ ((0u32.wrapping_sub(state & 1)) & 0x82f63b78);
                bit += 1;
            }
            table[slice][byte] = state;
            slice += 1;
        }
        byte += 1;
    }
    table
};

pub(crate) fn extend_checksum(prior: u32, bytes: &[u8]) -> u32 {
    let mut state = !prior;
    let (chunks, tail) = bytes.as_chunks::<8>();
    for chunk in chunks {
        let [a, b, c, d] = state.to_le_bytes();
        state = CRC_TABLE[7][(a ^ chunk[0]) as usize]
            ^ CRC_TABLE[6][(b ^ chunk[1]) as usize]
            ^ CRC_TABLE[5][(c ^ chunk[2]) as usize]
            ^ CRC_TABLE[4][(d ^ chunk[3]) as usize]
            ^ CRC_TABLE[3][chunk[4] as usize]
            ^ CRC_TABLE[2][chunk[5] as usize]
            ^ CRC_TABLE[1][chunk[6] as usize]
            ^ CRC_TABLE[0][chunk[7] as usize];
    }
    for &byte in tail {
        state = (state >> 8) ^ CRC_TABLE[0][(state as u8 ^ byte) as usize];
    }
    !state
}
pub fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut p = path.as_os_str().to_os_string();
    p.push(suffix);
    p.into()
}
pub(crate) fn reject_symlink(path: &Path) -> StorageResult<()> {
    if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(StorageError::new(
            StorageErrorKind::Io,
            "database sidecars/sources must not be symlinks",
        ));
    }
    Ok(())
}
pub(crate) fn private_options() -> OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut o = OpenOptions::new();
        o.mode(0o600);
        o
    }
    #[cfg(not(unix))]
    {
        OpenOptions::new()
    }
}
/// Flush directory metadata where the platform supports it. Unix syncs the
/// directory itself. Windows cannot fsync a directory through the standard
/// library; file flushes and NTFS metadata journaling provide ordering there.
pub fn sync_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        File::open(path)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}
fn ensure_persistent_platform() -> StorageResult<()> {
    Ok(())
}
/// Create exclusively in the same directory, sync, replace, then sync metadata.
/// After rename an error is an uncertain publication, never proof of rollback.
pub fn atomic_replace(path: &Path, data: &[u8]) -> io::Result<()> {
    let factory: IoFactory = Arc::new(|file| Ok(Box::new(FileIo::new(file))));
    atomic_replace_with(path, data, &factory, &|_| Ok(()))
}
pub(crate) fn atomic_replace_with(
    path: &Path,
    data: &[u8],
    factory: &IoFactory,
    observe: &dyn Fn(ReplaceBarrier) -> io::Result<()>,
) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let (temp, file) = loop {
        let mut name = std::ffi::OsString::from(".");
        name.push(
            path.file_name()
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing filename"))?,
        );
        name.push(format!(
            ".{}.{}.next",
            std::process::id(),
            TEMP_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let p = parent.join(name);
        match private_options().write(true).create_new(true).open(&p) {
            Ok(f) => break (p, f),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };
    let result = (|| {
        if let Ok(meta) = fs::metadata(path) {
            file.set_permissions(meta.permissions())?;
        }
        let mut backend = factory(file.try_clone()?)?;
        observe(ReplaceBarrier::BeforeWrite)?;
        write_all_at(backend.as_mut(), 0, data)?;
        observe(ReplaceBarrier::AfterWrite)?;
        observe(ReplaceBarrier::BeforeSync)?;
        backend.sync_all()?;
        observe(ReplaceBarrier::AfterSync)?;
        drop(backend);
        drop(file);
        observe(ReplaceBarrier::BeforeRename)?;
        fs::rename(&temp, path)?;
        observe(ReplaceBarrier::AfterRename)?;
        observe(ReplaceBarrier::BeforeDirectorySync)?;
        #[cfg(unix)]
        factory(File::open(parent)?)?.sync_all()?;
        #[cfg(not(unix))]
        let _ = &parent;
        observe(ReplaceBarrier::AfterDirectorySync)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

/// Physical boundaries of atomic create-only file publication, for deterministic
/// interruption tests. Production callers pass no observer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CreateBarrier {
    BeforeWrite,
    AfterWrite,
    BeforeSync,
    AfterSync,
    BeforeLink,
    AfterLink,
    BeforeDirectorySync,
    AfterDirectorySync,
}
type CreateObserver<'a> = &'a dyn Fn(CreateBarrier) -> io::Result<()>;
fn observe_create(observer: Option<CreateObserver<'_>>, barrier: CreateBarrier) -> io::Result<()> {
    if let Some(observe) = observer {
        observe(barrier)?;
    }
    Ok(())
}
pub(crate) fn atomic_create_with<F>(
    path: &Path,
    observer: Option<CreateObserver<'_>>,
    write: F,
) -> StorageResult<()>
where
    F: FnOnce(&mut File) -> io::Result<()>,
{
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let file_name = path
        .file_name()
        .ok_or_else(|| StorageError::new(StorageErrorKind::NotCommitted, "missing filename"))?;
    let (temp, file) = loop {
        let mut name = std::ffi::OsString::from(".");
        name.push(file_name);
        name.push(format!(
            ".{}.{}.new",
            std::process::id(),
            TEMP_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let temp = parent.join(name);
        match private_options().write(true).create_new(true).open(&temp) {
            Ok(file) => break (temp, file),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(StorageError::new(
                    StorageErrorKind::NotCommitted,
                    e.to_string(),
                ))
            }
        }
    };
    let mut file = Some(file);
    let mut published = false;
    let result = (|| -> io::Result<()> {
        observe_create(observer, CreateBarrier::BeforeWrite)?;
        let writer = file.as_mut().expect("temporary file is open");
        write(writer)?;
        observe_create(observer, CreateBarrier::AfterWrite)?;
        observe_create(observer, CreateBarrier::BeforeSync)?;
        writer.sync_all()?;
        observe_create(observer, CreateBarrier::AfterSync)?;
        drop(file.take());
        observe_create(observer, CreateBarrier::BeforeLink)?;
        fs::hard_link(&temp, path)?;
        published = true;
        observe_create(observer, CreateBarrier::AfterLink)?;
        observe_create(observer, CreateBarrier::BeforeDirectorySync)?;
        sync_directory(parent)?;
        observe_create(observer, CreateBarrier::AfterDirectorySync)?;
        Ok(())
    })();
    drop(file);
    let _ = fs::remove_file(&temp);
    result.map_err(|e| {
        StorageError::new(
            if published {
                StorageErrorKind::OutcomeUnknown
            } else {
                StorageErrorKind::NotCommitted
            },
            e.to_string(),
        )
    })
}

/// Publish a new export without replacing a destination created concurrently.
/// A sibling temporary file is synced before its inode is linked into place.
pub fn atomic_create(path: &Path, data: &[u8]) -> StorageResult<()> {
    atomic_create_streaming(path, |file| file.write_all(data))
}

/// Stream a new file through the same create-only publication protocol as
/// [`atomic_create`], so large exports do not need to be buffered in memory.
pub fn atomic_create_streaming<F>(path: &Path, write: F) -> StorageResult<()>
where
    F: FnOnce(&mut File) -> io::Result<()>,
{
    atomic_create_with(path, None, write)
}

/// Remove hidden hard-link siblings left by an interrupted create-only
/// publication of `path`. Callers must hold the destination's ownership lock
/// or otherwise know the destination already exists.
pub(crate) fn cleanup_stale_creates(path: &Path) {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let Some(file_name) = path.file_name() else {
        return;
    };
    let prefix = format!(".{}.", file_name.to_string_lossy());
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let text = name.to_string_lossy();
        let Some(rest) = text.strip_prefix(&prefix) else {
            continue;
        };
        let Some(stem) = rest.strip_suffix(".new") else {
            continue;
        };
        let mut parts = stem.split('.');
        let (Some(pid), Some(counter), None) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if !pid.is_empty()
            && !counter.is_empty()
            && pid.bytes().all(|b| b.is_ascii_digit())
            && counter.bytes().all(|b| b.is_ascii_digit())
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Path sidecars coordinate owners, so Unix hard-link aliases are unsupported.
pub(crate) fn reject_file_alias(file: &File) -> StorageResult<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if file.metadata()?.nlink() != 1 {
            return Err(StorageError::new(
                StorageErrorKind::Busy,
                "hard-linked storage files are not supported",
            ));
        }
    }
    #[cfg(not(unix))]
    let _ = file;
    Ok(())
}

#[cfg(test)]
mod checksum_tests {
    use super::*;

    #[test]
    fn streaming_crc32c_matches_old_disk_bytes_at_every_alignment() {
        assert_eq!(checksum(b"123456789"), 0xe306_9283);
        assert_eq!(checksum(&[]), 0);
        let data: Vec<_> = (0..4104).map(|i| (i * 197 + i / 7) as u8).collect();
        let mut state = u32::MAX;
        for (i, &byte) in data.iter().enumerate() {
            state ^= u32::from(byte);
            for _ in 0..8 {
                state = if state & 1 == 1 {
                    (state >> 1) ^ 0x82f63b78
                } else {
                    state >> 1
                };
            }
            if !(65..4090).contains(&i) {
                let split = i / 3;
                let prior = checksum(&data[..split]);
                assert_eq!(extend_checksum(prior, &data[split..=i]), !state);
                assert_eq!(checksum(&data[..=i]), !state);
            }
        }
    }
}
