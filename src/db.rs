//! Database facade: transactions, autocommit and persistence.

use std::path::{Path, PathBuf};
use std::sync::Arc;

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
    Ok(target)
}

fn acquire_lock(path: &Path) -> Result<std::fs::File> {
    let mut name = path.as_os_str().to_os_string();
    name.push(".lock");
    let name = PathBuf::from(name);
    // Opening a symlinked sidecar would follow it outside the database
    // directory, so reject one exactly as for a symlinked database file.
    if std::fs::symlink_metadata(&name).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(Error::new("database lock symlinks are not supported"));
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(&name)?;
    file.try_lock()
        .map_err(|e| Error::new(format!("database lock unavailable: {e}")))?;
    Ok(file)
}

fn lock_path(path: &Path) -> Result<(PathBuf, std::fs::File)> {
    let target = resolve_target(path)?;
    let lock = acquire_lock(&target)?;
    Ok((target, lock))
}

use crate::ast::Statement;
use crate::catalog::Catalog;
use crate::error::{Error, Result};
use crate::exec::{self, QueryResult};
use crate::params::{self, Bindings};
use crate::parser;
use crate::statement_cache::StatementCache;
use crate::{PreparedStatement, QueryLimits, Value};

pub struct Database {
    catalog: Arc<Catalog>,
    limits: Limits,
    query_limits: QueryLimits,
    lock: Option<std::fs::File>,
    path: Option<PathBuf>,
    tx: Option<Arc<Catalog>>,
    tx_dirty: bool,
    statement_cache: StatementCache,
}

impl Drop for Database {
    fn drop(&mut self) {
        // A child between fork and exec (or a duplicated OS descriptor) can
        // retain the same open-file description after our File is dropped.
        // Release the connection's lock explicitly before closing its handle.
        if let Some(lock) = &self.lock {
            let _ = lock.unlock();
        }
    }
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
            lock: None,
            path: None,
            tx: None,
            tx_dirty: false,
            statement_cache: StatementCache::default(),
        }
    }

    /// Open (or create) a database file.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_limits(path, Limits::default())
    }

    pub fn open_with_limits(path: impl AsRef<Path>, limits: Limits) -> Result<Self> {
        let (p, lock) = lock_path(path.as_ref())?;
        let catalog = if p.exists() {
            Catalog::load_from_limited(&p, limits.max_storage_bytes)?
        } else {
            Catalog::default()
        };
        Ok(Database {
            catalog: Arc::new(catalog),
            limits,
            query_limits: QueryLimits::default(),
            lock: Some(lock),
            path: Some(p),
            tx: None,
            tx_dirty: false,
            statement_cache: StatementCache::default(),
        })
    }

    /// Set bounds for subsequent SELECT executions, including prepared handles.
    pub fn set_query_limits(&mut self, limits: QueryLimits) {
        self.query_limits = limits;
    }

    /// Parse one statement without borrowing this database or resolving its schema.
    pub fn prepare(&self, sql: &str) -> Result<PreparedStatement> {
        self.check_sql(sql)?;
        PreparedStatement::parse(sql)
    }
    fn check_sql(&self, sql: &str) -> Result<()> {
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
        if let Some(p) = &self.path {
            self.catalog.save_to(p)?;
        }
        Ok(())
    }

    /// Save to a new path and make it the current database file.
    pub fn save_as(&mut self, path: impl AsRef<Path>) -> Result<()> {
        let target = resolve_target(path.as_ref())?;
        // A different spelling of the file this connection already holds must
        // reuse its lock: acquiring the same sidecar twice would fail, because
        // the existing lock is exclusive.
        if self.path.as_deref() == Some(target.as_path()) {
            return self.save();
        }
        let lock = acquire_lock(&target)?;
        self.catalog.save_to(&target)?;
        self.lock = Some(lock);
        self.path = Some(target);
        Ok(())
    }

    /// Parse and run one or more semicolon-separated statements.
    pub fn execute_sql(&mut self, sql: &str) -> Result<Vec<QueryResult>> {
        if sql.len() > self.limits.max_sql_bytes {
            return Err(Error::new("SQL input exceeds byte limit"));
        }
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
        if sql.len() > self.limits.max_sql_bytes {
            return Err(Error::new("SQL input exceeds byte limit"));
        }
        let statements = parser::parse_statements(sql)?;
        for statement in &statements {
            params::preflight(statement, &Bindings::empty())?;
        }
        if statements.iter().any(|s| {
            matches!(
                s,
                Statement::Begin | Statement::Commit | Statement::Rollback
            )
        }) {
            return Err(Error::new(
                "transaction control is not allowed in an atomic batch",
            ));
        }
        let writes = statements
            .iter()
            .any(|s| !matches!(s, Statement::Select(_)));
        if !writes {
            return statements.into_iter().map(|s| self.execute(s)).collect();
        }
        let mut staged = self.tx.as_ref().unwrap_or(&self.catalog).clone();
        let mut results = Vec::with_capacity(statements.len());
        for statement in statements {
            results.push(exec::execute_stmt_bound(
                Arc::make_mut(&mut staged),
                &statement,
                &Bindings::empty(),
                self.query_limits,
            )?);
        }
        if self.tx.is_some() {
            self.tx = Some(staged);
            self.tx_dirty = true;
        } else {
            if let Some(path) = &self.path {
                staged.save_to(path)?;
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
        if self.tx.is_some() {
            return Err(Error::new("a transaction is already in progress"));
        }
        self.tx = Some(self.catalog.clone());
        self.tx_dirty = false;
        Ok(())
    }

    /// Commit only after persistence succeeds. A failed write leaves the
    /// transaction active so the caller can retry or roll it back.
    pub fn commit(&mut self) -> Result<()> {
        let tx = self
            .tx
            .as_ref()
            .ok_or_else(|| Error::new("no transaction in progress"))?;
        if self.tx_dirty {
            if let Some(p) = &self.path {
                tx.save_to(p)?;
            }
        }
        self.catalog = self.tx.take().expect("transaction checked above");
        self.tx_dirty = false;
        Ok(())
    }

    pub fn rollback(&mut self) -> Result<()> {
        if self.tx.take().is_none() {
            return Err(Error::new("no transaction in progress"));
        }
        self.tx_dirty = false;
        Ok(())
    }

    pub fn execute(&mut self, stmt: Statement) -> Result<QueryResult> {
        self.execute_bound(&stmt, &Bindings::empty())
    }
    fn execute_bound(&mut self, stmt: &Statement, bindings: &Bindings<'_>) -> Result<QueryResult> {
        params::preflight(stmt, bindings)?;
        let query_limits = self.query_limits;
        match stmt {
            Statement::Select(select) => {
                exec::select_rows(self.current(), select, bindings, query_limits)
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
            other => {
                let writes = !matches!(other, Statement::Select(_));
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
                        )?;
                        staged.save_to(path)?;
                        self.catalog = staged;
                        return Ok(result);
                    }
                }
                let result =
                    exec::execute_stmt_bound(self.current_mut(), other, bindings, query_limits)?;
                if writes && self.tx.is_some() {
                    self.tx_dirty = true;
                }
                Ok(result)
            }
        }
    }

    pub fn table_names(&self) -> Vec<String> {
        self.current().tables.keys().cloned().collect()
    }

    pub fn schema_text(&self) -> String {
        let mut s = String::new();
        for t in self.current().tables.values() {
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
                if c.not_null && !c.primary_key {
                    s.push_str(" NOT NULL");
                }
                if c.unique {
                    s.push_str(" UNIQUE");
                }
                if let Some(value) = &c.default {
                    s.push_str(" DEFAULT ");
                    s.push_str(&sql_literal(value));
                }
                if i + 1 < t.columns.len() {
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
                s.push_str(&format!(
                    "CREATE {}INDEX IF NOT EXISTS {} ON {} ({});\n",
                    if index.unique { "UNIQUE " } else { "" },
                    quote_ident(&index.name),
                    quote_ident(&t.name),
                    index
                        .columns
                        .iter()
                        .map(|c| quote_ident(c))
                        .collect::<Vec<_>>()
                        .join(", ")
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
        s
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
    fn dropping_connection_unlocks_even_if_an_os_handle_was_duplicated() {
        let dir = std::env::temp_dir().join(format!("rusql-inherited-lock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.db");
        let db = Database::open(&path).unwrap();
        let inherited = db.lock.as_ref().unwrap().try_clone().unwrap();
        drop(db);
        let reopened = Database::open(&path);
        assert!(
            reopened.is_ok(),
            "a duplicated descriptor retained the connection lock"
        );
        drop(reopened);
        drop(inherited);
        std::fs::remove_dir_all(dir).unwrap();
    }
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
}
