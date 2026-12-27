//! Disk-backed SQL with stable identities, atomic durable commits and immutable
//! snapshots. `Database` and `Snapshot` use authoritative disk roots. The explicit
//! `MemoryDatabase` and `MemorySnapshot` reference adapter uses resident catalogs.
pub mod branch;
mod codec;
pub mod disk;
mod disk_delta;
pub use disk::{Database, Snapshot};
pub mod disk_query;
pub mod disk_store;
pub(crate) mod identity_tracking;
mod ids;
pub mod paged;
pub(crate) mod plan;
pub mod resources;
pub mod spill;
mod write_batch;

pub use crate::storage::wal::CommitReceipt;
use crate::storage::{wal::DurableLog, StorageError, StorageErrorKind};
use crate::{
    ast::Statement,
    params::{self, Bindings},
    parser,
    statement_cache::StatementCache,
    Limits, PreparedStatement, QueryLimits, QueryResult, Value,
};
pub use ids::{ColumnId, RowId, TableId};
pub use resources::{ResourceLimits, ResourceStats};
use std::{
    collections::{BTreeMap, HashSet},
    fmt,
    path::{Path, PathBuf},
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
    pub(crate) fn transaction(mut self, id: u64) -> Self {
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
        let kind = if resources::is_budget_error(&e.message) {
            ErrorKind::ResourceLimit
        } else {
            ErrorKind::Sql
        };
        Self::new(kind, e.message)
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
                StorageErrorKind::Conflict => ErrorKind::RetryConflict,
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
    pub execution_limits: crate::ExecutionLimits,
    pub cancellation: crate::CancellationToken,
    pub pager_options: crate::storage::pager::PagerOptions,
    /// Explicit per-connection byte, spill and temp-directory budgets.
    pub resource_limits: ResourceLimits,
    pub max_wal_payload_bytes: usize,
    pub max_metadata_bytes: usize,
    /// Conservative estimate of complete pinned catalog versions, not RSS.
    pub max_retained_bytes: usize,
    /// Old readers retain their view, but block admission of a new writer.
    pub max_snapshot_age: Duration,
    /// Opt-in concurrent writers on the disk engine. Default false keeps the
    /// single-writer lease and its Busy admission behavior.
    pub multi_writer: bool,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            limits: Limits::default(),
            query_limits: QueryLimits {
                max_intermediate_rows: usize::MAX,
                max_intermediate_bytes: usize::MAX,
                ..QueryLimits::default()
            },
            execution_limits: crate::ExecutionLimits::default(),
            cancellation: crate::CancellationToken::new(),
            pager_options: crate::storage::pager::PagerOptions::default(),
            resource_limits: ResourceLimits::default(),
            max_wal_payload_bytes: 64 * 1024 * 1024,
            max_metadata_bytes: 16 * 1024 * 1024,
            max_retained_bytes: 256 * 1024 * 1024,
            max_snapshot_age: Duration::from_secs(300),
            multi_writer: false,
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
    wal_path: Option<PathBuf>,
    projection: Option<paged::Projection>,
    current_paged: Option<paged::PagedSqlSnapshot>,
    page_error: Option<Error>,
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
pub struct MemorySnapshot {
    state: Arc<State>,
    paged: Option<paged::PagedSqlSnapshot>,
    page_error: Option<Error>,
    pin: Arc<Pin>,
    options: Options,
    pragmas: crate::execution::PragmaSettings,
}
impl crate::query::cursor::CatalogSource for MemorySnapshot {
    fn catalog(&self) -> &crate::catalog::Catalog {
        &self.state.catalog
    }
}
impl MemorySnapshot {
    /// Page view matching this fixed committed catalog. Projection failures are
    /// explicit; ordinary WAL-backed SQL remains available.
    pub fn paged_snapshot(&self) -> Result<paged::PagedSqlSnapshot> {
        self.paged
            .clone()
            .map(|pages| pages.with_owner(self.state.clone(), self.pin.clone()))
            .ok_or_else(|| {
                self.page_error.clone().unwrap_or_else(|| {
                    Error::new(
                        ErrorKind::Sql,
                        "page projection unavailable for in-memory database",
                    )
                })
            })
    }
    pub fn execute_paged_sql(
        &self,
        sql: &str,
        mut limits: paged::PagedReadLimits,
    ) -> Result<Vec<QueryResult>> {
        check_sql(sql, &self.options)?;
        let query = self.options.query_limits;
        limits.query_limits.max_intermediate_rows = limits
            .query_limits
            .max_intermediate_rows
            .min(query.max_intermediate_rows);
        limits.query_limits.max_intermediate_bytes = limits
            .query_limits
            .max_intermediate_bytes
            .min(query.max_intermediate_bytes);
        limits.query_limits.max_join_pairs =
            limits.query_limits.max_join_pairs.min(query.max_join_pairs);
        let execution = self.options.execution_limits;
        limits.execution_limits.max_output_rows = limits
            .execution_limits
            .max_output_rows
            .min(execution.max_output_rows);
        limits.execution_limits.max_output_bytes = limits
            .execution_limits
            .max_output_bytes
            .min(execution.max_output_bytes);
        limits.execution_limits.max_work_steps = limits
            .execution_limits
            .max_work_steps
            .min(execution.max_work_steps);
        self.paged_snapshot()?.execute_sql_with_cancellation(
            sql,
            limits,
            self.options.cancellation.clone(),
        )
    }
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
            if !crate::query::is_read(statement) {
                return Err(Error::new(
                    ErrorKind::Sql,
                    "snapshot accepts only read queries",
                ));
            }
            params::preflight(statement, &Bindings::empty())?;
        }
        statements
            .iter()
            .map(|s| {
                read(
                    &self.state.catalog,
                    s,
                    &Bindings::empty(),
                    &self.options,
                    self.pragmas,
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
            &self.state.catalog,
            &prepared.inner.statement,
            &bindings,
            &self.options,
            self.pragmas,
        )
    }
}
struct Transaction {
    id: u64,
    base: MemorySnapshot,
    staged: Option<State>,
    savepoints: Vec<(String, Option<State>)>,
}
/// Connections created by `connect` share commits and writer coordination.
/// Opening the same file independently is rejected by its lifetime file lock.
pub struct MemoryDatabase {
    shared: Arc<Shared>,
    tx: Option<Transaction>,
    temp: crate::catalog::TempCatalog,
    pragmas: crate::execution::PragmaSettings,
    statement_cache: StatementCache,
}
impl Default for MemoryDatabase {
    fn default() -> Self {
        Self::new()
    }
}
impl Clone for MemoryDatabase {
    fn clone(&self) -> Self {
        self.connect()
    }
}
impl Drop for MemoryDatabase {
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
    catalog: &crate::catalog::Catalog,
    stmt: &Statement,
    bindings: &Bindings<'_>,
    options: &Options,
    pragmas: crate::execution::PragmaSettings,
) -> Result<QueryResult> {
    let control = crate::execution::ExecutionControl::new(
        options.execution_limits,
        options.cancellation.clone(),
    );
    control.set_pragmas(pragmas);
    let controlled = Bindings::Controlled {
        bindings,
        control: &control,
    };
    let bindings = &controlled;
    bindings.step(0)?;
    params::preflight(stmt, bindings)?;
    if !crate::query::is_read(stmt) {
        return Err(Error::new(ErrorKind::Sql, "read accepts only read queries"));
    }
    Ok(crate::query::execute(
        catalog,
        stmt,
        bindings,
        options.query_limits,
    )?)
}
impl MemoryDatabase {
    pub fn new() -> Self {
        Self::with_options(Options {
            query_limits: QueryLimits::default(),
            ..Options::default()
        })
    }
    pub fn with_options(options: Options) -> Self {
        Self::from_state(State::default(), None, None, 0, options)
    }
    fn from_state(
        state: State,
        log: Option<DurableLog>,
        wal_path: Option<PathBuf>,
        last_tx: u64,
        options: Options,
    ) -> Self {
        let page_result = log.as_ref().zip(wal_path.as_ref()).map(|(log, path)| {
            paged::Projection::rebuild(
                path,
                log.database_id(),
                &state,
                log.durable_lsn(),
                options.pager_options,
            )
        });
        let (projection, current_paged, page_error) = match page_result {
            Some(Ok(projection)) => {
                let snapshot = projection.snapshot();
                (Some(projection), Some(snapshot), None)
            }
            Some(Err(error)) => (None, None, Some(error)),
            None => (None, None, None),
        };
        Self {
            shared: Arc::new(Shared {
                coordinator: Mutex::new(Coordinator {
                    current: Arc::new(state),
                    log,
                    wal_path,
                    projection,
                    current_paged,
                    page_error,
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
            temp: crate::catalog::TempCatalog::default(),
            pragmas: crate::execution::PragmaSettings::default(),
            statement_cache: StatementCache::default(),
        }
    }
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_options(
            path,
            Options {
                query_limits: QueryLimits::default(),
                ..Options::default()
            },
        )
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
        Ok(Self::from_state(
            state,
            Some(log),
            Some(path.as_ref().to_path_buf()),
            last_tx,
            options,
        ))
    }
    pub fn connect(&self) -> Self {
        Self {
            shared: self.shared.clone(),
            tx: None,
            temp: crate::catalog::TempCatalog::default(),
            pragmas: crate::execution::PragmaSettings::default(),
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
        let _owner = crate::db::Database::open_with_limits(source.as_ref(), options.limits)?;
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
        write_batch::sync_user_version(&state.catalog, &mut state.metadata);
        write_batch::sync_stats(&state.catalog, &mut state.metadata);
        // Preflight the complete import before creating the destination.
        codec::encode(
            &WriteBatch::between(&State::default(), &state),
            options.max_wal_payload_bytes,
        )?;
        let (log, _) = DurableLog::create_new(destination.as_ref(), options.max_wal_payload_bytes)?;
        let mut db = Self::from_state(
            State::default(),
            Some(log),
            Some(destination.as_ref().to_path_buf()),
            0,
            options,
        );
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
        let foreign_keys = db.pragmas.foreign_keys;
        db.pragmas.foreign_keys = false;
        let committed = db.commit();
        db.pragmas.foreign_keys = foreign_keys;
        committed?;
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
        if snapshot
            .state
            .metadata
            .keys()
            .any(|key| key != crate::pragma::USER_VERSION_KEY)
        {
            return Err(Error::new(
                ErrorKind::Sql,
                "legacy export cannot represent v2 metadata",
            ));
        }
        let _owner = crate::db::Database::open(destination.as_ref())?;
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
    pub fn snapshot(&self) -> Result<MemorySnapshot> {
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
        Ok(MemorySnapshot {
            state,
            paged: guard.current_paged.clone(),
            page_error: guard.page_error.clone(),
            pin: Arc::new(Pin {
                id,
                shared: Arc::downgrade(&self.shared),
            }),
            options: self.shared.options.clone(),
            pragmas: self.pragmas,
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
            savepoints: Vec::new(),
        });
        Ok(())
    }
    /// Retain a named restore point inside the active transaction. A
    /// savepoint issued outside a transaction starts one.
    pub fn savepoint(&mut self, name: &str) -> Result<()> {
        if name.is_empty() {
            return Err(Error::new(ErrorKind::Sql, "savepoint name cannot be empty"));
        }
        if self.tx.is_none() {
            self.begin()?;
        }
        let tx = self.tx.as_mut().expect("transaction started");
        let staged = tx.staged.clone();
        tx.savepoints.push((name.to_string(), staged));
        Ok(())
    }
    pub fn release_savepoint(&mut self, name: &str) -> Result<()> {
        let tx = self
            .tx
            .as_mut()
            .ok_or_else(|| Error::new(ErrorKind::Sql, "no transaction in progress"))?;
        let index = tx
            .savepoints
            .iter()
            .rposition(|(saved, _)| saved == name)
            .ok_or_else(|| Error::new(ErrorKind::Sql, format!("no such savepoint: {name}")))?;
        tx.savepoints.truncate(index);
        Ok(())
    }
    pub fn rollback_to_savepoint(&mut self, name: &str) -> Result<()> {
        let tx = self
            .tx
            .as_mut()
            .ok_or_else(|| Error::new(ErrorKind::Sql, "no transaction in progress"))?;
        let index = tx
            .savepoints
            .iter()
            .rposition(|(saved, _)| saved == name)
            .ok_or_else(|| Error::new(ErrorKind::Sql, format!("no such savepoint: {name}")))?;
        tx.staged = tx.savepoints[index].1.clone();
        tx.savepoints.truncate(index + 1);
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
            let mut staged = (*tx.base.state).clone();
            staged.catalog.temp = self.temp.clone();
            tx.staged = Some(staged);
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
        self.validate_constraints(&staged.catalog)?;
        let batch = WriteBatch::between(&tx.base.state, &staged);
        let id = tx.id;
        if batch.is_empty() {
            // ATTACH/DETACH only changes connection-local state, which is not
            // part of the WAL record. Publish it directly when nothing else
            // changed in this transaction.
            let attached_changed = staged.catalog.attached_files
                != tx.base.state.catalog.attached_files
                || staged.catalog.attached.len() != tx.base.state.catalog.attached.len()
                || staged.catalog.attached.iter().any(|(name, catalog)| {
                    tx.base
                        .state
                        .catalog
                        .attached
                        .get(name)
                        .is_none_or(|before| {
                            before.to_storage_string() != catalog.to_storage_string()
                        })
                });
            let temp = staged.catalog.temp;
            if attached_changed {
                let mut guard = self.shared.lock()?;
                let before = guard.current.clone();
                let mut next = (*before).clone();
                next.catalog.attached = staged.catalog.attached;
                next.catalog.attached_files = staged.catalog.attached_files;
                next.commit_seq = before.commit_seq.checked_add(1).ok_or_else(|| {
                    Error::new(ErrorKind::ResourceLimit, "commit sequence exhausted")
                })?;
                guard.current = Arc::new(next);
                guard.current_paged = None;
                guard.projection = None;
                guard.writer = None;
                drop(guard);
                self.temp = temp;
                self.release();
                return Ok(CommitReceipt {
                    tx_id: id,
                    commit_seq: before.commit_seq + 1,
                    durable_lsn: 0,
                });
            }
            let receipt = CommitReceipt {
                tx_id: id,
                commit_seq: tx.base.commit_seq(),
                durable_lsn: 0,
            };
            self.temp = temp;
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
        let temp = std::mem::take(&mut staged.catalog.temp);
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
        // WAL is authoritative. Projection updates may fail after durable
        // acknowledgement; publish the SQL state and preserve its receipt.
        let before = guard.current.clone();
        if let Some(projection) = &mut guard.projection {
            match projection.apply(&before, &published, &batch, receipt.durable_lsn) {
                Ok(snapshot) => {
                    guard.current_paged = Some(snapshot);
                    guard.page_error = None;
                }
                Err(error) => {
                    guard.current_paged = None;
                    guard.projection = None;
                    guard.page_error = Some(error);
                }
            }
        }
        guard.current = published;
        guard.last_tx = id;
        guard.writer = None;
        drop(guard);
        self.temp = temp;
        self.release();
        Ok(receipt)
    }
    /// Rebuild derived pages from the authoritative committed WAL state.
    pub fn rebuild_page_projection(
        &self,
        options: crate::storage::pager::PagerOptions,
    ) -> Result<()> {
        let mut guard = self.shared.lock()?;
        if guard.fenced {
            return Err(Error::new(ErrorKind::OutcomeUnknown, "reopen required"));
        }
        if guard.writer.is_some() {
            return Err(Error::new(ErrorKind::Busy, "writer lease active"));
        }
        let log = guard.log.as_ref().ok_or_else(|| {
            Error::new(ErrorKind::Sql, "in-memory database has no page projection")
        })?;
        let path = guard.wal_path.as_ref().expect("persistent WAL path");
        match paged::Projection::rebuild(
            path,
            log.database_id(),
            &guard.current,
            log.durable_lsn(),
            options,
        ) {
            Ok(projection) => {
                guard.current_paged = Some(projection.snapshot());
                guard.projection = Some(projection);
                guard.page_error = None;
                Ok(())
            }
            Err(error) => {
                guard.current_paged = None;
                guard.projection = None;
                guard.page_error = Some(error.clone());
                Err(error)
            }
        }
    }
    pub fn set_page_observer(
        &self,
        observer: Option<crate::storage::pager::PagerObserver>,
    ) -> Result<()> {
        let mut guard = self.shared.lock()?;
        if guard.fenced {
            return Err(Error::new(ErrorKind::OutcomeUnknown, "reopen required"));
        }
        guard
            .projection
            .as_mut()
            .ok_or_else(|| Error::new(ErrorKind::Sql, "page projection unavailable"))?
            .set_observer(observer)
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
        if let Statement::Pragma { name, argument } = stmt {
            if argument.is_some() && crate::pragma::is_session_setter(name) {
                return crate::pragma::set_session(name, argument.as_ref(), &mut self.pragmas)
                    .map_err(Error::from);
            }
        }
        let mut control = crate::execution::ExecutionControl::new(
            self.shared.options.execution_limits,
            self.shared.options.cancellation.clone(),
        );
        control.defer_constraints = bindings.defer_constraints();
        control.set_pragmas(self.pragmas);
        let controlled = Bindings::Controlled {
            bindings,
            control: &control,
        };
        let bindings = &controlled;
        bindings.step(0)?;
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
            Statement::Savepoint(name) => {
                self.savepoint(name)?;
                Ok(QueryResult::command("SAVEPOINT"))
            }
            Statement::ReleaseSavepoint(name) => {
                self.release_savepoint(name)?;
                Ok(QueryResult::command("RELEASE"))
            }
            Statement::RollbackTo(name) => {
                self.rollback_to_savepoint(name)?;
                Ok(QueryResult::command("ROLLBACK"))
            }
            query if crate::query::is_read(query) => {
                if let Some(tx) = &self.tx {
                    let state = tx.staged.as_ref().unwrap_or(&tx.base.state);
                    if !state.catalog.temp.is_empty() || self.temp.is_empty() {
                        read(
                            &state.catalog,
                            stmt,
                            bindings,
                            &self.shared.options,
                            self.pragmas,
                        )
                    } else {
                        let mut catalog = state.catalog.clone();
                        catalog.temp = self.temp.clone();
                        read(&catalog, stmt, bindings, &self.shared.options, self.pragmas)
                    }
                } else {
                    let snapshot = self.snapshot()?;
                    if snapshot.state.catalog.temp.is_empty() && !self.temp.is_empty() {
                        let mut catalog = snapshot.state.catalog.clone();
                        catalog.temp = self.temp.clone();
                        read(&catalog, stmt, bindings, &self.shared.options, self.pragmas)
                    } else {
                        read(
                            &snapshot.state.catalog,
                            stmt,
                            bindings,
                            &self.shared.options,
                            self.pragmas,
                        )
                    }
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
                    let result = staged.execute(stmt, bindings, self.shared.options.query_limits);
                    if result.is_ok() || bindings.partial_statement() {
                        tx.staged = Some(staged);
                    }
                    result
                })();
                let rollback = control.rollback_transaction();
                let partial = control.partial_statement();
                if rollback {
                    if self.tx.is_some() {
                        let _ = self.rollback();
                    }
                    result
                } else if result.is_ok() {
                    self.finish_owned(own, result)
                } else if partial {
                    if own {
                        match self.commit() {
                            Ok(_) => result,
                            Err(error) => {
                                self.release();
                                Err(error)
                            }
                        }
                    } else {
                        result
                    }
                } else {
                    self.finish_owned(own, result)
                }
            }
        }
    }
    /// Shared cooperative cancellation for this database and its snapshots.
    pub fn cancellation_token(&self) -> crate::CancellationToken {
        self.shared.options.cancellation.clone()
    }
    fn validate_constraints(&self, catalog: &crate::catalog::Catalog) -> Result<()> {
        let control = crate::execution::ExecutionControl::new(
            self.shared.options.execution_limits,
            self.shared.options.cancellation.clone(),
        );
        control.set_pragmas(self.pragmas);
        let empty = Bindings::empty();
        let bindings = Bindings::Controlled {
            bindings: &empty,
            control: &control,
        };
        bindings.step(0)?;
        Ok(crate::constraints::validate_catalog_bound(
            catalog, &bindings,
        )?)
    }
    pub fn execute_atomic(&mut self, sql: &str) -> Result<Vec<QueryResult>> {
        check_sql(sql, &self.shared.options)?;
        let statements = parser::parse_statements(sql)?;
        for stmt in &statements {
            params::preflight(stmt, &Bindings::empty())?;
            if matches!(
                stmt,
                Statement::Begin
                    | Statement::Commit
                    | Statement::Rollback
                    | Statement::Savepoint(_)
                    | Statement::ReleaseSavepoint(_)
                    | Statement::RollbackTo(_)
            ) {
                return Err(Error::new(
                    ErrorKind::Sql,
                    "transaction control is not allowed in an atomic batch",
                ));
            }
        }
        if statements.iter().all(crate::query::is_read) {
            return statements
                .iter()
                .map(|stmt| self.execute_bound(stmt, &Bindings::empty()))
                .collect();
        }
        let own = !self.in_transaction();
        if own {
            self.begin()?;
        }
        let previous = self.tx.as_ref().expect("active transaction").staged.clone();
        let result = (|| {
            let mut results = Vec::with_capacity(statements.len());
            for stmt in &statements {
                let mut control = crate::execution::ExecutionControl::new(
                    self.shared.options.execution_limits,
                    self.shared.options.cancellation.clone(),
                );
                control.defer_constraints = true;
                control.set_pragmas(self.pragmas);
                let empty = Bindings::empty();
                let bindings = Bindings::Controlled {
                    bindings: &empty,
                    control: &control,
                };
                results.push(self.execute_bound(stmt, &bindings)?);
            }
            let tx = self.tx.as_ref().expect("active transaction");
            self.validate_constraints(&tx.staged.as_ref().unwrap_or(&tx.base.state).catalog)?;
            Ok(results)
        })();
        if result.is_err() {
            if let Some(tx) = self.tx.as_mut() {
                tx.staged = previous;
            }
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
