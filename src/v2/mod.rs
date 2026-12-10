//! Additive SQL engine with stable identities, atomic WAL commits and immutable
//! snapshot readers. The scalar adapter keeps active catalogs in memory and
//! clones on writes; the separate pager is not yet its SQL backing store.
mod codec;
mod ids;
mod write_batch;

pub use crate::storage::wal::CommitReceipt;
use crate::storage::{wal::DurableLog, StorageError, StorageErrorKind};
use crate::{
    ast::Statement,
    exec,
    params::{self, Bindings},
    parser,
    statement_cache::StatementCache,
    Limits, PreparedStatement, QueryLimits, QueryResult, Value,
};
pub use ids::{ColumnId, RowId, TableId};
use std::{
    collections::{BTreeMap, HashSet},
    fmt,
    path::Path,
    sync::{Arc, Mutex, MutexGuard, Weak},
    time::{Duration, Instant},
};
use write_batch::State;
pub use write_batch::WriteBatch;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    Sql,
    NotCommitted,
    OutcomeUnknown,
    RetryConflict,
    Busy,
    Corruption,
    ResourceLimit,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitOutcome {
    NotCommitted,
    Committed,
    Unknown,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    pub kind: ErrorKind,
    pub message: String,
    pub tx_id: Option<u64>,
}
impl Error {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            tx_id: None,
        }
    }
    pub fn outcome(&self) -> CommitOutcome {
        if self.kind == ErrorKind::OutcomeUnknown {
            CommitOutcome::Unknown
        } else {
            CommitOutcome::NotCommitted
        }
    }
    fn transaction(mut self, id: u64) -> Self {
        self.tx_id = Some(id);
        self
    }
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.message.fmt(f)
    }
}
impl std::error::Error for Error {}
impl From<crate::Error> for Error {
    fn from(e: crate::Error) -> Self {
        Self::new(ErrorKind::Sql, e.message)
    }
}
impl From<StorageError> for Error {
    fn from(e: StorageError) -> Self {
        Self::new(
            match e.kind {
                StorageErrorKind::NotCommitted | StorageErrorKind::Io => ErrorKind::NotCommitted,
                StorageErrorKind::OutcomeUnknown => ErrorKind::OutcomeUnknown,
                StorageErrorKind::Corruption => ErrorKind::Corruption,
                StorageErrorKind::Busy => ErrorKind::Busy,
                StorageErrorKind::Limit => ErrorKind::ResourceLimit,
            },
            e.message,
        )
    }
}
pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone)]
pub struct Options {
    pub limits: Limits,
    pub query_limits: QueryLimits,
    pub max_wal_payload_bytes: usize,
    pub max_metadata_bytes: usize,
    /// Conservative estimate of complete pinned catalog versions, not RSS.
    pub max_retained_bytes: usize,
    /// Old readers retain their view, but block admission of a new writer.
    pub max_snapshot_age: Duration,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            limits: Limits::default(),
            query_limits: QueryLimits::default(),
            max_wal_payload_bytes: 64 * 1024 * 1024,
            max_metadata_bytes: 16 * 1024 * 1024,
            max_retained_bytes: 256 * 1024 * 1024,
            max_snapshot_age: Duration::from_secs(300),
        }
    }
}
struct PinInfo {
    state: Weak<State>,
    created: Instant,
}
struct Coordinator {
    current: Arc<State>,
    log: Option<DurableLog>,
    writer: Option<u64>,
    next_tx: u64,
    last_tx: u64,
    next_pin: u64,
    pins: BTreeMap<u64, PinInfo>,
    fenced: bool,
}
struct Shared {
    coordinator: Mutex<Coordinator>,
    options: Options,
}
impl Shared {
    fn lock(&self) -> Result<MutexGuard<'_, Coordinator>> {
        self.coordinator.lock().map_err(|_| {
            Error::new(
                ErrorKind::OutcomeUnknown,
                "commit coordinator poisoned; reopen required",
            )
        })
    }
}
struct Pin {
    id: u64,
    shared: Weak<Shared>,
}
impl Drop for Pin {
    fn drop(&mut self) {
        if let Some(shared) = self.shared.upgrade() {
            if let Ok(mut guard) = shared.coordinator.lock() {
                guard.pins.remove(&self.id);
            }
        }
    }
}
/// A fixed committed view. Clones share one pin and are safe to send to readers.
#[derive(Clone)]
pub struct Snapshot {
    state: Arc<State>,
    pin: Arc<Pin>,
    options: Options,
}
impl crate::query::cursor::CatalogSource for Snapshot {
    fn catalog(&self) -> &crate::catalog::Catalog {
        &self.state.catalog
    }
}
impl Snapshot {
    /// Bounded scalar cursor over this immutable view. Unsupported query shapes
    /// fail explicitly; the collecting SQL API retains full legacy coverage.
    pub fn query_cursor(
        &self,
        sql: &str,
        limits: crate::query::cursor::CursorLimits,
    ) -> Result<crate::query::cursor::Cursor> {
        check_sql(sql, &self.options)?;
        Ok(crate::query::cursor::scan_source(
            self.clone(),
            sql,
            limits,
            self.schema_version(),
        )?)
    }
    pub fn commit_seq(&self) -> u64 {
        self.state.commit_seq
    }
    pub fn schema_version(&self) -> u64 {
        self.state.schema_version
    }
    pub fn table_id(&self, table: &str) -> Result<TableId> {
        Ok(self
            .state
            .identities
            .get(&table.to_ascii_lowercase())
            .ok_or_else(|| Error::new(ErrorKind::Sql, format!("no such table: {table}")))?
            .id)
    }
    pub fn column_id(&self, table: &str, column: &str) -> Result<ColumnId> {
        let t = self.state.catalog.get_table(table)?;
        let pos = t
            .column_index(column)
            .ok_or_else(|| Error::new(ErrorKind::Sql, format!("no such column: {column}")))?;
        Ok(self.state.identities[&table.to_ascii_lowercase()].columns[pos])
    }
    pub fn row_ids(&self, table: &str) -> Result<Vec<RowId>> {
        self.table_id(table)?;
        Ok(self.state.identities[&table.to_ascii_lowercase()]
            .rows
            .clone())
    }
    pub fn metadata(&self, key: &str) -> Option<&[u8]> {
        self.state.metadata.get(key).map(Vec::as_slice)
    }
    pub fn execute_sql(&self, sql: &str) -> Result<Vec<QueryResult>> {
        check_sql(sql, &self.options)?;
        let statements = parser::parse_statements(sql)?;
        for statement in &statements {
            if !matches!(statement, Statement::Select(_)) {
                return Err(Error::new(ErrorKind::Sql, "snapshot accepts only SELECT"));
            }
            params::preflight(statement, &Bindings::empty())?;
        }
        statements
            .iter()
            .map(|s| {
                read(
                    &self.state,
                    s,
                    &Bindings::empty(),
                    self.options.query_limits,
                )
            })
            .collect()
    }
    pub fn execute_prepared(
        &self,
        prepared: &PreparedStatement,
        values: &[Value],
    ) -> Result<QueryResult> {
        check_sql(&prepared.inner.sql, &self.options)?;
        let bindings = Bindings::positional(&prepared.inner.parameters, values)?;
        read(
            &self.state,
            &prepared.inner.statement,
            &bindings,
            self.options.query_limits,
        )
    }
}
struct Transaction {
    id: u64,
    base: Snapshot,
    staged: Option<State>,
}
/// Connections created by `connect` share commits and writer coordination.
/// Opening the same file independently is rejected by its lifetime file lock.
pub struct Database {
    shared: Arc<Shared>,
    tx: Option<Transaction>,
    statement_cache: StatementCache,
}
impl Default for Database {
    fn default() -> Self {
        Self::new()
    }
}
impl Clone for Database {
    fn clone(&self) -> Self {
        self.connect()
    }
}
impl Drop for Database {
    fn drop(&mut self) {
        self.release();
    }
}
#[derive(Debug, Clone)]
pub struct SnapshotMetrics {
    pub current_commit_seq: u64,
    pub oldest_snapshot_seq: Option<u64>,
    pub oldest_snapshot_age: Option<Duration>,
    pub retained_bytes: usize,
    pub pinned_snapshots: usize,
}

fn check_sql(sql: &str, options: &Options) -> Result<()> {
    if sql.len() > options.limits.max_sql_bytes {
        Err(Error::new(
            ErrorKind::ResourceLimit,
            "SQL input exceeds byte limit",
        ))
    } else {
        Ok(())
    }
}
fn read(
    state: &State,
    stmt: &Statement,
    bindings: &Bindings<'_>,
    limits: QueryLimits,
) -> Result<QueryResult> {
    params::preflight(stmt, bindings)?;
    match stmt {
        Statement::Select(select) => {
            Ok(exec::select_rows(&state.catalog, select, bindings, limits)?)
        }
        _ => Err(Error::new(ErrorKind::Sql, "read accepts only SELECT")),
    }
}
impl Database {
    pub fn new() -> Self {
        Self::with_options(Options::default())
    }
    pub fn with_options(options: Options) -> Self {
        Self::from_state(State::default(), None, 0, options)
    }
    fn from_state(state: State, log: Option<DurableLog>, last_tx: u64, options: Options) -> Self {
        Self {
            shared: Arc::new(Shared {
                coordinator: Mutex::new(Coordinator {
                    current: Arc::new(state),
                    log,
                    writer: None,
                    next_tx: last_tx.saturating_add(1),
                    last_tx,
                    next_pin: 0,
                    pins: BTreeMap::new(),
                    fenced: false,
                }),
                options,
            }),
            tx: None,
            statement_cache: StatementCache::default(),
        }
    }
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_options(path, Options::default())
    }
    pub fn open_with_options(path: impl AsRef<Path>, options: Options) -> Result<Self> {
        let (log, recovery) = DurableLog::open(path.as_ref(), options.max_wal_payload_bytes)?;
        let (mut state, mut last_tx) = match recovery.checkpoint {
            Some(bytes) => codec::recover_checkpoint(&bytes)?,
            None => (State::default(), 0),
        };
        if state.commit_seq != recovery.checkpoint_seq {
            return Err(Error::new(
                ErrorKind::Corruption,
                "snapshot/WAL checkpoint sequence mismatch",
            ));
        }
        for record in recovery.commits {
            if record.commit_seq
                != state
                    .commit_seq
                    .checked_add(1)
                    .ok_or_else(|| Error::new(ErrorKind::Corruption, "commit sequence overflow"))?
            {
                return Err(Error::new(
                    ErrorKind::Corruption,
                    "noncontiguous recovered commit",
                ));
            }
            state.apply(codec::decode(&record.payload)?)?;
            state.commit_seq = record.commit_seq;
            last_tx = last_tx.max(record.tx_id);
        }
        if state.commit_seq != log.last_commit_seq() {
            return Err(Error::new(
                ErrorKind::Corruption,
                "recovery sequence mismatch",
            ));
        }
        check_metadata(&state, &options)?;
        Ok(Self::from_state(state, Some(log), last_tx, options))
    }
    pub fn connect(&self) -> Self {
        Self {
            shared: self.shared.clone(),
            tx: None,
            statement_cache: StatementCache::default(),
        }
    }
    /// Offline migration into an independent new file. The legacy owner lock
    /// remains held while its bounded catalog is read; the source is preserved.
    /// A failed destination is retained for recovery/inspection, never deleted.
    pub fn import_legacy(source: impl AsRef<Path>, destination: impl AsRef<Path>) -> Result<Self> {
        Self::import_legacy_with_options(source, destination, Options::default())
    }
    pub fn import_legacy_with_options(
        source: impl AsRef<Path>,
        destination: impl AsRef<Path>,
        options: Options,
    ) -> Result<Self> {
        if std::fs::symlink_metadata(destination.as_ref()).is_ok()
            || std::fs::symlink_metadata(crate::storage::wal::sidecar(
                destination.as_ref(),
                ".checkpoint",
            ))
            .is_ok()
        {
            return Err(Error::new(
                ErrorKind::NotCommitted,
                "migration destination must not exist",
            ));
        }
        if !std::fs::metadata(source.as_ref()).is_ok_and(|m| m.is_file()) {
            return Err(Error::new(
                ErrorKind::NotCommitted,
                "legacy source must be an existing regular file",
            ));
        }
        let _owner = crate::Database::open_with_limits(source.as_ref(), options.limits)?;
        let catalog = crate::catalog::Catalog::load_from_limited(
            source.as_ref(),
            options.limits.max_storage_bytes,
        )?;
        let mut state = State {
            catalog,
            schema_version: 1,
            ..State::default()
        };
        for (name, table) in &state.catalog.tables {
            state.next_table += 1;
            let columns = table
                .columns
                .iter()
                .map(|_| {
                    state.next_column += 1;
                    ColumnId(state.next_column)
                })
                .collect();
            let rows = table
                .rows
                .iter()
                .map(|_| {
                    state.next_row += 1;
                    RowId(state.next_row)
                })
                .collect();
            state.identities.insert(
                name.clone(),
                write_batch::Identity {
                    id: TableId(state.next_table),
                    columns,
                    rows,
                },
            );
        }
        // Preflight the complete import before creating the destination.
        codec::encode(
            &WriteBatch::between(&State::default(), &state),
            options.max_wal_payload_bytes,
        )?;
        let (log, _) = DurableLog::create_new(destination.as_ref(), options.max_wal_payload_bytes)?;
        let mut db = Self::from_state(State::default(), Some(log), 0, options);
        // Also reject a destination created by another owner after preflight.
        if db.shared.lock()?.current.commit_seq != 0 {
            return Err(Error::new(
                ErrorKind::NotCommitted,
                "migration destination is not empty",
            ));
        }
        db.begin()?;
        db.admit_write()?;
        db.tx.as_mut().expect("active transaction").staged = Some(state);
        db.commit()?;
        Ok(db)
    }
    /// Export a committed SQL catalog to a new legacy-format file. v2-only
    /// metadata cannot be represented and is rejected instead of discarded.
    pub fn export_legacy(&self, destination: impl AsRef<Path>) -> Result<()> {
        if std::fs::symlink_metadata(destination.as_ref()).is_ok() {
            return Err(Error::new(
                ErrorKind::NotCommitted,
                "export destination must not exist",
            ));
        }
        let snapshot = self.snapshot()?;
        if !snapshot.state.metadata.is_empty() {
            return Err(Error::new(
                ErrorKind::Sql,
                "legacy export cannot represent v2 metadata",
            ));
        }
        let _owner = crate::Database::open(destination.as_ref())?;
        crate::storage::wal::atomic_create(
            destination.as_ref(),
            snapshot.state.catalog.to_storage_string().as_bytes(),
        )
        .map_err(Error::from)?;
        Ok(())
    }
    /// Replace the owned I/O adapter used for WAL writes and sync barriers.
    /// Factory construction must finish before any transaction is in flight.
    pub fn set_storage_backend(&mut self, factory: crate::storage::wal::IoFactory) -> Result<()> {
        let mut guard = self.shared.lock()?;
        if guard.writer.is_some() {
            return Err(Error::new(ErrorKind::Busy, "writer lease active"));
        }
        guard
            .log
            .as_mut()
            .ok_or_else(|| Error::new(ErrorKind::Sql, "in-memory database has no storage backend"))?
            .set_backend_factory(factory)?;
        Ok(())
    }
    /// Per-database fault observer, primarily for testing commit barriers.
    pub fn set_storage_observer(
        &mut self,
        observer: Option<crate::storage::wal::Observer>,
    ) -> Result<()> {
        let mut guard = self.shared.lock()?;
        guard
            .log
            .as_mut()
            .ok_or_else(|| Error::new(ErrorKind::Sql, "in-memory database has no WAL"))?
            .set_observer(observer);
        Ok(())
    }
    /// Capture the latest committed state, independent of private writes.
    pub fn snapshot(&self) -> Result<Snapshot> {
        let mut guard = self.shared.lock()?;
        guard.next_pin = guard
            .next_pin
            .checked_add(1)
            .ok_or_else(|| Error::new(ErrorKind::ResourceLimit, "snapshot identity exhausted"))?;
        let id = guard.next_pin;
        let state = guard.current.clone();
        guard.pins.insert(
            id,
            PinInfo {
                state: Arc::downgrade(&state),
                created: Instant::now(),
            },
        );
        Ok(Snapshot {
            state,
            pin: Arc::new(Pin {
                id,
                shared: Arc::downgrade(&self.shared),
            }),
            options: self.shared.options.clone(),
        })
    }
    pub fn begin(&mut self) -> Result<()> {
        if self.tx.is_some() {
            return Err(Error::new(
                ErrorKind::Sql,
                "a transaction is already in progress",
            ));
        }
        let base = self.snapshot()?;
        let id = {
            let mut guard = self.shared.lock()?;
            let id = guard.next_tx;
            guard.next_tx = guard.next_tx.checked_add(1).ok_or_else(|| {
                Error::new(ErrorKind::ResourceLimit, "transaction identity exhausted")
            })?;
            id
        };
        self.tx = Some(Transaction {
            id,
            base,
            staged: None,
        });
        Ok(())
    }
    pub fn in_transaction(&self) -> bool {
        self.tx.is_some()
    }
    /// Whether commits use a synced on-disk WAL. In-memory receipts have LSN 0.
    pub fn is_persistent(&self) -> bool {
        self.shared
            .coordinator
            .lock()
            .map(|guard| guard.log.is_some())
            .unwrap_or(false)
    }
    fn release(&mut self) {
        if let Some(tx) = self.tx.take() {
            if let Ok(mut guard) = self.shared.coordinator.lock() {
                if guard.writer == Some(tx.id) {
                    guard.writer = None;
                }
            }
            drop(tx);
        }
    }
    pub fn rollback(&mut self) -> Result<()> {
        if self.tx.is_none() {
            return Err(Error::new(ErrorKind::Sql, "no transaction in progress"));
        }
        self.release();
        Ok(())
    }
    fn admit_write(&mut self) -> Result<()> {
        let tx = self.tx.as_ref().expect("active transaction");
        let mut guard = self.shared.lock()?;
        if guard.fenced {
            return Err(Error::new(
                ErrorKind::OutcomeUnknown,
                "previous commit outcome unknown; reopen required",
            )
            .transaction(tx.id));
        }
        if guard.writer.is_some_and(|writer| writer != tx.id) {
            return Err(
                Error::new(ErrorKind::Busy, "another transaction owns the writer lease")
                    .transaction(tx.id),
            );
        }
        if tx.base.commit_seq() != guard.current.commit_seq {
            return Err(Error::new(
                ErrorKind::RetryConflict,
                "snapshot is stale; rollback and begin again",
            )
            .transaction(tx.id));
        }
        if guard.writer != Some(tx.id) {
            self.check_retention(&guard, tx.base.pin.id, tx.id)?;
            guard.writer = Some(tx.id);
        }
        drop(guard);
        let tx = self.tx.as_mut().expect("active transaction");
        if tx.staged.is_none() {
            tx.staged = Some((*tx.base.state).clone());
        }
        Ok(())
    }
    fn check_retention(&self, guard: &Coordinator, own_pin: u64, tx_id: u64) -> Result<()> {
        let mut retained = 0usize;
        let mut seen = HashSet::new();
        for (&id, pin) in &guard.pins {
            if id == own_pin {
                continue;
            }
            if let Some(state) = pin.state.upgrade() {
                if pin.created.elapsed() >= self.shared.options.max_snapshot_age {
                    return Err(
                        Error::new(ErrorKind::Busy, "snapshot age limit blocks writer")
                            .transaction(tx_id),
                    );
                }
                if seen.insert(Arc::as_ptr(&state) as usize) {
                    retained = retained.saturating_add(state.estimated_bytes());
                }
            }
        }
        if retained > self.shared.options.max_retained_bytes {
            return Err(Error::new(
                ErrorKind::ResourceLimit,
                "retained snapshot byte limit blocks writer",
            )
            .transaction(tx_id));
        }
        Ok(())
    }
    pub fn commit(&mut self) -> Result<CommitReceipt> {
        let tx = self
            .tx
            .as_ref()
            .ok_or_else(|| Error::new(ErrorKind::Sql, "no transaction in progress"))?;
        if tx.staged.is_none() {
            let receipt = CommitReceipt {
                tx_id: tx.id,
                commit_seq: tx.base.commit_seq(),
                durable_lsn: 0,
            };
            self.release();
            return Ok(receipt);
        }
        let mut staged = tx.staged.as_ref().expect("staged").clone();
        let batch = WriteBatch::between(&tx.base.state, &staged);
        let id = tx.id;
        if batch.is_empty() {
            let receipt = CommitReceipt {
                tx_id: id,
                commit_seq: tx.base.commit_seq(),
                durable_lsn: 0,
            };
            self.release();
            return Ok(receipt);
        }
        let payload = codec::encode(&batch, self.shared.options.max_wal_payload_bytes)
            .map_err(|e| e.transaction(id))?;
        let mut guard = self.shared.lock()?;
        if guard.fenced {
            return Err(Error::new(ErrorKind::OutcomeUnknown, "reopen required").transaction(id));
        }
        if guard.writer != Some(id) || guard.current.commit_seq != tx.base.commit_seq() {
            return Err(
                Error::new(ErrorKind::RetryConflict, "writer snapshot changed").transaction(id),
            );
        }
        // Readers can pin the committed root after writer admission. Recheck
        // under the publication lock before any durable write.
        self.check_retention(&guard, tx.base.pin.id, id)?;
        staged.commit_seq = guard
            .current
            .commit_seq
            .checked_add(1)
            .ok_or_else(|| Error::new(ErrorKind::ResourceLimit, "commit sequence exhausted"))?;
        // Allocate the entire immutable publication BEFORE the irreversible sync.
        let published = Arc::new(staged);
        if guard
            .log
            .as_ref()
            .is_some_and(|log| log.needs_checkpoint(payload.len()))
        {
            // Rotate only the committed root, never this transaction's overlay.
            let checkpoint = codec::checkpoint(
                &guard.current,
                guard.last_tx,
                self.shared.options.max_wal_payload_bytes,
            )
            .map_err(|e| e.transaction(id))?;
            if let Err(error) = guard
                .log
                .as_mut()
                .expect("persistent log")
                .checkpoint(&checkpoint)
            {
                let error = Error::from(error).transaction(id);
                if error.kind == ErrorKind::OutcomeUnknown {
                    guard.fenced = true;
                }
                return Err(error);
            }
        }
        let receipt = if let Some(log) = &mut guard.log {
            match log.append(id, &payload) {
                Ok(receipt) => receipt,
                Err(error) => {
                    let error = Error::from(error).transaction(id);
                    if error.kind == ErrorKind::OutcomeUnknown {
                        guard.fenced = true;
                    }
                    return Err(error);
                }
            }
        } else {
            CommitReceipt {
                tx_id: id,
                commit_seq: published.commit_seq,
                durable_lsn: 0,
            }
        };
        guard.current = published;
        guard.last_tx = id;
        guard.writer = None;
        drop(guard);
        self.release();
        Ok(receipt)
    }
    pub fn checkpoint(&self) -> Result<()> {
        let mut guard = self.shared.lock()?;
        if guard.fenced {
            return Err(Error::new(ErrorKind::OutcomeUnknown, "reopen required"));
        }
        let bytes = codec::checkpoint(
            &guard.current,
            guard.last_tx,
            self.shared.options.max_wal_payload_bytes,
        )?;
        if let Some(log) = &mut guard.log {
            if let Err(error) = log.checkpoint(&bytes) {
                let error = Error::from(error);
                if error.kind == ErrorKind::OutcomeUnknown {
                    guard.fenced = true;
                }
                return Err(error);
            }
        }
        Ok(())
    }
    pub fn snapshot_metrics(&self) -> Result<SnapshotMetrics> {
        let guard = self.shared.lock()?;
        let mut oldest = None;
        let mut age = None;
        let mut retained = 0usize;
        let mut seen = HashSet::new();
        for pin in guard.pins.values() {
            if let Some(state) = pin.state.upgrade() {
                oldest =
                    Some(oldest.map_or(state.commit_seq, |seq: u64| seq.min(state.commit_seq)));
                age = Some(age.map_or(pin.created.elapsed(), |age: Duration| {
                    age.max(pin.created.elapsed())
                }));
                if !Arc::ptr_eq(&state, &guard.current) && seen.insert(Arc::as_ptr(&state) as usize)
                {
                    retained = retained.saturating_add(state.estimated_bytes());
                }
            }
        }
        Ok(SnapshotMetrics {
            current_commit_seq: guard.current.commit_seq,
            oldest_snapshot_seq: oldest,
            oldest_snapshot_age: age,
            retained_bytes: retained,
            pinned_snapshots: guard.pins.len(),
        })
    }
    pub fn metadata(&self, key: &str) -> Result<Option<Vec<u8>>> {
        if let Some(tx) = &self.tx {
            return Ok(tx
                .staged
                .as_ref()
                .unwrap_or(&tx.base.state)
                .metadata
                .get(key)
                .cloned());
        }
        Ok(self.shared.lock()?.current.metadata.get(key).cloned())
    }
    pub fn set_metadata(&mut self, key: &str, value: Vec<u8>) -> Result<()> {
        self.change_metadata(key, Some(value))
    }
    pub fn remove_metadata(&mut self, key: &str) -> Result<()> {
        self.change_metadata(key, None)
    }
    fn change_metadata(&mut self, key: &str, value: Option<Vec<u8>>) -> Result<()> {
        if key.is_empty() {
            return Err(Error::new(ErrorKind::Sql, "metadata key cannot be empty"));
        }
        let own = !self.in_transaction();
        if own {
            self.begin()?;
        }
        let result = (|| {
            self.admit_write()?;
            let tx = self.tx.as_mut().expect("active transaction");
            let mut staged = tx.staged.as_ref().expect("staged").clone();
            match value {
                Some(value) => {
                    staged.metadata.insert(key.into(), value);
                }
                None => {
                    staged.metadata.remove(key);
                }
            }
            check_metadata(&staged, &self.shared.options)?;
            tx.staged = Some(staged);
            Ok(())
        })();
        self.finish_owned(own, result)
    }
    fn finish_owned<T>(&mut self, own: bool, result: Result<T>) -> Result<T> {
        match result {
            Ok(value) if own => match self.commit() {
                Ok(_) => Ok(value),
                Err(e) => {
                    self.release();
                    Err(e)
                }
            },
            Err(e) if own => {
                self.release();
                Err(e)
            }
            other => other,
        }
    }
    pub fn prepare(&self, sql: &str) -> Result<PreparedStatement> {
        check_sql(sql, &self.shared.options)?;
        Ok(PreparedStatement::parse(sql)?)
    }
    pub fn prepare_cached(&mut self, sql: &str) -> Result<PreparedStatement> {
        check_sql(sql, &self.shared.options)?;
        if let Some(p) = self.statement_cache.get(sql) {
            return Ok(p);
        }
        let p = self.prepare(sql)?;
        self.statement_cache.insert(p.clone());
        Ok(p)
    }
    pub fn set_statement_cache_capacity(&mut self, capacity: usize) {
        self.statement_cache.set_capacity(capacity);
    }
    pub fn clear_statement_cache(&mut self) {
        self.statement_cache.clear();
    }
    pub fn execute_prepared(
        &mut self,
        prepared: &PreparedStatement,
        values: &[Value],
    ) -> Result<QueryResult> {
        check_sql(&prepared.inner.sql, &self.shared.options)?;
        let bindings = Bindings::positional(&prepared.inner.parameters, values)?;
        self.execute_bound(&prepared.inner.statement, &bindings)
    }
    pub fn execute_prepared_named(
        &mut self,
        prepared: &PreparedStatement,
        values: &[(&str, Value)],
    ) -> Result<QueryResult> {
        check_sql(&prepared.inner.sql, &self.shared.options)?;
        let bindings = Bindings::named(&prepared.inner.parameters, values)?;
        self.execute_bound(&prepared.inner.statement, &bindings)
    }
    pub fn execute_params(&mut self, sql: &str, values: &[Value]) -> Result<QueryResult> {
        let p = self.prepare_cached(sql)?;
        self.execute_prepared(&p, values)
    }
    pub fn execute_named(&mut self, sql: &str, values: &[(&str, Value)]) -> Result<QueryResult> {
        let p = self.prepare_cached(sql)?;
        self.execute_prepared_named(&p, values)
    }
    pub fn execute_sql(&mut self, sql: &str) -> Result<Vec<QueryResult>> {
        check_sql(sql, &self.shared.options)?;
        let statements = parser::parse_statements(sql)?;
        for statement in &statements {
            params::preflight(statement, &Bindings::empty())?;
        }
        statements
            .iter()
            .map(|stmt| self.execute_bound(stmt, &Bindings::empty()))
            .collect()
    }
    pub fn execute(&mut self, stmt: Statement) -> Result<QueryResult> {
        self.execute_bound(&stmt, &Bindings::empty())
    }
    fn execute_bound(&mut self, stmt: &Statement, bindings: &Bindings<'_>) -> Result<QueryResult> {
        params::preflight(stmt, bindings)?;
        match stmt {
            Statement::Begin => {
                self.begin()?;
                Ok(QueryResult::command("BEGIN"))
            }
            Statement::Commit => {
                self.commit()?;
                Ok(QueryResult::command("COMMIT"))
            }
            Statement::Rollback => {
                self.rollback()?;
                Ok(QueryResult::command("ROLLBACK"))
            }
            Statement::Select(_) => {
                if let Some(tx) = &self.tx {
                    read(
                        tx.staged.as_ref().unwrap_or(&tx.base.state),
                        stmt,
                        bindings,
                        self.shared.options.query_limits,
                    )
                } else {
                    let snapshot = self.snapshot()?;
                    read(
                        &snapshot.state,
                        stmt,
                        bindings,
                        self.shared.options.query_limits,
                    )
                }
            }
            _ => {
                let own = !self.in_transaction();
                if own {
                    self.begin()?;
                }
                let result = (|| {
                    self.admit_write()?;
                    let tx = self.tx.as_mut().expect("active transaction");
                    let mut staged = tx.staged.as_ref().expect("staged").clone();
                    let result =
                        staged.execute(stmt, bindings, self.shared.options.query_limits)?;
                    tx.staged = Some(staged);
                    Ok(result)
                })();
                self.finish_owned(own, result)
            }
        }
    }
    pub fn execute_atomic(&mut self, sql: &str) -> Result<Vec<QueryResult>> {
        check_sql(sql, &self.shared.options)?;
        let statements = parser::parse_statements(sql)?;
        for stmt in &statements {
            params::preflight(stmt, &Bindings::empty())?;
            if matches!(
                stmt,
                Statement::Begin | Statement::Commit | Statement::Rollback
            ) {
                return Err(Error::new(
                    ErrorKind::Sql,
                    "transaction control is not allowed in an atomic batch",
                ));
            }
        }
        let own = !self.in_transaction();
        if own {
            self.begin()?;
        }
        let previous = self.tx.as_ref().expect("active transaction").staged.clone();
        let result: Result<Vec<QueryResult>> = statements
            .iter()
            .map(|stmt| self.execute_bound(stmt, &Bindings::empty()))
            .collect();
        if result.is_err() {
            self.tx.as_mut().expect("active transaction").staged = previous;
        }
        self.finish_owned(own, result)
    }
}
fn check_metadata(state: &State, options: &Options) -> Result<()> {
    let bytes = state.metadata.iter().fold(0usize, |sum, (key, value)| {
        sum.saturating_add(key.len()).saturating_add(value.len())
    });
    if bytes > options.max_metadata_bytes {
        return Err(Error::new(
            ErrorKind::ResourceLimit,
            "metadata byte limit exceeded",
        ));
    }
    Ok(())
}
