//! Database facade: transactions, autocommit and persistence.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Input bounds applied before parsing SQL or loading storage.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_sql_bytes: usize,
    pub max_storage_bytes: u64,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            max_sql_bytes: 16 * 1024 * 1024,
            max_storage_bytes: 256 * 1024 * 1024,
        }
    }
}

/// File connection settings. Connections retain their lock until dropped.
#[derive(Debug, Clone, Copy)]
pub struct OpenOptions {
    pub read_only: bool,
    pub busy_timeout: Duration,
    pub limits: Limits,
}

impl Default for OpenOptions {
    fn default() -> Self {
        Self {
            read_only: false,
            busy_timeout: Duration::ZERO,
            limits: Limits::default(),
        }
    }
}

/// Resolve a database path once for opening and saving: the parent is
/// canonicalized and the requested file name is appended. Different spellings
/// of one file therefore compare equal, and symlinks are rejected.
fn resolve_target(path: &Path) -> Result<PathBuf> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let target = parent.canonicalize()?.join(
        path.file_name()
            .ok_or_else(|| Error::new("database path needs a file name"))?,
    );
    if std::fs::symlink_metadata(&target).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(Error::new("database symlinks are not supported"));
    }
    validate_main_links(&target)?;
    Ok(target)
}

fn validate_main_links(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.nlink() > 1 && metadata.is_file() => {
                return Err(Error::new("hardlinked database files are not supported"));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn acquire_lock(path: &Path, shared: bool, timeout: Duration) -> Result<std::fs::File> {
    let mut name = path.as_os_str().to_os_string();
    name.push(".lock");
    let name = PathBuf::from(name);
    let exists = match std::fs::symlink_metadata(&name) {
        Ok(meta) if meta.is_file() => true,
        Ok(_) => {
            return Err(Error::new(
                "database lock must be a regular file, not a symlink or directory",
            ))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    if !shared || !exists {
        options.write(true).create(true).truncate(false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(&name)?;
    if !file.metadata()?.is_file() {
        return Err(Error::new("database lock must be a regular file"));
    }
    let started = Instant::now();
    loop {
        let result = if shared {
            file.try_lock_shared()
        } else {
            file.try_lock()
        };
        match result {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => {
                let remaining = timeout.saturating_sub(started.elapsed());
                if remaining.is_zero() {
                    return Err(Error::new(
                        "database lock unavailable: busy timeout expired",
                    ));
                }
                std::thread::sleep(remaining.min(Duration::from_millis(10)));
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        }
    }
}

fn journal_exists(path: &Path) -> Result<bool> {
    let mut journal = path.as_os_str().to_os_string();
    journal.push(".journal");
    match std::fs::symlink_metadata(Path::new(&journal)) {
        Ok(meta) if meta.is_file() => Ok(true),
        Ok(_) => Err(Error::new(
            "database journal must be a regular file, not a symlink or directory",
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn same_file(left: &Path, right: &Path) -> Result<bool> {
    let metadata = |path: &Path| match std::fs::metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Error::from(error)),
    };
    let (Some(left_meta), Some(right_meta)) = (metadata(left)?, metadata(right)?) else {
        return Ok(false);
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if left_meta.dev() == right_meta.dev() && left_meta.ino() == right_meta.ino() {
            return Ok(true);
        }
    }
    #[cfg(not(unix))]
    let _ = (left_meta, right_meta);
    Ok(left.canonicalize()? == right.canonicalize()?)
}

use crate::ast::Statement;
use crate::catalog::Catalog;
use crate::error::{Error, Result};
use crate::exec::{self, QueryResult};
use crate::params::{self, Bindings};
use crate::parser;
use crate::statement_cache::StatementCache;
use crate::{CancellationToken, ExecutionLimits, PreparedStatement, QueryLimits, Value};

fn is_read_query(statement: &Statement) -> bool {
    crate::query::is_read(statement)
}

pub struct Database {
    catalog: Arc<Catalog>,
    limits: Limits,
    query_limits: QueryLimits,
    execution_limits: ExecutionLimits,
    cancellation: CancellationToken,
    read_only: bool,
    busy_timeout: Duration,
    foreign_keys: bool,
    case_sensitive_like: bool,
    synchronous: crate::execution::SyncMode,
    poisoned: Cell<bool>,
    lock: Option<std::fs::File>,
    path: Option<PathBuf>,
    tx: Option<Arc<Catalog>>,
    tx_dirty: bool,
    savepoints: Vec<(String, Arc<Catalog>, bool)>,
    statement_cache: StatementCache,
}

impl Default for Database {
    fn default() -> Self {
        Database::new()
    }
}

impl Database {
    /// In-memory database.
    pub fn new() -> Self {
        Self::with_limits(Limits::default())
    }

    pub fn with_limits(limits: Limits) -> Self {
        Database {
            catalog: Arc::new(Catalog::default()),
            limits,
            query_limits: QueryLimits::default(),
            execution_limits: ExecutionLimits::default(),
            cancellation: CancellationToken::new(),
            read_only: false,
            busy_timeout: Duration::ZERO,
            foreign_keys: true,
            case_sensitive_like: false,
            synchronous: crate::execution::SyncMode::Full,
            poisoned: Cell::new(false),
            lock: None,
            path: None,
            tx: None,
            tx_dirty: false,
            savepoints: Vec::new(),
            statement_cache: StatementCache::default(),
        }
    }

    /// Open (or create) a database file.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_limits(path, Limits::default())
    }

    pub fn open_with_limits(path: impl AsRef<Path>, limits: Limits) -> Result<Self> {
        Self::open_with_options(
            path,
            OpenOptions {
                limits,
                ..OpenOptions::default()
            },
        )
    }

    /// Open a connection with a lifetime shared reader lock or exclusive writer
    /// lock. Live readers exclude writers; a writer excludes every other
    /// connection. Read-only opens may briefly acquire an exclusive lock to
    /// finish a previously committed journal before loading their snapshot.
    pub fn open_with_options(path: impl AsRef<Path>, options: OpenOptions) -> Result<Self> {
        let target = resolve_target(path.as_ref())?;
        let started = Instant::now();
        let lock = loop {
            let remaining = options.busy_timeout.saturating_sub(started.elapsed());
            let lock = acquire_lock(&target, options.read_only, remaining)?;
            if options.read_only && journal_exists(&target)? {
                lock.unlock()?;
                drop(lock);
                let remaining = options.busy_timeout.saturating_sub(started.elapsed());
                let exclusive = acquire_lock(&target, false, remaining)?;
                crate::storage::recover(&target, options.limits.max_storage_bytes)?;
                exclusive.unlock()?;
                drop(exclusive);
                // Check again after acquiring shared: another writer may have
                // run between releasing exclusive and obtaining shared.
                continue;
            }
            if !options.read_only {
                crate::storage::recover(&target, options.limits.max_storage_bytes)?;
            }
            break lock;
        };
        let catalog = if target.exists() {
            Catalog::load_from_limited(&target, options.limits.max_storage_bytes)?
        } else if options.read_only {
            return Err(Error::new("read-only database file does not exist"));
        } else {
            Catalog::default()
        };
        Ok(Database {
            catalog: Arc::new(catalog),
            limits: options.limits,
            query_limits: QueryLimits::default(),
            execution_limits: ExecutionLimits::default(),
            cancellation: CancellationToken::new(),
            read_only: options.read_only,
            busy_timeout: options.busy_timeout,
            foreign_keys: true,
            case_sensitive_like: false,
            synchronous: crate::execution::SyncMode::Full,
            poisoned: Cell::new(false),
            lock: Some(lock),
            path: Some(target),
            tx: None,
            tx_dirty: false,
            savepoints: Vec::new(),
            statement_cache: StatementCache::default(),
        })
    }

    fn ensure_healthy(&self) -> Result<()> {
        if self.poisoned.get() {
            return Err(Error::new("database commit outcome is indeterminate; close and reopen database before further use"));
        }
        Ok(())
    }

    fn ensure_writable(&self) -> Result<()> {
        self.ensure_healthy()?;
        if self.read_only {
            return Err(Error::new("database connection is read-only"));
        }
        Ok(())
    }

    fn persistence_result(&self, result: Result<()>) -> Result<()> {
        if result
            .as_ref()
            .err()
            .is_some_and(crate::storage::commit_is_indeterminate)
        {
            self.poisoned.set(true);
        }
        result
    }

    fn persist(&self, catalog: &Catalog, path: &Path) -> Result<()> {
        validate_main_links(path)?;
        self.persistence_result(catalog.save_to(path))
    }

    /// Set bounds for subsequent SELECT executions, including prepared handles.
    pub fn set_query_limits(&mut self, limits: QueryLimits) {
        self.query_limits = limits;
    }

    pub fn set_execution_limits(&mut self, limits: ExecutionLimits) {
        self.execution_limits = limits;
    }

    pub fn cancellation_token(&self) -> CancellationToken {
        self.cancellation.clone()
    }

    fn pragma_settings(&self) -> crate::execution::PragmaSettings {
        crate::execution::PragmaSettings {
            foreign_keys: self.foreign_keys,
            case_sensitive_like: self.case_sensitive_like,
            busy_timeout_ms: self.busy_timeout.as_millis().min(u64::MAX as u128) as u64,
            synchronous: self.synchronous,
        }
    }

    fn apply_pragma_settings(&mut self, settings: crate::execution::PragmaSettings) {
        self.foreign_keys = settings.foreign_keys;
        self.case_sensitive_like = settings.case_sensitive_like;
        self.busy_timeout = Duration::from_millis(settings.busy_timeout_ms);
        self.synchronous = settings.synchronous;
    }

    fn session_pragma(&mut self, statement: &Statement) -> Result<Option<QueryResult>> {
        if let Statement::Pragma { name, argument } = statement {
            if argument.is_some() && crate::pragma::is_session_setter(name) {
                let mut settings = self.pragma_settings();
                let result = crate::pragma::set_session(name, argument.as_ref(), &mut settings)?;
                self.apply_pragma_settings(settings);
                return Ok(Some(result));
            }
        }
        Ok(None)
    }

    /// Parse and validate an entire CSV import before publishing one INSERT.
    pub fn import_csv(&mut self, table: &str, input: &str) -> Result<usize> {
        self.ensure_writable()?;
        self.check_sql(input)?;
        match crate::csv::prepare_import(self.current(), table, input)? {
            Some(statement) => match self.execute(statement)? {
                QueryResult::Command { affected, .. } => Ok(affected),
                _ => unreachable!("CSV import executes INSERT"),
            },
            None => Ok(0),
        }
    }

    pub fn export_csv(&self, table: &str) -> Result<String> {
        self.ensure_healthy()?;
        crate::csv::export_table(self.current(), table)
    }

    pub fn dump_sql(&self) -> Result<String> {
        self.ensure_healthy()?;
        crate::dump::export_catalog(self.current(), &self.schema_text_with_triggers(false))
    }

    pub fn restore_sql(&mut self, input: &str) -> Result<()> {
        self.ensure_writable()?;
        self.execute_atomic(input).map(|_| ())
    }

    /// Parse one statement without borrowing this database or resolving its schema.
    pub fn prepare(&self, sql: &str) -> Result<PreparedStatement> {
        self.check_sql(sql)?;
        PreparedStatement::parse(sql)
    }
    fn check_sql(&self, sql: &str) -> Result<()> {
        self.ensure_healthy()?;
        if sql.len() > self.limits.max_sql_bytes {
            return Err(Error::new("SQL input exceeds byte limit"));
        }
        Ok(())
    }
    pub fn prepare_cached(&mut self, sql: &str) -> Result<PreparedStatement> {
        self.check_sql(sql)?;
        if let Some(p) = self.statement_cache.get(sql) {
            return Ok(p);
        }
        let p = self.prepare(sql)?;
        self.statement_cache.insert(p.clone());
        Ok(p)
    }
    pub fn execute_prepared(
        &mut self,
        prepared: &PreparedStatement,
        values: &[Value],
    ) -> Result<QueryResult> {
        self.check_sql(&prepared.inner.sql)?;
        let bindings = Bindings::positional(&prepared.inner.parameters, values)?;
        self.execute_bound(&prepared.inner.statement, &bindings)
    }
    pub fn execute_prepared_named(
        &mut self,
        prepared: &PreparedStatement,
        values: &[(&str, Value)],
    ) -> Result<QueryResult> {
        self.check_sql(&prepared.inner.sql)?;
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
    /// Read one statement through an owned snapshot cursor. Simple SELECTs stream.
    pub fn query(&self, sql: &str) -> Result<crate::QueryCursor> {
        self.query_params(sql, &[])
    }

    /// Cursor bindings are copied once and remain independent of caller values.
    pub fn query_params(&self, sql: &str, values: &[Value]) -> Result<crate::QueryCursor> {
        let prepared = self.prepare(sql)?;
        self.query_prepared(&prepared, values)
    }

    /// Start a cursor against the current transaction or committed snapshot.
    pub fn query_prepared(
        &self,
        prepared: &PreparedStatement,
        values: &[Value],
    ) -> Result<crate::QueryCursor> {
        self.check_sql(&prepared.inner.sql)?;
        let snapshot = self.tx.as_ref().unwrap_or(&self.catalog).clone();
        let control = crate::execution::ExecutionControl::new(
            self.execution_limits,
            self.cancellation.clone(),
        );
        crate::cursor::QueryCursor::new(
            snapshot,
            prepared,
            values.to_vec(),
            self.query_limits,
            control,
            self.pragma_settings(),
        )
    }

    pub fn set_statement_cache_capacity(&mut self, capacity: usize) {
        self.statement_cache.set_capacity(capacity);
    }
    pub fn clear_statement_cache(&mut self) {
        self.statement_cache.clear();
    }

    pub fn in_transaction(&self) -> bool {
        self.tx.is_some()
    }

    /// Persist the committed catalog to the current file (if any).
    pub fn save(&self) -> Result<()> {
        self.ensure_writable()?;
        if let Some(p) = &self.path {
            self.persist(&self.catalog, p)?;
        }
        Ok(())
    }

    /// Save to a new path and make it the current database file.
    pub fn save_as(&mut self, path: impl AsRef<Path>) -> Result<()> {
        self.ensure_writable()?;
        let target = resolve_target(path.as_ref())?;
        if let Some(current) = &self.path {
            for suffix in [".lock", ".journal", ".wal"] {
                let mut sidecar = current.as_os_str().to_os_string();
                sidecar.push(suffix);
                let sidecar = PathBuf::from(sidecar);
                if target == sidecar || same_file(&target, &sidecar)? {
                    return Err(Error::new("save destination is a database sidecar"));
                }
            }
            for suffix in [".lock", ".journal", ".wal"] {
                let mut sidecar = target.as_os_str().to_os_string();
                sidecar.push(suffix);
                let sidecar = PathBuf::from(sidecar);
                if *current == sidecar || same_file(current, &sidecar)? {
                    return Err(Error::new(
                        "save destination sidecar overlaps the current database",
                    ));
                }
            }
        }
        // A different spelling of the file this connection already holds must
        // reuse its lock: acquiring the same sidecar twice would fail, because
        // the existing lock is exclusive.
        if self.path.as_deref() == Some(target.as_path()) {
            return self.save();
        }
        let lock = acquire_lock(&target, false, self.busy_timeout)?;
        crate::storage::recover(&target, self.limits.max_storage_bytes)?;
        self.persist(&self.catalog, &target)?;
        if let Some(old_lock) = &self.lock {
            let _ = old_lock.unlock();
        }
        self.lock = Some(lock);
        self.path = Some(target);
        Ok(())
    }

    /// Parse and run one or more semicolon-separated statements.
    pub fn execute_sql(&mut self, sql: &str) -> Result<Vec<QueryResult>> {
        self.check_sql(sql)?;
        let statements = parser::parse_statements(sql)?;
        for statement in &statements {
            params::preflight(statement, &Bindings::empty())?;
        }
        let mut out = Vec::with_capacity(statements.len());
        for s in statements {
            out.push(self.execute(s)?);
        }
        Ok(out)
    }

    /// Execute a batch atomically, saving once. Transaction-control statements
    /// are rejected. Within an existing transaction this acts as a savepoint:
    /// failure restores the state from before the batch.
    pub fn execute_atomic(&mut self, sql: &str) -> Result<Vec<QueryResult>> {
        self.check_sql(sql)?;
        let statements = parser::parse_statements(sql)?;
        for statement in &statements {
            params::preflight(statement, &Bindings::empty())?;
        }
        if statements.iter().any(|s| {
            matches!(
                s,
                Statement::Begin
                    | Statement::Commit
                    | Statement::Rollback
                    | Statement::Savepoint(_)
                    | Statement::ReleaseSavepoint(_)
                    | Statement::RollbackTo(_)
            )
        }) {
            return Err(Error::new(
                "transaction control is not allowed in an atomic batch",
            ));
        }
        let writes = statements.iter().any(|s| !is_read_query(s));
        if !writes {
            return statements.into_iter().map(|s| self.execute(s)).collect();
        }
        self.ensure_writable()?;
        let mut staged = self.tx.as_ref().unwrap_or(&self.catalog).clone();
        let mut results = Vec::with_capacity(statements.len());
        for statement in statements {
            if let Some(result) = self.session_pragma(&statement)? {
                results.push(result);
                continue;
            }
            let mut control = crate::execution::ExecutionControl::new(
                self.execution_limits,
                self.cancellation.clone(),
            );
            control.defer_constraints = true;
            control.set_pragmas(self.pragma_settings());
            let empty = Bindings::empty();
            let bindings = Bindings::Controlled {
                bindings: &empty,
                control: &control,
            };
            bindings.step(0)?;
            results.push(exec::execute_stmt_bound(
                Arc::make_mut(&mut staged),
                &statement,
                &bindings,
                self.query_limits,
            )?);
        }
        let final_control = crate::execution::ExecutionControl::new(
            self.execution_limits,
            self.cancellation.clone(),
        );
        final_control.set_pragmas(self.pragma_settings());
        let empty = Bindings::empty();
        let final_bindings = Bindings::Controlled {
            bindings: &empty,
            control: &final_control,
        };
        final_bindings.step(0)?;
        crate::constraints::validate_catalog_bound(&staged, &final_bindings)?;
        if self.tx.is_some() {
            self.tx = Some(staged);
            self.tx_dirty = true;
        } else {
            if let Some(path) = &self.path {
                self.persist(&staged, path)?;
            }
            self.catalog = staged;
        }
        Ok(results)
    }

    fn current(&self) -> &Catalog {
        self.tx.as_ref().unwrap_or(&self.catalog)
    }

    fn current_mut(&mut self) -> &mut Catalog {
        match &mut self.tx {
            Some(t) => Arc::make_mut(t),
            None => Arc::make_mut(&mut self.catalog),
        }
    }

    pub fn begin(&mut self) -> Result<()> {
        self.ensure_healthy()?;
        if self.tx.is_some() {
            return Err(Error::new("a transaction is already in progress"));
        }
        self.tx = Some(self.catalog.clone());
        self.tx_dirty = false;
        self.savepoints.clear();
        Ok(())
    }
    /// Retain a named restore point inside the active transaction. A
    /// savepoint issued outside a transaction starts one.
    pub fn savepoint(&mut self, name: &str) -> Result<()> {
        self.ensure_healthy()?;
        if name.is_empty() {
            return Err(Error::new("savepoint name cannot be empty"));
        }
        if self.tx.is_none() {
            self.begin()?;
        }
        self.savepoints.push((
            name.to_string(),
            self.tx.clone().expect("transaction started"),
            self.tx_dirty,
        ));
        Ok(())
    }
    pub fn release_savepoint(&mut self, name: &str) -> Result<()> {
        self.ensure_healthy()?;
        if self.tx.is_none() {
            return Err(Error::new("no transaction in progress"));
        }
        let index = self
            .savepoints
            .iter()
            .rposition(|(saved, _, _)| saved == name)
            .ok_or_else(|| Error::new(format!("no such savepoint: {name}")))?;
        self.savepoints.truncate(index);
        Ok(())
    }
    pub fn rollback_to_savepoint(&mut self, name: &str) -> Result<()> {
        self.ensure_healthy()?;
        if self.tx.is_none() {
            return Err(Error::new("no transaction in progress"));
        }
        let index = self
            .savepoints
            .iter()
            .rposition(|(saved, _, _)| saved == name)
            .ok_or_else(|| Error::new(format!("no such savepoint: {name}")))?;
        self.tx = Some(self.savepoints[index].1.clone());
        self.tx_dirty = self.savepoints[index].2;
        self.savepoints.truncate(index + 1);
        Ok(())
    }

    /// Ordinary persistence failures leave the transaction active for retry or
    /// rollback. An indeterminate outcome requires closing and reopening.
    pub fn commit(&mut self) -> Result<()> {
        self.ensure_healthy()?;
        let tx = self
            .tx
            .as_ref()
            .ok_or_else(|| Error::new("no transaction in progress"))?;
        if self.tx_dirty {
            if let Some(p) = &self.path {
                self.persist(tx, p)?;
            }
        }
        self.catalog = self.tx.take().expect("transaction checked above");
        self.tx_dirty = false;
        self.savepoints.clear();
        Ok(())
    }

    pub fn rollback(&mut self) -> Result<()> {
        self.ensure_healthy()?;
        if self.tx.take().is_none() {
            return Err(Error::new("no transaction in progress"));
        }
        self.tx_dirty = false;
        self.savepoints.clear();
        Ok(())
    }

    pub fn execute(&mut self, stmt: Statement) -> Result<QueryResult> {
        self.execute_bound(&stmt, &Bindings::empty())
    }
    fn execute_bound(&mut self, stmt: &Statement, bindings: &Bindings<'_>) -> Result<QueryResult> {
        self.ensure_healthy()?;
        if let Some(result) = self.session_pragma(stmt)? {
            return Ok(result);
        }
        let control = crate::execution::ExecutionControl::new(
            self.execution_limits,
            self.cancellation.clone(),
        );
        control.set_pragmas(self.pragma_settings());
        let controlled = Bindings::Controlled {
            bindings,
            control: &control,
        };
        let bindings = &controlled;
        bindings.step(0)?;
        params::preflight(stmt, bindings)?;
        if !is_read_query(stmt)
            && !matches!(
                stmt,
                Statement::Begin
                    | Statement::Commit
                    | Statement::Rollback
                    | Statement::Savepoint(_)
                    | Statement::ReleaseSavepoint(_)
                    | Statement::RollbackTo(_)
            )
        {
            self.ensure_writable()?;
        }
        // IF NOT EXISTS is a true no-op even for legacy files: do not migrate
        // bytes or mark a read-only transaction dirty for an existing index.
        if let Statement::CreateIndex {
            name,
            table,
            if_not_exists: true,
            ..
        } = stmt
        {
            if self
                .current()
                .get_table(table)?
                .indexes
                .values()
                .any(|index| index.name.eq_ignore_ascii_case(name))
            {
                return Ok(QueryResult::command("CREATE INDEX"));
            }
        }
        let query_limits = self.query_limits;
        match stmt {
            query if is_read_query(query) => {
                crate::query::execute(self.current(), query, bindings, query_limits)
            }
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
            other => {
                let writes = !is_read_query(other);
                // Stage file-backed autocommit writes. If execution or saving
                // fails, the committed in-memory catalog stays unchanged.
                if writes && self.tx.is_none() {
                    if let Some(path) = &self.path {
                        let mut staged = self.catalog.clone();
                        let result = exec::execute_stmt_bound(
                            Arc::make_mut(&mut staged),
                            other,
                            bindings,
                            query_limits,
                        );
                        match result {
                            Ok(result) => {
                                staged.save_attached()?;
                                self.persist(&staged, path)?;
                                self.catalog = staged;
                                return Ok(result);
                            }
                            Err(error)
                                if control.partial_statement()
                                    && !control.rollback_transaction() =>
                            {
                                staged.save_attached()?;
                                self.persist(&staged, path)?;
                                self.catalog = staged;
                                return Err(error);
                            }
                            Err(error) => return Err(error),
                        }
                    }
                }
                let result =
                    exec::execute_stmt_bound(self.current_mut(), other, bindings, query_limits);
                let partial = control.partial_statement();
                let rollback = control.rollback_transaction();
                if writes && (result.is_ok() || (partial && !rollback)) {
                    self.current().save_attached()?;
                    if self.tx.is_some() {
                        self.tx_dirty = true;
                    }
                }
                if rollback && self.tx.is_some() {
                    self.rollback()?;
                }
                result
            }
        }
    }

    /// Diagnostic metadata remains available after an indeterminate commit.
    pub fn table_names(&self) -> Vec<String> {
        self.current().tables.keys().cloned().collect()
    }

    pub fn try_table_names(&self) -> Result<Vec<String>> {
        self.ensure_healthy()?;
        Ok(self.table_names())
    }

    pub fn try_schema_text(&self) -> Result<String> {
        self.ensure_healthy()?;
        Ok(self.schema_text())
    }

    /// Diagnostic metadata remains available after an indeterminate commit.
    pub fn schema_text(&self) -> String {
        self.schema_text_with_triggers(true)
    }

    fn schema_text_with_triggers(&self, triggers: bool) -> String {
        let mut s = String::new();
        for t in self.current().tables.values() {
            let constraints = crate::constraints::schema_create_lines(self.current(), t);
            s.push_str(&format!("CREATE TABLE {} (\n", quote_ident(&t.name)));
            for (i, c) in t.columns.iter().enumerate() {
                s.push_str(&format!(
                    "  {} {}",
                    quote_ident(&c.name),
                    c.data_type.name()
                ));
                if c.primary_key {
                    s.push_str(" PRIMARY KEY");
                }
                if c.autoincrement {
                    s.push_str(" AUTOINCREMENT");
                }
                if c.not_null && !c.primary_key {
                    s.push_str(" NOT NULL");
                }
                if c.unique {
                    s.push_str(" UNIQUE");
                }
                if let Some(collation) = c.collation {
                    s.push_str(" COLLATE ");
                    s.push_str(collation.name());
                }
                if let Some(value) = &c.default {
                    s.push_str(" DEFAULT ");
                    s.push_str(&sql_literal(value));
                }
                if i + 1 < t.columns.len() || !constraints.is_empty() {
                    s.push(',');
                }
                s.push('\n');
            }
            for (index, constraint) in constraints.iter().enumerate() {
                s.push_str("  ");
                s.push_str(constraint);
                if index + 1 < constraints.len() {
                    s.push(',');
                }
                s.push('\n');
            }
            s.push_str(");\n");
            // CREATE TABLE regenerates canonical constraint indexes. A valid
            // catalog may instead use custom backing indexes, so reproduce its
            // exact definitions and remove any regenerated extras.
            let automatic: std::collections::BTreeMap<_, _> = t
                .columns
                .iter()
                .filter(|c| c.unique || c.primary_key)
                .map(|c| (format!("{}_{}_uniq", t.name, c.name), c.name.clone()))
                .collect();
            let conflicts: Vec<_> = automatic
                .iter()
                .filter(|(name, column)| {
                    t.indexes.get(*name).is_some_and(|idx| {
                        !idx.unique
                            || idx.columns.len() != 1
                            || !idx.columns[0].eq_ignore_ascii_case(column)
                    })
                })
                .collect();
            let mut temporary = Vec::new();
            for (_, column) in &conflicts {
                let mut suffix = temporary.len();
                let name = loop {
                    let candidate = format!("__rusql_schema_{suffix}");
                    if !t.indexes.contains_key(&candidate)
                        && !automatic.contains_key(&candidate)
                        && !temporary.contains(&candidate)
                    {
                        break candidate;
                    }
                    suffix += 1;
                };
                s.push_str(&format!(
                    "CREATE UNIQUE INDEX {} ON {} ({});\n",
                    quote_ident(&name),
                    quote_ident(&t.name),
                    quote_ident(column)
                ));
                temporary.push(name);
            }
            for (name, _) in &conflicts {
                s.push_str(&format!(
                    "DROP INDEX {} ON {};\n",
                    quote_ident(name),
                    quote_ident(&t.name)
                ));
            }
            for index in t.indexes.values() {
                let rendered = index
                    .keys
                    .iter()
                    .map(|key| match &key.expr {
                        crate::ast::Expr::Column { table: None, name } => quote_ident(name),
                        expr => crate::render::expr_sql(expr)
                            .unwrap_or_else(|_| quote_ident(&index.name)),
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                let where_sql = index
                    .where_clause
                    .as_ref()
                    .and_then(|expr| crate::render::expr_sql(expr).ok())
                    .map_or_else(String::new, |expr| format!(" WHERE {expr}"));
                s.push_str(&format!(
                    "CREATE {}INDEX IF NOT EXISTS {} ON {} ({}){};\n",
                    if index.unique { "UNIQUE " } else { "" },
                    quote_ident(&index.name),
                    quote_ident(&t.name),
                    rendered,
                    where_sql
                ));
            }
            for name in automatic
                .keys()
                .filter(|name| !t.indexes.contains_key(*name))
                .chain(temporary.iter())
            {
                s.push_str(&format!(
                    "DROP INDEX {} ON {};\n",
                    quote_ident(name),
                    quote_ident(&t.name)
                ));
            }
        }
        for statement in crate::constraints::schema_foreign_lines(self.current()) {
            s.push_str(&statement);
        }
        for view in self.current().views.values() {
            if let Ok(statement) = crate::render::view_sql(view) {
                s.push_str(&statement);
                s.push('\n');
            }
        }
        for trigger in self.current().triggers.values() {
            if !triggers {
                break;
            }
            if let Ok(statement) = crate::render::trigger_sql(trigger) {
                s.push_str(&statement);
                s.push('\n');
            }
        }
        s
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        // Release explicitly: a concurrent process spawn can briefly inherit a
        // descriptor before close-on-exec, which should not extend our lock.
        if let Some(lock) = &self.lock {
            let _ = lock.unlock();
        }
    }
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn sql_literal(value: &crate::value::Value) -> String {
    use crate::value::Value;
    match value {
        Value::Text(text) => format!("'{}'", text.replace('\'', "''")),
        Value::Real(real) if real.is_finite() && real.fract() == 0.0 => format!("{real:.1}"),
        Value::Real(real) if !real.is_finite() => format!("'{real}'"),
        _ => value.to_display(),
    }
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;
    #[test]
    fn begin_shares_snapshot_until_first_write() {
        let mut db = Database::new();
        db.execute_sql("CREATE TABLE t (n INTEGER); INSERT INTO t VALUES (1)")
            .unwrap();
        db.begin().unwrap();
        assert!(Arc::ptr_eq(&db.catalog, db.tx.as_ref().unwrap()));
        db.execute_sql("SELECT * FROM t").unwrap();
        assert!(Arc::ptr_eq(&db.catalog, db.tx.as_ref().unwrap()));
        db.rollback().unwrap();
        db.begin().unwrap();
        db.execute_sql("INSERT INTO t VALUES (2)").unwrap();
        assert_eq!(db.catalog.get_table("t").unwrap().rows.len(), 1);
        db.rollback().unwrap();
        assert_eq!(db.catalog.get_table("t").unwrap().rows.len(), 1);
    }

    #[test]
    fn indeterminate_persistence_blocks_all_fallible_data_and_transaction_routes() {
        let mut db = Database::new();
        db.execute_sql("CREATE TABLE t(n INTEGER); INSERT INTO t VALUES(1)")
            .unwrap();
        let prepared = db.prepare("SELECT * FROM t").unwrap();
        db.begin().unwrap();
        let result = db.persistence_result(Err(Error::new(
            "commit outcome indeterminate: injected persistent I/O failure",
        )));
        assert!(result.is_err());
        for result in [
            db.execute_sql("SELECT * FROM t").map(|_| ()),
            db.execute_prepared(&prepared, &[]).map(|_| ()),
            db.execute_atomic("SELECT * FROM t").map(|_| ()),
            db.prepare("SELECT 1").map(|_| ()),
            db.save(),
            db.begin(),
            db.commit(),
            db.rollback(),
            db.import_csv("t", "n\n2\n").map(|_| ()),
            db.export_csv("t").map(|_| ()),
            db.dump_sql().map(|_| ()),
            db.restore_sql("SELECT 1"),
            db.try_schema_text().map(|_| ()),
            db.try_table_names().map(|_| ()),
        ] {
            assert!(result.unwrap_err().message.contains("indeterminate"));
        }
        assert_eq!(db.table_names(), vec!["t"]);
        assert!(db.in_transaction());
    }

    #[test]
    fn ordinary_persistence_error_does_not_poison_transaction_retry_or_rollback() {
        let mut db = Database::new();
        db.begin().unwrap();
        assert!(db
            .persistence_result(Err(Error::new("disk full before journal publication")))
            .is_err());
        db.execute_sql("SELECT 1").unwrap();
        db.rollback().unwrap();
    }
}
