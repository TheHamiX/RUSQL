//! Disk-authoritative SQL. Only schema and fixed working buffers reside in RAM.
use super::{
    codec,
    disk_query::{self, DiskRead},
    disk_store::{DiskSnapshot, DiskStore, DiskTxn},
    spill::{Config, RelationBuilder},
    write_batch::{Identity, State},
    ColumnId, CommitReceipt, Error, ErrorKind, Options, Result, RowId, TableId, WriteBatch,
};
use crate::{
    ast::*,
    catalog::{resolve_columns, Catalog, Table},
    eval::{eval_expr_bound, sql_truthy},
    execution::ExecutionControl,
    params::Bindings,
    QueryResult, Row, Value,
};
use std::{
    path::Path,
    sync::{Arc, Mutex},
};

#[path = "disk_interchange.rs"]
pub mod interchange;
#[path = "disk_migration.rs"]
pub mod migration;

const META: i64 = 0;
const DATA: i64 = 1;
const INDEX: i64 = 2;
fn number(n: u64) -> Value {
    Value::Blob(n.to_be_bytes().to_vec())
}
fn id(v: &Value) -> crate::Result<u64> {
    if let Value::Blob(b) = v {
        if let Ok(a) = <&[u8; 8]>::try_from(b.as_slice()) {
            return Ok(u64::from_be_bytes(*a));
        }
    }
    Err(crate::Error::new("invalid disk identity"))
}
fn row_key(t: TableId, r: RowId) -> Vec<Value> {
    vec![Value::Integer(DATA), number(t.0), number(r.0)]
}
fn row_bounds(t: TableId) -> (Vec<Value>, Vec<Value>) {
    (
        vec![Value::Integer(DATA), number(t.0)],
        vec![
            Value::Integer(DATA),
            number(t.0),
            number(u64::MAX),
            Value::Null,
        ],
    )
}
fn sql_error(e: impl std::fmt::Display) -> crate::Error {
    crate::Error::new(e.to_string())
}
fn encode_row(row: &Row, max: usize) -> crate::Result<Vec<u8>> {
    codec::encode(
        &WriteBatch {
            puts: vec![(TableId(1), RowId(1), row.clone())],
            ..Default::default()
        },
        max,
    )
    .map_err(sql_error)
}
fn decode_row(b: &[u8]) -> crate::Result<Row> {
    let mut x = codec::decode(b).map_err(sql_error)?;
    if x.puts.len() != 1 {
        return Err(sql_error("invalid disk row"));
    }
    Ok(x.puts.remove(0).2)
}
fn next(n: &mut u64) -> crate::Result<u64> {
    *n = n
        .checked_add(1)
        .ok_or_else(|| sql_error("identity space exhausted"))?;
    Ok(*n)
}

#[derive(Clone)]
pub struct Snapshot {
    state: Arc<State>,
    pages: DiskSnapshot,
    options: Options,
    spill: Config,
}
impl Snapshot {
    pub fn resident_row_count(&self) -> usize {
        self.state
            .catalog
            .tables
            .values()
            .map(|t| t.rows.len())
            .sum()
    }
    pub fn commit_seq(&self) -> u64 {
        self.pages.commit_seq()
    }
    pub fn schema_version(&self) -> u64 {
        self.state.schema_version
    }
    pub fn table_id(&self, name: &str) -> Result<TableId> {
        self.state
            .identities
            .get(&name.to_ascii_lowercase())
            .map(|i| i.id)
            .ok_or_else(|| Error::new(ErrorKind::Sql, "no such table"))
    }
    pub fn column_id(&self, table: &str, column: &str) -> Result<ColumnId> {
        let definition = self.state.catalog.get_table(table)?;
        let position = definition
            .column_index(column)
            .ok_or_else(|| Error::new(ErrorKind::Sql, "no such column"))?;
        self.state
            .identities
            .get(&table.to_ascii_lowercase())
            .and_then(|identity| identity.columns.get(position))
            .copied()
            .ok_or_else(|| Error::new(ErrorKind::Corruption, "missing column identity"))
    }
    pub fn validate_export_path(&self, destination: impl AsRef<Path>) -> Result<()> {
        Ok(self.pages.validate_export_path(destination.as_ref())?)
    }
    pub fn metadata(&self, key: &str) -> Option<&[u8]> {
        self.state.metadata.get(key).map(Vec::as_slice)
    }
    pub fn row_ids(&self, name: &str) -> Result<Vec<RowId>> {
        Ok(self
            .scan(name)?
            .map(|r| r.map(|(id, _)| RowId(id)))
            .collect::<crate::Result<_>>()?)
    }
    pub fn scan_table(&self, name: &str) -> Result<disk_query::RowScan<'_>> {
        Ok(self.scan(name)?)
    }
    pub fn execute_sql(&self, sql: &str) -> Result<Vec<QueryResult>> {
        super::check_sql(sql, &self.options)?;
        let statements = crate::parser::parse_statements(sql)?;
        let control = ExecutionControl::new(
            self.options.execution_limits,
            self.options.cancellation.clone(),
        );
        let empty = Bindings::empty();
        let bindings = Bindings::Controlled {
            bindings: &empty,
            control: &control,
        };
        statements
            .iter()
            .map(|s| {
                if !crate::query::is_read(s) {
                    return Err(Error::new(ErrorKind::Sql, "snapshot accepts only reads"));
                }
                Ok(disk_query::execute(
                    self,
                    s,
                    &bindings,
                    self.options.query_limits,
                    self.spill,
                )?)
            })
            .collect()
    }
    /// Adapt disk-spooled rows to the shared bounded column-batch API.
    pub fn query_cursor(
        &self,
        sql: &str,
        limits: crate::query::CursorLimits,
    ) -> Result<crate::query::Cursor> {
        let rows = self.query(sql)?;
        let columns = rows.columns().to_vec();
        let mut cursor = crate::query::Cursor::from_rows(rows, columns, limits)?;
        cursor.set_schema_version(self.schema_version());
        Ok(cursor)
    }
    pub fn prepare(&self, sql: &str) -> Result<crate::PreparedStatement> {
        super::check_sql(sql, &self.options)?;
        Ok(crate::PreparedStatement::parse(sql)?)
    }
    pub fn execute_prepared(
        &self,
        prepared: &crate::PreparedStatement,
        values: &[Value],
    ) -> Result<QueryResult> {
        super::check_sql(&prepared.inner.sql, &self.options)?;
        let bindings = Bindings::positional(&prepared.inner.parameters, values)?;
        self.execute_bound(&prepared.inner.statement, &bindings)
    }
    pub fn execute_prepared_named(
        &self,
        prepared: &crate::PreparedStatement,
        values: &[(&str, Value)],
    ) -> Result<QueryResult> {
        super::check_sql(&prepared.inner.sql, &self.options)?;
        let bindings = Bindings::named(&prepared.inner.parameters, values)?;
        self.execute_bound(&prepared.inner.statement, &bindings)
    }
    fn execute_bound(&self, statement: &Statement, values: &Bindings<'_>) -> Result<QueryResult> {
        if !crate::query::is_read(statement) {
            return Err(Error::new(ErrorKind::Sql, "snapshot accepts only reads"));
        }
        let control = ExecutionControl::new(
            self.options.execution_limits,
            self.options.cancellation.clone(),
        );
        control.step(0)?;
        let bindings = Bindings::Controlled {
            bindings: values,
            control: &control,
        };
        crate::params::preflight(statement, &bindings)?;
        Ok(disk_query::execute(
            self,
            statement,
            &bindings,
            self.options.query_limits,
            self.spill,
        )?)
    }
    /// Execute one read using an owned disk spool instead of collecting output in RAM.
    pub fn query(&self, sql: &str) -> Result<Cursor> {
        self.query_params(sql, &[])
    }
    pub fn query_params(&self, sql: &str, values: &[Value]) -> Result<Cursor> {
        self.query_prepared(&self.prepare(sql)?, values)
    }
    pub fn query_named(&self, sql: &str, values: &[(&str, Value)]) -> Result<Cursor> {
        self.query_prepared_named(&self.prepare(sql)?, values)
    }
    pub fn query_prepared(
        &self,
        prepared: &crate::PreparedStatement,
        values: &[Value],
    ) -> Result<Cursor> {
        super::check_sql(&prepared.inner.sql, &self.options)?;
        let bindings = Bindings::positional(&prepared.inner.parameters, values)?;
        self.query_bound(&prepared.inner.statement, &bindings)
    }
    pub fn query_prepared_named(
        &self,
        prepared: &crate::PreparedStatement,
        values: &[(&str, Value)],
    ) -> Result<Cursor> {
        super::check_sql(&prepared.inner.sql, &self.options)?;
        let bindings = Bindings::named(&prepared.inner.parameters, values)?;
        self.query_bound(&prepared.inner.statement, &bindings)
    }
    fn query_bound(&self, statement: &Statement, values: &Bindings<'_>) -> Result<Cursor> {
        if !crate::query::is_read(statement) {
            return Err(Error::new(ErrorKind::Sql, "cursor requires one read"));
        }
        let control = ExecutionControl::new(
            self.options.execution_limits,
            self.options.cancellation.clone(),
        );
        control.step(0)?;
        let bindings = Bindings::Controlled {
            bindings: values,
            control: &control,
        };
        crate::params::preflight(statement, &bindings)?;
        let output = disk_query::relation(
            self,
            statement,
            &bindings,
            self.options.query_limits,
            self.spill,
        )?;
        Ok(Cursor {
            columns: output.columns,
            rows: output.rows.iter()?,
            cancellation: self.options.cancellation.clone(),
            done: false,
        })
    }
}
impl DiskRead for Snapshot {
    fn probe(
        &self,
        name: &str,
        columns: &[String],
        wanted: &[Value],
    ) -> crate::Result<Option<disk_query::RowScan<'_>>> {
        let table = self.state.catalog.get_table(name)?;
        let definitions = index_definitions(&self.state.catalog, table);
        let Some((index, _)) = definitions.iter().enumerate().find(|(_, candidate)| {
            candidate.len() == columns.len()
                && candidate
                    .iter()
                    .zip(columns)
                    .all(|(a, b)| a.eq_ignore_ascii_case(b))
        }) else {
            return Ok(None);
        };
        let tid = table_id(&self.state, name)?;
        let positions = resolve_columns(&table.columns, columns)?;
        let prefix = vec![
            Value::Integer(INDEX),
            number(tid.0),
            number(index as u64),
            number(key_hash(wanted)),
        ];
        let mut upper = prefix.clone();
        upper.push(number(u64::MAX));
        upper.push(Value::Null);
        let cursor = self.pages.scan(Some(prefix), Some(upper));
        let wanted = wanted.to_vec();
        let pages = self.pages.clone();
        Ok(Some(Box::new(cursor.filter_map(move |item| {
            let result = (|| {
                let (k, _) = item.map_err(sql_error)?;
                if k.len() != 5 {
                    return Err(sql_error("invalid disk index key"));
                }
                let rid = id(&k[4])?;
                let bytes = pages
                    .get(&row_key(tid, RowId(rid)))
                    .map_err(sql_error)?
                    .ok_or_else(|| sql_error("dangling disk index"))?;
                let row = decode_row(&bytes)?;
                Ok((rid, row))
            })();
            match result {
                Ok((rid, row)) if key(&row, &positions) == wanted => Some(Ok((rid, row))),
                Ok(_) => None,
                Err(e) => Some(Err(e)),
            }
        }))))
    }
    fn catalog(&self) -> &Catalog {
        &self.state.catalog
    }
    fn scan(&self, name: &str) -> crate::Result<disk_query::RowScan<'_>> {
        let t = self
            .state
            .identities
            .get(&name.to_ascii_lowercase())
            .ok_or_else(|| sql_error(format!("no such table: {name}")))?
            .id;
        let (lo, hi) = row_bounds(t);
        let iter = self.pages.scan(Some(lo), Some(hi));
        Ok(Box::new(iter.map(|r| {
            let (k, v) = r.map_err(sql_error)?;
            if k.len() != 3 {
                return Err(sql_error("invalid disk row key"));
            }
            Ok((id(&k[2])?, decode_row(&v)?))
        })))
    }
}
pub struct Cursor {
    columns: Vec<String>,
    rows: super::spill::RowIter,
    cancellation: crate::CancellationToken,
    done: bool,
}
impl Cursor {
    pub fn columns(&self) -> &[String] {
        &self.columns
    }
}
impl Iterator for Cursor {
    type Item = crate::Result<Row>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        if self.cancellation.is_cancelled() {
            self.done = true;
            return Some(Err(sql_error("execution cancelled")));
        }
        let next = self.rows.next();
        if next.is_none() || next.as_ref().is_some_and(|item| item.is_err()) {
            self.done = true;
        }
        next
    }
}
struct Transaction {
    state: State,
    rows: DiskTxn,
}
struct Shared {
    store: DiskStore,
    writer: Option<u64>,
    next_connection: u64,
}
pub struct Database {
    shared: Arc<Mutex<Shared>>,
    tx: Option<Transaction>,
    options: Options,
    spill: Config,
    connection: u64,
}
impl Drop for Database {
    fn drop(&mut self) {
        let _ = self.rollback();
    }
}
impl Database {
    /// Source-volume ceilings are logical quotas, not memory reservations.
    /// Disk defaults allow an arbitrarily large source with fixed cache/spills.
    pub fn default_options() -> Options {
        Options::default()
    }
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_options(path, Self::default_options())
    }
    pub fn open_with_options(path: impl AsRef<Path>, options: Options) -> Result<Self> {
        migration::ensure_complete(path.as_ref())?;
        let store = DiskStore::open(path.as_ref(), options.pager_options)?;
        let db = Self {
            shared: Arc::new(Mutex::new(Shared {
                store,
                writer: None,
                next_connection: 1,
            })),
            tx: None,
            options,
            spill: Config::default(),
            connection: 1,
        };
        db.snapshot()?;
        Ok(db)
    }
    pub fn import(source: impl AsRef<Path>, destination: impl AsRef<Path>) -> Result<Self> {
        migration::migrate(source, destination, Self::default_options())
    }
    pub fn export(&self, destination: impl AsRef<Path>) -> Result<()> {
        migration::export(&self.snapshot()?, destination)
    }
    pub fn is_persistent(&self) -> bool {
        true
    }
    pub fn cancellation_token(&self) -> crate::CancellationToken {
        self.options.cancellation.clone()
    }
    pub fn set_storage_observer(
        &mut self,
        observer: Option<crate::storage::wal::Observer>,
    ) -> Result<()> {
        if self.in_transaction() {
            return Err(Error::new(
                ErrorKind::Sql,
                "storage observer cannot change inside a transaction",
            ));
        }
        self.shared
            .lock()
            .map_err(|_| Error::new(ErrorKind::Sql, "coordinator poisoned"))?
            .store
            .set_observer(observer);
        Ok(())
    }
    pub fn set_storage_backend(&mut self, factory: crate::storage::wal::IoFactory) -> Result<()> {
        if self.in_transaction() {
            return Err(Error::new(
                ErrorKind::Sql,
                "storage backend cannot change inside a transaction",
            ));
        }
        let mut shared = self
            .shared
            .lock()
            .map_err(|_| Error::new(ErrorKind::Sql, "coordinator poisoned"))?;
        if shared.writer.is_some() {
            return Err(Error::new(ErrorKind::Busy, "writer is active"));
        }
        shared.store.set_backend_factory(factory)?;
        Ok(())
    }
    pub fn prepare(&self, sql: &str) -> Result<crate::PreparedStatement> {
        super::check_sql(sql, &self.options)?;
        Ok(crate::PreparedStatement::parse(sql)?)
    }
    pub fn metadata(&self, key: &str) -> Result<Option<Vec<u8>>> {
        Ok(self.snapshot()?.metadata(key).map(<[u8]>::to_vec))
    }
    pub fn set_metadata(&mut self, key: &str, value: Vec<u8>) -> Result<()> {
        self.change_metadata(key, Some(value))
    }
    pub fn remove_metadata(&mut self, key: &str) -> Result<()> {
        self.change_metadata(key, None)
    }
    fn change_metadata(&mut self, key: &str, value: Option<Vec<u8>>) -> Result<()> {
        ExecutionControl::new(
            self.options.execution_limits,
            self.options.cancellation.clone(),
        )
        .step(0)?;
        if key.is_empty() {
            return Err(Error::new(ErrorKind::Sql, "metadata key cannot be empty"));
        }
        let own = self.tx.is_none();
        if own {
            self.begin()?;
        }
        let old = self.tx.as_ref().unwrap().state.clone();
        let tx = self.tx.as_mut().unwrap();
        match value {
            Some(value) => {
                tx.state.metadata.insert(key.into(), value);
            }
            None => {
                tx.state.metadata.remove(key);
            }
        }
        if let Err(error) = super::check_metadata(&tx.state, &self.options) {
            tx.state = old;
            if own {
                self.rollback()?;
            }
            return Err(error);
        }
        if own {
            if let Err(error) = self.commit() {
                self.rollback()?;
                return Err(error);
            }
        }
        Ok(())
    }
    pub fn set_spill_config(&mut self, config: Config) {
        self.spill = config;
    }
    /// Stream an arbitrarily large input through one private transaction root.
    /// Rows never collect into a transaction-sized Vec; final constraints run
    /// before publication. Existing transactions retain a statement savepoint.
    pub fn bulk_insert<I>(&mut self, table: &str, columns: &[String], rows: I) -> Result<usize>
    where
        I: IntoIterator<Item = crate::Result<Row>>,
    {
        let entry_control = ExecutionControl::new(
            self.options.execution_limits,
            self.options.cancellation.clone(),
        );
        entry_control.step(0)?;
        let own = self.tx.is_none();
        if own {
            self.begin()?
        }
        let tx = self.tx.as_mut().unwrap();
        let save = tx.rows.savepoint();
        let old = tx.state.clone();
        let result = (|| -> Result<usize> {
            let definition = tx.state.catalog.get_table(table)?.clone();
            let tid = table_id(&tx.state, table)?;
            let positions = if columns.is_empty() {
                (0..definition.columns.len()).collect()
            } else {
                resolve_columns(&definition.columns, columns)?
            };
            if positions
                .iter()
                .enumerate()
                .any(|(i, p)| positions[..i].contains(p))
            {
                return Err(sql_error("duplicate INSERT target column").into());
            }
            let control = ExecutionControl::new(
                self.options.execution_limits,
                self.options.cancellation.clone(),
            );
            let mut count = 0;
            for source in rows {
                control.step(1)?;
                let source = source?;
                if source.len() != positions.len() {
                    return Err(sql_error("INSERT column/value count mismatch").into());
                }
                let mut row = definition
                    .columns
                    .iter()
                    .map(|c| c.default.clone().unwrap_or(Value::Null))
                    .collect::<Row>();
                for (&i, value) in positions.iter().zip(source) {
                    row[i] = value.coerce_to(definition.columns[i].data_type)?;
                }
                let rid = RowId(next(&mut tx.state.next_row)?);
                put_row(tx, tid, rid, &row, &self.options)?;
                count += 1;
            }
            let empty = Bindings::empty();
            let b = Bindings::Controlled {
                bindings: &empty,
                control: &control,
            };
            validate(&view(tx, &self.options, self.spill), &b, self.spill, true)?;
            Ok(count)
        })();
        match result {
            Ok(count) => {
                if own {
                    self.commit_owned()?;
                }
                Ok(count)
            }
            Err(e) => {
                let tx = self.tx.as_mut().unwrap();
                tx.rows.restore(&save)?;
                tx.state = old;
                if own {
                    self.rollback()?
                }
                Err(e)
            }
        }
    }

    pub fn connect(&self) -> Result<Self> {
        let mut g = self
            .shared
            .lock()
            .map_err(|_| Error::new(ErrorKind::Sql, "coordinator poisoned"))?;
        g.next_connection += 1;
        Ok(Self {
            shared: self.shared.clone(),
            tx: None,
            options: self.options.clone(),
            spill: self.spill,
            connection: g.next_connection,
        })
    }
    fn load(pages: DiskSnapshot, options: Options, spill: Config) -> Result<Snapshot> {
        let state = if let Some(bytes) = pages.get(&[Value::Integer(META)])? {
            codec::recover_checkpoint(&bytes)?.0
        } else {
            State::default()
        };
        if state
            .catalog
            .tables
            .values()
            .any(|t| !t.rows.is_empty() || t.indexes.values().any(|i| !i.map.is_empty()))
            || state.identities.values().any(|i| !i.rows.is_empty())
        {
            return Err(Error::new(
                ErrorKind::Corruption,
                "disk schema contains row payloads",
            ));
        }
        super::check_metadata(&state, &options)?;
        Ok(Snapshot {
            state: Arc::new(state),
            pages,
            options,
            spill,
        })
    }
    pub fn snapshot(&self) -> Result<Snapshot> {
        if let Some(tx) = &self.tx {
            return Ok(Snapshot {
                state: Arc::new(tx.state.clone()),
                pages: tx.rows.snapshot(),
                options: self.options.clone(),
                spill: self.spill,
            });
        }
        let g = self
            .shared
            .lock()
            .map_err(|_| Error::new(ErrorKind::Sql, "coordinator poisoned"))?;
        Self::load(g.store.snapshot(), self.options.clone(), self.spill)
    }
    pub fn begin(&mut self) -> Result<()> {
        if self.tx.is_some() {
            return Err(Error::new(ErrorKind::Sql, "transaction already active"));
        }
        let mut g = self
            .shared
            .lock()
            .map_err(|_| Error::new(ErrorKind::Sql, "coordinator poisoned"))?;
        if g.writer.is_some() {
            return Err(Error::new(ErrorKind::Busy, "writer is active"));
        }
        let state = Self::load(g.store.snapshot(), self.options.clone(), self.spill)?
            .state
            .as_ref()
            .clone();
        let rows = g.store.begin()?;
        g.writer = Some(self.connection);
        self.tx = Some(Transaction { state, rows });
        Ok(())
    }
    pub fn in_transaction(&self) -> bool {
        self.tx.is_some()
    }
    pub fn rollback(&mut self) -> Result<()> {
        self.tx = None;
        let mut g = self
            .shared
            .lock()
            .map_err(|_| Error::new(ErrorKind::Sql, "coordinator poisoned"))?;
        if g.writer == Some(self.connection) {
            g.writer = None
        }
        Ok(())
    }
    fn commit_owned(&mut self) -> Result<CommitReceipt> {
        match self.commit() {
            Ok(receipt) => Ok(receipt),
            Err(error) => {
                // An implicit transaction belongs to this operation. A failed
                // commit must not leave its private state visible or writer held.
                let _ = self.rollback();
                Err(error)
            }
        }
    }
    pub fn commit(&mut self) -> Result<CommitReceipt> {
        let view = self.snapshot()?;
        let control = ExecutionControl::new(
            self.options.execution_limits,
            self.options.cancellation.clone(),
        );
        let empty = Bindings::empty();
        let b = Bindings::Controlled {
            bindings: &empty,
            control: &control,
        };
        validate(&view, &b, self.spill, true)?;
        let tx = self
            .tx
            .as_mut()
            .ok_or_else(|| Error::new(ErrorKind::Sql, "no active transaction"))?;
        tx.rows.put(
            vec![Value::Integer(META)],
            codec::checkpoint(&tx.state, 0, self.options.max_wal_payload_bytes)?,
        )?;
        let tx = self.tx.take().unwrap();
        let mut g = self
            .shared
            .lock()
            .map_err(|_| Error::new(ErrorKind::Sql, "coordinator poisoned"))?;
        let receipt = g.store.commit(tx.rows);
        g.writer = None;
        Ok(receipt?)
    }
    pub fn checkpoint(&self) -> Result<()> {
        if self.tx.is_some() {
            return Err(Error::new(
                ErrorKind::Sql,
                "cannot checkpoint active transaction",
            ));
        }
        self.shared
            .lock()
            .map_err(|_| Error::new(ErrorKind::Sql, "coordinator poisoned"))?
            .store
            .checkpoint()?;
        Ok(())
    }
    pub fn execute_sql(&mut self, sql: &str) -> Result<Vec<QueryResult>> {
        super::check_sql(sql, &self.options)?;
        let statements = crate::parser::parse_statements(sql)?;
        for s in &statements {
            crate::params::preflight(s, &Bindings::empty())?;
        }
        statements.iter().map(|s| self.execute(s)).collect()
    }
    pub fn execute_atomic(&mut self, sql: &str) -> Result<Vec<QueryResult>> {
        super::check_sql(sql, &self.options)?;
        let statements = crate::parser::parse_statements(sql)?;
        if statements.iter().any(|s| {
            matches!(
                s,
                Statement::Begin | Statement::Commit | Statement::Rollback
            )
        }) {
            return Err(Error::new(
                ErrorKind::Sql,
                "transaction control in atomic batch",
            ));
        }
        for s in &statements {
            crate::params::preflight(s, &Bindings::empty())?
        }
        if statements.iter().all(crate::query::is_read) {
            return statements.iter().map(|s| self.execute(s)).collect();
        }
        let own = self.tx.is_none();
        if own {
            self.begin()?
        }
        let save = self.tx.as_ref().unwrap().rows.savepoint();
        let state = self.tx.as_ref().unwrap().state.clone();
        let result = (|| {
            let mut out = Vec::new();
            for s in &statements {
                out.push(self.execute_inner(s, true)?)
            }
            let view = self.snapshot()?;
            let control = ExecutionControl::new(
                self.options.execution_limits,
                self.options.cancellation.clone(),
            );
            let empty = Bindings::empty();
            let b = Bindings::Controlled {
                bindings: &empty,
                control: &control,
            };
            validate(&view, &b, self.spill, true)?;
            Ok(out)
        })();
        match result {
            Ok(out) => {
                if own {
                    self.commit_owned()?;
                }
                Ok(out)
            }
            Err(e) => {
                if own {
                    self.rollback()?
                } else {
                    let t = self.tx.as_mut().unwrap();
                    t.rows.restore(&save)?;
                    t.state = state;
                }
                Err(e)
            }
        }
    }
    pub fn query(&self, sql: &str) -> Result<Cursor> {
        self.snapshot()?.query(sql)
    }
    pub fn query_params(&self, sql: &str, values: &[Value]) -> Result<Cursor> {
        self.snapshot()?.query_params(sql, values)
    }
    pub fn query_named(&self, sql: &str, values: &[(&str, Value)]) -> Result<Cursor> {
        self.snapshot()?.query_named(sql, values)
    }
    pub fn query_prepared(
        &self,
        prepared: &crate::PreparedStatement,
        values: &[Value],
    ) -> Result<Cursor> {
        self.snapshot()?.query_prepared(prepared, values)
    }
    pub fn query_prepared_named(
        &self,
        prepared: &crate::PreparedStatement,
        values: &[(&str, Value)],
    ) -> Result<Cursor> {
        self.snapshot()?.query_prepared_named(prepared, values)
    }
    pub fn execute_named(&mut self, sql: &str, values: &[(&str, Value)]) -> Result<QueryResult> {
        let prepared = self.prepare(sql)?;
        self.execute_prepared_named(&prepared, values)
    }
    pub fn execute_prepared_named(
        &mut self,
        prepared: &crate::PreparedStatement,
        values: &[(&str, Value)],
    ) -> Result<QueryResult> {
        super::check_sql(&prepared.inner.sql, &self.options)?;
        let bindings = Bindings::named(&prepared.inner.parameters, values)?;
        self.execute_bound(&prepared.inner.statement, &bindings, false)
    }
    pub fn execute_params(&mut self, sql: &str, values: &[Value]) -> Result<QueryResult> {
        let p = self.prepare(sql)?;
        self.execute_prepared(&p, values)
    }
    pub fn execute_prepared(
        &mut self,
        p: &crate::PreparedStatement,
        values: &[Value],
    ) -> Result<QueryResult> {
        super::check_sql(&p.inner.sql, &self.options)?;
        let b = Bindings::positional(&p.inner.parameters, values)?;
        self.execute_bound(&p.inner.statement, &b, false)
    }
    pub fn execute(&mut self, s: &Statement) -> Result<QueryResult> {
        self.execute_inner(s, false)
    }
    /// Execute a statement inside an atomic script whose final references are
    /// validated by commit. RESTRICT and local constraints remain immediate.
    pub fn execute_deferred(&mut self, s: &Statement) -> Result<QueryResult> {
        if self.tx.is_none() {
            return Err(Error::new(ErrorKind::Sql, "no active transaction"));
        }
        self.execute_inner(s, true)
    }
    fn execute_inner(&mut self, s: &Statement, defer: bool) -> Result<QueryResult> {
        let empty = Bindings::empty();
        self.execute_bound(s, &empty, defer)
    }
    fn execute_bound(
        &mut self,
        s: &Statement,
        values: &Bindings<'_>,
        defer: bool,
    ) -> Result<QueryResult> {
        match s {
            Statement::Begin => {
                self.begin()?;
                return Ok(QueryResult::command("BEGIN"));
            }
            Statement::Commit => {
                self.commit()?;
                return Ok(QueryResult::command("COMMIT"));
            }
            Statement::Rollback => {
                self.rollback()?;
                return Ok(QueryResult::command("ROLLBACK"));
            }
            _ => {}
        }
        let mut control = ExecutionControl::new(
            self.options.execution_limits,
            self.options.cancellation.clone(),
        );
        control.defer_constraints = defer;
        control.step(0)?;
        let bindings = Bindings::Controlled {
            bindings: values,
            control: &control,
        };
        crate::params::preflight(s, &bindings)?;
        if crate::query::is_read(s) {
            return Ok(disk_query::execute(
                &self.snapshot()?,
                s,
                &bindings,
                self.options.query_limits,
                self.spill,
            )?);
        }
        let own = self.tx.is_none();
        if own {
            self.begin()?
        }
        let before = self.snapshot()?;
        let tx = self.tx.as_mut().unwrap();
        let save = tx.rows.savepoint();
        let old = tx.state.clone();
        let spill = self.spill;
        let options = self.options.clone();
        let result = disk_query::with_statement(
            &before,
            s,
            &bindings,
            self.options.query_limits,
            spill,
            |body, b| mutate(tx, &before, body, b, &options, spill).map_err(sql_error),
        )
        .map_err(Error::from)
        .and_then(|r| {
            let after = self.snapshot()?;
            validate(&after, &bindings, spill, !defer)?;
            Ok(r)
        });
        match result {
            Ok(r) => {
                if own {
                    self.commit_owned()?;
                }
                Ok(r)
            }
            Err(e) => {
                let tx = self.tx.as_mut().unwrap();
                tx.rows.restore(&save)?;
                tx.state = old;
                if own {
                    self.rollback()?
                }
                Err(e)
            }
        }
    }
}

fn view(tx: &Transaction, options: &Options, spill: Config) -> Snapshot {
    Snapshot {
        state: Arc::new(tx.state.clone()),
        pages: tx.rows.snapshot(),
        options: options.clone(),
        spill,
    }
}
fn table_id(state: &State, name: &str) -> crate::Result<TableId> {
    state
        .identities
        .get(&name.to_ascii_lowercase())
        .map(|x| x.id)
        .ok_or_else(|| sql_error(format!("no such table: {name}")))
}
fn get_row(snapshot: &Snapshot, t: TableId, r: RowId) -> crate::Result<Option<Row>> {
    snapshot
        .pages
        .get(&row_key(t, r))
        .map_err(sql_error)?
        .map(|b| decode_row(&b))
        .transpose()
}
fn put_row(
    tx: &mut Transaction,
    t: TableId,
    rid: RowId,
    row: &Row,
    options: &Options,
) -> crate::Result<()> {
    let name = tx
        .state
        .identities
        .iter()
        .find(|(_, i)| i.id == t)
        .map(|(n, _)| n.clone())
        .ok_or_else(|| sql_error("missing table identity"))?;
    let table = tx.state.catalog.get_table(&name)?;
    let definitions = index_definitions(&tx.state.catalog, table);
    let old = tx
        .rows
        .get(&row_key(t, rid))
        .map_err(sql_error)?
        .map(|b| decode_row(&b))
        .transpose()?;
    for (index, columns) in definitions.iter().enumerate() {
        let positions = resolve_columns(&table.columns, columns)?;
        if let Some(old) = &old {
            tx.rows
                .remove(index_key(t, index, rid, &key(old, &positions)))
                .map_err(sql_error)?;
        }
        tx.rows
            .put(index_key(t, index, rid, &key(row, &positions)), Vec::new())
            .map_err(sql_error)?;
    }
    tx.rows
        .put(
            row_key(t, rid),
            encode_row(row, options.pager_options.max_value_bytes)?,
        )
        .map_err(sql_error)
}
fn remove_row(tx: &mut Transaction, t: TableId, rid: RowId) -> crate::Result<()> {
    let name = tx
        .state
        .identities
        .iter()
        .find(|(_, i)| i.id == t)
        .map(|(n, _)| n.clone())
        .ok_or_else(|| sql_error("missing table identity"))?;
    let table = tx.state.catalog.get_table(&name)?;
    let definitions = index_definitions(&tx.state.catalog, table);
    if let Some(bytes) = tx.rows.get(&row_key(t, rid)).map_err(sql_error)? {
        let row = decode_row(&bytes)?;
        for (index, columns) in definitions.iter().enumerate() {
            let positions = resolve_columns(&table.columns, columns)?;
            tx.rows
                .remove(index_key(t, index, rid, &key(&row, &positions)))
                .map_err(sql_error)?;
        }
    }
    tx.rows.remove(row_key(t, rid)).map_err(sql_error)
}

fn scope(table: &Table, row: &Row) -> crate::eval::Scope {
    let mut scope = crate::validate::table_scope(table, &table.name);
    for (e, v) in scope.entries.iter_mut().zip(row) {
        e.2 = v.clone()
    }
    scope
}
fn mutate(
    tx: &mut Transaction,
    before: &Snapshot,
    s: &Statement,
    b: &Bindings<'_>,
    options: &Options,
    spill: Config,
) -> crate::Result<QueryResult> {
    let mut count = 0;
    let result = match s {
        Statement::Insert {
            table,
            columns,
            rows,
        } => {
            let definition = tx.state.catalog.get_table(table)?.clone();
            let tid = table_id(&tx.state, table)?;
            let positions = if columns.is_empty() {
                (0..definition.columns.len()).collect()
            } else {
                resolve_columns(&definition.columns, columns)?
            };
            if positions
                .iter()
                .enumerate()
                .any(|(i, p)| positions[..i].contains(p))
            {
                return Err(sql_error("duplicate INSERT target column"));
            }
            for exprs in rows {
                b.step(1)?;
                if exprs.len() != positions.len() {
                    return Err(sql_error("INSERT column/value count mismatch"));
                }
                let mut row = definition
                    .columns
                    .iter()
                    .map(|c| c.default.clone().unwrap_or(Value::Null))
                    .collect::<Row>();
                for (&i, e) in positions.iter().zip(exprs) {
                    crate::validate::expression(e, &crate::eval::Scope::default(), false, b)?;
                    row[i] = eval_expr_bound(e, &crate::eval::Scope::default(), None, b)?
                        .coerce_to(definition.columns[i].data_type)?;
                }
                let rid = RowId(next(&mut tx.state.next_row)?);
                put_row(tx, tid, rid, &row, options)?;
                count += 1;
            }
            QueryResult::Command {
                tag: "INSERT".into(),
                affected: count,
            }
        }
        Statement::InsertSelect {
            table,
            columns,
            query,
        } => {
            let definition = tx.state.catalog.get_table(table)?.clone();
            let tid = table_id(&tx.state, table)?;
            let positions = if columns.is_empty() {
                (0..definition.columns.len()).collect()
            } else {
                resolve_columns(&definition.columns, columns)?
            };
            if positions
                .iter()
                .enumerate()
                .any(|(i, p)| positions[..i].contains(p))
            {
                return Err(sql_error("duplicate INSERT target column"));
            }
            let source = disk_query::relation(before, query, b, options.query_limits, spill)?;
            if source.columns.len() != positions.len() {
                return Err(sql_error(
                    "INSERT query width does not match target columns",
                ));
            }
            for source in source.rows.iter()? {
                b.step(1)?;
                let source = source?;
                let mut row = definition
                    .columns
                    .iter()
                    .map(|c| c.default.clone().unwrap_or(Value::Null))
                    .collect::<Row>();
                for (&i, v) in positions.iter().zip(source) {
                    row[i] = v.coerce_to(definition.columns[i].data_type)?;
                }
                let rid = RowId(next(&mut tx.state.next_row)?);
                put_row(tx, tid, rid, &row, options)?;
                count += 1;
            }
            QueryResult::Command {
                tag: "INSERT".into(),
                affected: count,
            }
        }
        Statement::Update {
            table,
            assignments,
            where_clause,
        } => {
            let definition = tx.state.catalog.get_table(table)?.clone();
            let tid = table_id(&tx.state, table)?;
            let layout = crate::validate::table_scope(&definition, &definition.name);
            if let Some(e) = where_clause {
                crate::validate::expression(e, &layout, false, b)?
            }
            let positions = assignments
                .iter()
                .map(|(n, e)| {
                    crate::validate::expression(e, &layout, false, b)?;
                    definition
                        .column_index(n)
                        .ok_or_else(|| sql_error(format!("no such column: {n}")))
                })
                .collect::<crate::Result<Vec<_>>>()?;
            if positions
                .iter()
                .enumerate()
                .any(|(i, p)| positions[..i].contains(p))
            {
                return Err(sql_error("duplicate UPDATE column"));
            }
            for old in before.scan(table)? {
                b.step(1)?;
                let (rid, old) = old?;
                let scope = scope(&definition, &old);
                if !where_clause
                    .as_ref()
                    .map(|e| eval_expr_bound(e, &scope, None, b).and_then(|v| sql_truthy(&v)))
                    .transpose()?
                    .unwrap_or(true)
                {
                    continue;
                }
                let mut row = old;
                for ((_, e), &i) in assignments.iter().zip(&positions) {
                    row[i] = eval_expr_bound(e, &scope, None, b)?
                        .coerce_to(definition.columns[i].data_type)?;
                }
                put_row(tx, tid, RowId(rid), &row, options)?;
                count += 1;
            }
            QueryResult::Command {
                tag: "UPDATE".into(),
                affected: count,
            }
        }
        Statement::Delete {
            table,
            where_clause,
        } => {
            let definition = tx.state.catalog.get_table(table)?.clone();
            let tid = table_id(&tx.state, table)?;
            if let Some(e) = where_clause {
                crate::validate::expression(
                    e,
                    &crate::validate::table_scope(&definition, &definition.name),
                    false,
                    b,
                )?
            }
            for old in before.scan(table)? {
                b.step(1)?;
                let (rid, old) = old?;
                let scope = scope(&definition, &old);
                if where_clause
                    .as_ref()
                    .map(|e| eval_expr_bound(e, &scope, None, b).and_then(|v| sql_truthy(&v)))
                    .transpose()?
                    .unwrap_or(true)
                {
                    remove_row(tx, tid, RowId(rid))?;
                    count += 1;
                }
            }
            QueryResult::Command {
                tag: "DELETE".into(),
                affected: count,
            }
        }
        _ => return schema_change(tx, before, s, b, options, spill),
    };
    cascade(tx, before, b, options, spill)?;
    Ok(result)
}

fn schema_change(
    tx: &mut Transaction,
    before: &Snapshot,
    s: &Statement,
    b: &Bindings<'_>,
    options: &Options,
    spill: Config,
) -> crate::Result<QueryResult> {
    let old = tx.state.catalog.clone();
    let result =
        crate::exec::execute_stmt_bound(&mut tx.state.catalog, s, b, options.query_limits)?;
    // Update only schema identities; data IDs are never kept in an in-memory vector.
    match s {
        Statement::CreateTable { name, .. } | Statement::CreateConstrainedTable { name, .. } => {
            let name = name.to_ascii_lowercase();
            if !tx.state.identities.contains_key(&name) {
                let tid = TableId(next(&mut tx.state.next_table)?);
                let mut ids = Vec::new();
                for _ in &tx.state.catalog.tables[&name].columns {
                    ids.push(ColumnId(next(&mut tx.state.next_column)?))
                }
                tx.state.identities.insert(
                    name,
                    Identity {
                        id: tid,
                        columns: ids,
                        rows: Vec::new(),
                    },
                );
            }
        }
        Statement::DropTable { name, .. } => {
            let name = name.to_ascii_lowercase();
            if let Some(ids) = tx.state.identities.remove(&name) {
                let (lo, hi) = row_bounds(ids.id);
                let iter = tx.rows.scan(Some(lo), Some(hi));
                for item in iter {
                    let (k, _) = item.map_err(sql_error)?;
                    tx.rows.remove(k).map_err(sql_error)?;
                }
            }
        }
        Statement::AlterTable { name, action } => {
            let name = name.to_ascii_lowercase();
            match action {
                AlterTableAction::RenameTo(new) => {
                    let ids = tx
                        .state
                        .identities
                        .remove(&name)
                        .ok_or_else(|| sql_error("missing identity"))?;
                    tx.state.identities.insert(new.to_ascii_lowercase(), ids);
                }
                AlterTableAction::RenameColumn { .. }
                | AlterTableAction::AddConstraint(_)
                | AlterTableAction::DropConstraint(_) => {}
                AlterTableAction::AddColumn(_) | AlterTableAction::AddConstrainedColumn { .. } => {
                    let cid = ColumnId(next(&mut tx.state.next_column)?);
                    tx.state
                        .identities
                        .get_mut(&name)
                        .unwrap()
                        .columns
                        .push(cid);
                    let definition = tx.state.catalog.get_table(&name)?.clone();
                    let value = definition
                        .columns
                        .last()
                        .unwrap()
                        .default
                        .clone()
                        .unwrap_or(Value::Null);
                    let tid = table_id(&tx.state, &name)?;
                    for row in before.scan(&name)? {
                        b.step(1)?;
                        let (rid, mut row) = row?;
                        row.push(value.clone());
                        tx.rows
                            .put(
                                row_key(tid, RowId(rid)),
                                encode_row(&row, options.pager_options.max_value_bytes)?,
                            )
                            .map_err(sql_error)?;
                    }
                }
                AlterTableAction::DropColumn(column) => {
                    let position = old
                        .get_table(&name)?
                        .column_index(column)
                        .ok_or_else(|| sql_error("no such column"))?;
                    tx.state
                        .identities
                        .get_mut(&name)
                        .unwrap()
                        .columns
                        .remove(position);
                    let tid = table_id(&tx.state, &name)?;
                    for row in before.scan(&name)? {
                        b.step(1)?;
                        let (rid, mut row) = row?;
                        row.remove(position);
                        tx.rows
                            .put(
                                row_key(tid, RowId(rid)),
                                encode_row(&row, options.pager_options.max_value_bytes)?,
                            )
                            .map_err(sql_error)?;
                    }
                }
            }
        }
        _ => {}
    }
    tx.state.schema_version = tx
        .state
        .schema_version
        .checked_add(1)
        .ok_or_else(|| sql_error("schema version exhausted"))?;
    rebuild_indexes(tx, options, spill, b)?;
    let after = view(tx, options, spill);
    validate(&after, b, spill, false).map_err(sql_error)?;
    Ok(result)
}

fn inner(mut c: &TableConstraint) -> &TableConstraint {
    while let TableConstraint::Named { constraint, .. } = c {
        c = constraint
    }
    c
}
fn key(row: &Row, positions: &[usize]) -> Row {
    positions.iter().map(|&i| row[i].clone()).collect()
}
fn parent_positions(cat: &Catalog, name: &str, columns: &[String]) -> crate::Result<Vec<usize>> {
    let table = cat.get_table(name)?;
    let columns = if columns.is_empty() {
        let c = table
            .columns
            .iter()
            .filter(|c| c.primary_key)
            .map(|c| c.name.clone())
            .collect::<Vec<_>>();
        if c.is_empty() {
            cat.constraints
                .get(&name.to_ascii_lowercase())
                .into_iter()
                .flatten()
                .find_map(|c| {
                    if let TableConstraint::PrimaryKey { columns } = inner(c) {
                        Some(columns.clone())
                    } else {
                        None
                    }
                })
                .ok_or_else(|| sql_error("referenced table has no PRIMARY KEY"))?
        } else {
            c
        }
    } else {
        columns.to_vec()
    };
    resolve_columns(&table.columns, &columns)
}
fn validate(source: &Snapshot, b: &Bindings<'_>, spill: Config, foreign: bool) -> Result<()> {
    b.step(0)?;
    crate::constraints::validate_catalog_bound(&source.state.catalog, b)?;
    for (name, table) in &source.state.catalog.tables {
        let mut unique = table
            .indexes
            .values()
            .filter(|i| i.unique)
            .map(|i| resolve_columns(&table.columns, &i.columns).map(|p| (p, false)))
            .collect::<crate::Result<Vec<_>>>()?;
        let constraints = source
            .state
            .catalog
            .constraints
            .get(name)
            .cloned()
            .unwrap_or_default();
        for c in &constraints {
            match inner(c) {
                TableConstraint::PrimaryKey { columns } => {
                    unique.push((resolve_columns(&table.columns, columns)?, true))
                }
                TableConstraint::Unique { columns } => {
                    unique.push((resolve_columns(&table.columns, columns)?, false))
                }
                _ => {}
            }
        }
        // One row buffer at a time. Unique keys spill and sort independently of table size.
        let mut builders = unique
            .iter()
            .map(|_| RelationBuilder::with_cancellation(spill, b.cancellation_token()))
            .collect::<crate::Result<Vec<_>>>()?;
        for item in source.scan(name)? {
            b.step(1)?;
            let (_, row) = item?;
            let mut local = table.clone();
            local.rows = vec![row.clone()];
            local.rebuild_indexes()?;
            for ((positions, primary), builder) in unique.iter().zip(builders.iter_mut()) {
                let k = key(&row, positions);
                if *primary && k.iter().any(Value::is_null) {
                    return Err(sql_error("PRIMARY KEY columns cannot be NULL").into());
                }
                if !k.iter().any(Value::is_null) {
                    builder.push(&k)?;
                }
            }
            let scope = scope(table, &row);
            for c in &constraints {
                match inner(c) {
                    TableConstraint::Check { expr } => {
                        let v = eval_expr_bound(expr, &scope, None, b)?;
                        if !v.is_null() && !sql_truthy(&v)? {
                            return Err(sql_error(format!(
                                "CHECK constraint failed on table '{name}'"
                            ))
                            .into());
                        }
                    }
                    TableConstraint::ForeignKey {
                        columns,
                        referenced_table,
                        referenced_columns,
                        ..
                    } if foreign => {
                        let child = key(&row, &resolve_columns(&table.columns, columns)?);
                        if child.iter().any(Value::is_null) {
                            continue;
                        }
                        let parent = parent_positions(
                            &source.state.catalog,
                            referenced_table,
                            referenced_columns,
                        )?;
                        let mut found = false;
                        for other in source.scan(referenced_table)? {
                            b.step(1)?;
                            if key(&other?.1, &parent) == child {
                                found = true;
                                break;
                            }
                        }
                        if !found {
                            return Err(sql_error(format!(
                                "foreign key constraint failed on '{name}'"
                            ))
                            .into());
                        }
                    }
                    _ => {}
                }
            }
        }
        for builder in builders {
            let rows = builder.finish()?.sort_by(|a, b| a.cmp(b))?;
            let mut previous: Option<Row> = None;
            for row in rows.iter()? {
                b.step(1)?;
                let row = row?;
                if previous.as_ref() == Some(&row) {
                    return Err(sql_error("duplicate value violates unique constraint").into());
                }
                previous = Some(row);
            }
        }
    }
    Ok(())
}

fn cascade(
    tx: &mut Transaction,
    before: &Snapshot,
    b: &Bindings<'_>,
    options: &Options,
    spill: Config,
) -> crate::Result<()> {
    // Original relationships and direct child assignments remain pinned in a
    // root; pending demands are keyed on disk, never an array of every row.
    let direct = view(tx, options, spill);
    if !definitions_have_foreign_keys(&before.state.catalog) {
        return Ok(());
    }
    let temporary = TemporaryStore::new()?;
    let demands = super::disk_store::DiskStore::create_new(&temporary.0, options.pager_options)
        .map_err(sql_error)?;
    let mut demand_tx = demands.begin().map_err(sql_error)?;
    let definitions = before.state.catalog.constraints.clone();
    let mut converged = false;
    for _round in 0..64 {
        let mut changed = false;
        let current = view(tx, options, spill);
        for (child_name, constraints) in &definitions {
            let child_table = before.state.catalog.get_table(child_name)?;
            let child_tid = table_id(&before.state, child_name)?;
            for (route, c) in constraints.iter().enumerate() {
                let TableConstraint::ForeignKey {
                    columns,
                    referenced_table,
                    referenced_columns,
                    on_delete,
                    on_update,
                } = inner(c)
                else {
                    continue;
                };
                let child_positions = resolve_columns(&child_table.columns, columns)?;
                // Empty forward references are allowed by schema validation.
                // No original parent rows can have changed when it is absent.
                if before.state.catalog.get_table(referenced_table).is_err() {
                    continue;
                }
                let parent_positions =
                    parent_positions(&before.state.catalog, referenced_table, referenced_columns)?;
                let parent_tid = table_id(&before.state, referenced_table)?;
                for parent in before.scan(referenced_table)? {
                    b.step(1)?;
                    let (parent_id, old_parent) = parent?;
                    let old_key = key(&old_parent, &parent_positions);
                    let new_parent = get_row(&current, parent_tid, RowId(parent_id))?;
                    let new_key = new_parent.as_ref().map(|r| key(r, &parent_positions));
                    if new_key.as_ref() == Some(&old_key) {
                        continue;
                    }
                    let action = if new_parent.is_none() {
                        on_delete
                    } else {
                        on_update
                    };
                    for child in before.scan(child_name)? {
                        b.step(1)?;
                        let (child_id, old_child) = child?;
                        let old_child_key = key(&old_child, &child_positions);
                        if old_child_key.iter().any(Value::is_null) || old_child_key != old_key {
                            continue;
                        }
                        let Some(direct_child) = get_row(&direct, child_tid, RowId(child_id))?
                        else {
                            continue;
                        };
                        if key(&direct_child, &child_positions) != old_child_key {
                            continue;
                        }
                        // Immediate RESTRICT observes this round's pinned view.
                        // Another action in the same round cannot erase it.
                        if *action == ForeignKeyAction::Restrict {
                            if get_row(&current, child_tid, RowId(child_id))?.is_some() {
                                return Err(sql_error(
                                    "foreign key RESTRICT prevents referenced change",
                                ));
                            }
                            continue;
                        }
                        let latest = view(tx, options, spill);
                        let Some(mut child) = get_row(&latest, child_tid, RowId(child_id))? else {
                            continue;
                        };
                        match action {
                            ForeignKeyAction::NoAction => {}
                            ForeignKeyAction::Restrict => {
                                return Err(sql_error(
                                    "foreign key RESTRICT prevents referenced change",
                                ))
                            }
                            ForeignKeyAction::Cascade if new_parent.is_none() => {
                                remove_row(tx, child_tid, RowId(child_id))?;
                                changed = true;
                            }
                            _ => {
                                let values = match action {
                                    ForeignKeyAction::Cascade => new_key.clone().unwrap(),
                                    ForeignKeyAction::SetNull => {
                                        vec![Value::Null; child_positions.len()]
                                    }
                                    ForeignKeyAction::SetDefault => child_positions
                                        .iter()
                                        .map(|&i| {
                                            child_table.columns[i]
                                                .default
                                                .clone()
                                                .unwrap_or(Value::Null)
                                        })
                                        .collect(),
                                    _ => unreachable!(),
                                };
                                for (&column, value) in child_positions.iter().zip(values) {
                                    let value =
                                        value.coerce_to(child_table.columns[column].data_type)?;
                                    // Namespace here belongs to a throwaway private store. Route is
                                    // stable across rounds; later targets replace earlier demands.
                                    let dkey = vec![
                                        number(child_tid.0),
                                        number(child_id),
                                        number(column as u64),
                                        number(route as u64),
                                    ];
                                    demand_tx
                                        .put(
                                            dkey,
                                            encode_row(
                                                &vec![value.clone()],
                                                options.pager_options.max_value_bytes,
                                            )?,
                                        )
                                        .map_err(sql_error)?;
                                    if child[column] != value {
                                        child[column] = value;
                                        changed = true;
                                    }
                                }
                                put_row(tx, child_tid, RowId(child_id), &child, options)?;
                            }
                        }
                    }
                }
            }
        }
        if changed {
            let after = view(tx, options, spill);
            changed = false;
            for name in definitions.keys() {
                let tid = table_id(&before.state, name)?;
                for old in before.scan(name)? {
                    let (rid, _) = old?;
                    b.step(1)?;
                    if get_row(&current, tid, RowId(rid))? != get_row(&after, tid, RowId(rid))? {
                        changed = true;
                        break;
                    }
                }
                if changed {
                    break;
                }
            }
        }
        if !changed {
            converged = true;
            break;
        }
    }

    let final_view = view(tx, options, spill);
    let mut previous: Option<(u64, u64, u64, Value)> = None;
    for item in demand_tx.scan(None, None) {
        b.step(1)?;
        let (k, v) = item.map_err(sql_error)?;
        let t = id(&k[0])?;
        let r = id(&k[1])?;
        let c = id(&k[2])?;
        if get_row(&final_view, TableId(t), RowId(r))?.is_none() {
            continue;
        }
        let value = decode_row(&v)?.remove(0);
        if let Some((pt, pr, pc, pv)) = &previous {
            if (*pt, *pr, *pc) == (t, r, c) && *pv != value {
                return Err(sql_error(
                    "conflicting foreign key actions target one column",
                ));
            }
        }
        previous = Some((t, r, c, value));
    }
    if !converged {
        return Err(sql_error("foreign key cascade exceeds depth limit"));
    }
    // Keep private dirty pages uncommitted; no WAL of transient demands needed.
    drop(demand_tx);
    drop(demands);
    Ok(())
}

fn temporary_path() -> crate::Result<std::path::PathBuf> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let parent = std::env::var_os("RUSQL_TEMP_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let path = parent.join(format!("rusql-disk-work-{}-{n}", std::process::id()));
    Ok(path)
}

fn definitions_have_foreign_keys(cat: &Catalog) -> bool {
    cat.constraints
        .values()
        .flatten()
        .any(|c| matches!(inner(c), TableConstraint::ForeignKey { .. }))
}
struct TemporaryStore(std::path::PathBuf);
impl TemporaryStore {
    fn new() -> crate::Result<Self> {
        Ok(Self(temporary_path()?))
    }
}
impl Drop for TemporaryStore {
    fn drop(&mut self) {
        for suffix in [
            "",
            ".lock",
            ".checkpoint",
            ".pages",
            ".pages.lock",
            ".pages.root",
        ] {
            let mut p = self.0.as_os_str().to_os_string();
            p.push(suffix);
            let _ = std::fs::remove_file(std::path::PathBuf::from(p));
        }
    }
}

fn index_definitions(cat: &Catalog, t: &Table) -> Vec<Vec<String>> {
    let mut indexes = t
        .indexes
        .values()
        .map(|i| i.columns.clone())
        .collect::<Vec<_>>();
    for c in cat
        .constraints
        .get(&t.name.to_ascii_lowercase())
        .into_iter()
        .flatten()
    {
        if let TableConstraint::PrimaryKey { columns } | TableConstraint::Unique { columns } =
            inner(c)
        {
            if !indexes.contains(columns) {
                indexes.push(columns.clone());
            }
        }
    }
    indexes
}
fn index_key(t: TableId, index: usize, r: RowId, key: &[Value]) -> Vec<Value> {
    vec![
        Value::Integer(INDEX),
        number(t.0),
        number(index as u64),
        number(key_hash(key)),
        number(r.0),
    ]
}
// Stable format hash, always followed by full Value equality on page rows.
// Hash collisions therefore add candidates and never decide SQL equality.
fn key_hash(values: &[Value]) -> u64 {
    fn feed(h: &mut u64, bytes: &[u8]) {
        for &b in bytes {
            *h ^= u64::from(b);
            *h = h.wrapping_mul(0x100000001b3);
        }
    }
    let mut h = 0xcbf29ce484222325;
    feed(&mut h, &(values.len() as u64).to_be_bytes());
    for v in values {
        match v {
            Value::Null => feed(&mut h, &[0]),
            Value::Boolean(v) => feed(&mut h, &[1, u8::from(*v)]),
            Value::Integer(v) => {
                feed(&mut h, &[2, 0]);
                feed(&mut h, &v.to_be_bytes());
            }
            Value::Real(v) => {
                if let Some(i) = v_as_integer(*v) {
                    feed(&mut h, &[2, 0]);
                    feed(&mut h, &i.to_be_bytes());
                } else {
                    feed(&mut h, &[2, 1]);
                    feed(
                        &mut h,
                        &(if v.is_nan() {
                            0x7ff8000000000000
                        } else {
                            v.to_bits()
                        })
                        .to_be_bytes(),
                    );
                }
            }
            Value::Text(v) => {
                feed(&mut h, &[3]);
                feed(&mut h, &(v.len() as u64).to_be_bytes());
                feed(&mut h, v.as_bytes());
            }
            Value::Blob(v) => {
                feed(&mut h, &[4]);
                feed(&mut h, &(v.len() as u64).to_be_bytes());
                feed(&mut h, v);
            }
        }
    }
    h
}
fn v_as_integer(v: f64) -> Option<i64> {
    Value::Real(v).as_i64()
}
fn rebuild_indexes(
    tx: &mut Transaction,
    options: &Options,
    spill: Config,
    b: &Bindings<'_>,
) -> crate::Result<()> {
    let cursor = tx.rows.scan(
        Some(vec![Value::Integer(INDEX)]),
        Some(vec![Value::Integer(INDEX + 1)]),
    );
    for entry in cursor {
        b.step(1)?;
        tx.rows
            .remove(entry.map_err(sql_error)?.0)
            .map_err(sql_error)?;
    }
    let snapshot = view(tx, options, spill);
    for (name, table) in &snapshot.state.catalog.tables {
        let t = table_id(&snapshot.state, name)?;
        let defs = index_definitions(&snapshot.state.catalog, table);
        for item in snapshot.scan(name)? {
            b.step(1)?;
            let (rid, row) = item?;
            for (index, columns) in defs.iter().enumerate() {
                let positions = resolve_columns(&table.columns, columns)?;
                tx.rows
                    .put(
                        index_key(t, index, RowId(rid), &key(&row, &positions)),
                        Vec::new(),
                    )
                    .map_err(sql_error)?;
            }
        }
    }
    Ok(())
}
