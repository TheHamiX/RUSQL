//! WAL-derived, rebuildable SQL row projection in immutable pager snapshots.
//!
//! The WAL/checkpoint and scalar catalog remain authoritative. A generation is
//! rebuilt into a new file, never over a file held by an old snapshot. Commits
//! update rows after the WAL sync, then publish a completion marker last. Only
//! completed views may be attached to a SQL snapshot. Projection errors after
//! WAL success must disable this auxiliary view, not change the commit outcome.
//!
//! Explicit SQL reads below decode page values into a separately bounded catalog
//! before using the normal SQL executor. They do not provide beyond-RAM SQL.

use super::write_batch::{State, TableSchema};
use super::{codec, Error, ErrorKind, Result, RowId, TableId, WriteBatch};
use crate::catalog::{Catalog, Table};
use crate::execution::ExecutionControl;
use crate::params::{self, Bindings};
use crate::storage::pager::{PagedMap, PagedSnapshot, PagerObserver, PagerOptions};
use crate::{CancellationToken, ExecutionLimits, Limits, QueryLimits, QueryResult, Row, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// Bounds for the explicit collecting SQL adapter. Materialization bounds cover
/// all live tables together, including row slots; query bounds apply afterwards.
/// A pager value buffer (bounded by PagerOptions) and one decoded row can exist
/// transiently in addition to this catalog budget. These are not an RSS quota.
#[derive(Clone, Copy, Debug)]
pub struct PagedReadLimits {
    pub max_sql_bytes: usize,
    pub max_materialized_rows: usize,
    pub max_materialized_bytes: usize,
    pub query_limits: QueryLimits,
    pub execution_limits: ExecutionLimits,
}
impl Default for PagedReadLimits {
    fn default() -> Self {
        Self {
            max_sql_bytes: Limits::default().max_sql_bytes,
            max_materialized_rows: 100_000,
            max_materialized_bytes: 64 * 1024 * 1024,
            query_limits: QueryLimits::default(),
            execution_limits: ExecutionLimits::default(),
        }
    }
}

#[derive(Clone)]
struct TableView {
    schema: Table,
    table_id: TableId,
    row_ids: Arc<[RowId]>,
}
#[derive(Clone)]
struct SchemaView {
    catalog: Catalog,
    tables: BTreeMap<String, TableView>,
}
impl SchemaView {
    fn from_state(state: &State) -> Result<Self> {
        let mut catalog = Catalog::default();
        let mut tables = BTreeMap::new();
        for TableSchema {
            table,
            identity,
            constraints,
        } in state.schemas()
        {
            let name = table.name.to_ascii_lowercase();
            let ids = state
                .identities
                .get(&name)
                .ok_or_else(|| corrupt("missing table identity"))?;
            if ids.rows.len() != state.catalog.tables[&name].rows.len() {
                return Err(corrupt("page projection row identity count mismatch"));
            }
            catalog.tables.insert(name.clone(), table.clone());
            if !constraints.is_empty() {
                catalog.constraints.insert(name.clone(), constraints);
            }
            tables.insert(
                name,
                TableView {
                    schema: table,
                    table_id: identity.id,
                    row_ids: ids.rows.clone().into(),
                },
            );
        }
        Ok(Self { catalog, tables })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Marker {
    database_id: [u8; 16],
    commit_seq: u64,
    schema_version: u64,
    durable_lsn: u64,
}
impl Marker {
    fn encode(self) -> Vec<u8> {
        let mut bytes = b"R2PROJ1\0".to_vec();
        bytes.extend_from_slice(&self.database_id);
        bytes.extend_from_slice(&self.commit_seq.to_le_bytes());
        bytes.extend_from_slice(&self.schema_version.to_le_bytes());
        bytes.extend_from_slice(&self.durable_lsn.to_le_bytes());
        bytes
    }
    fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != 48 || &bytes[..8] != b"R2PROJ1\0" {
            return Err(corrupt("invalid page projection completion marker"));
        }
        Ok(Self {
            database_id: bytes[8..24].try_into().expect("checked marker width"),
            commit_seq: u64::from_le_bytes(bytes[24..32].try_into().expect("checked marker width")),
            schema_version: u64::from_le_bytes(
                bytes[32..40].try_into().expect("checked marker width"),
            ),
            durable_lsn: u64::from_le_bytes(
                bytes[40..48].try_into().expect("checked marker width"),
            ),
        })
    }
}
fn marker_key() -> Vec<Value> {
    vec![Value::Blob(vec![0])]
}
fn row_key(table: TableId, row: RowId) -> Vec<Value> {
    let mut key = Vec::with_capacity(17);
    key.push(1);
    key.extend_from_slice(&table.0.to_be_bytes());
    key.extend_from_slice(&row.0.to_be_bytes());
    vec![Value::Blob(key)]
}
fn corrupt(message: &str) -> Error {
    Error::new(ErrorKind::Corruption, message)
}
fn resource(message: &str) -> Error {
    Error::new(ErrorKind::ResourceLimit, message)
}

struct Generation {
    path: PathBuf,
}
impl Drop for Generation {
    fn drop(&mut self) {
        // These are exclusively created auxiliary files, never WAL/checkpoints.
        // PagedSqlSnapshot declares its page handle before this lease so the
        // final owner lock closes before generation cleanup.
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_file(crate::storage::wal::sidecar(&self.path, ".root"));
        let _ = std::fs::remove_file(crate::storage::wal::sidecar(&self.path, ".lock"));
    }
}

/// A completed SQL view. Pager generation numbers count physical mutations;
/// this wrapper's commit_seq is the corresponding logical SQL commit number.
#[derive(Clone)]
pub struct PagedSqlSnapshot {
    pages: PagedSnapshot,
    schema: Arc<SchemaView>,
    marker: Marker,
    owner: Option<(Arc<State>, Arc<super::Pin>)>,
    generation: Arc<Generation>,
}
impl std::fmt::Debug for PagedSqlSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PagedSqlSnapshot")
            .field("commit_seq", &self.marker.commit_seq)
            .field("schema_version", &self.marker.schema_version)
            .field("durable_lsn", &self.marker.durable_lsn)
            .field("path", &self.generation.path)
            .finish()
    }
}
impl PagedSqlSnapshot {
    pub(super) fn with_owner(mut self, state: Arc<State>, pin: Arc<super::Pin>) -> Self {
        self.owner = Some((state, pin));
        self
    }
    pub fn commit_seq(&self) -> u64 {
        self.marker.commit_seq
    }
    pub fn schema_version(&self) -> u64 {
        self.marker.schema_version
    }
    pub fn durable_lsn(&self) -> u64 {
        self.marker.durable_lsn
    }
    /// Diagnostic path; callers must not modify a live projection generation.
    pub fn file_path(&self) -> &Path {
        &self.generation.path
    }
    fn table(&self, table: &str) -> Result<&TableView> {
        self.schema
            .tables
            .get(&table.to_ascii_lowercase())
            .ok_or_else(|| Error::new(ErrorKind::Sql, format!("no such table: {table}")))
    }
    fn verify_marker(&self) -> Result<()> {
        let bytes = self
            .pages
            .get(&marker_key())?
            .ok_or_else(|| corrupt("missing page projection marker"))?;
        if Marker::decode(&bytes)? != self.marker {
            return Err(corrupt("page projection is not the requested SQL snapshot"));
        }
        Ok(())
    }
    pub fn get_row(&self, table: &str, id: RowId) -> Result<Option<Row>> {
        let table = self.table(table)?;
        if !table.row_ids.contains(&id) {
            return Ok(None);
        }
        self.read_row(table.table_id, id, table.schema.columns.len())
            .map(Some)
    }
    fn read_row(&self, table: TableId, id: RowId, width: usize) -> Result<Row> {
        let bytes = self
            .pages
            .get(&row_key(table, id))?
            .ok_or_else(|| corrupt("missing committed page row"))?;
        let batch = codec::decode(&bytes)?;
        if batch.schema.is_some()
            || !batch.deletes.is_empty()
            || !batch.metadata.is_empty()
            || batch.puts.len() != 1
        {
            return Err(corrupt("invalid projected row record"));
        }
        let (stored_table, stored_id, row) =
            batch.puts.into_iter().next().expect("checked row count");
        if stored_table != table || stored_id != id || row.len() != width {
            return Err(corrupt("projected row identity or width mismatch"));
        }
        Ok(row)
    }
    /// Lazy point reads in the committed table's row order. Values are decoded
    /// from pages one row at a time; stable IDs never derive from SQL keys.
    pub fn scan_table(&self, table: &str) -> Result<PagedRows> {
        self.verify_marker()?;
        let table = self.table(table)?;
        Ok(PagedRows {
            snapshot: self.clone(),
            table_id: table.table_id,
            ids: table.row_ids.clone(),
            width: table.schema.columns.len(),
            index: 0,
            failed: false,
        })
    }
    fn materialize(&self, limits: PagedReadLimits, control: &ExecutionControl) -> Result<Catalog> {
        control.step(0)?;
        self.verify_marker()?;
        let rows = self.schema.tables.values().try_fold(0usize, |sum, table| {
            sum.checked_add(table.row_ids.len())
                .ok_or_else(|| resource("page SQL row count overflow"))
        })?;
        if rows > limits.max_materialized_rows {
            return Err(resource("page SQL materialized row limit exceeded"));
        }
        let mut catalog = self.schema.catalog.clone();
        let mut used = 0usize;
        for name in self.schema.tables.keys() {
            let table = catalog.tables.get_mut(name).expect("schema table exists");
            let mut scan = self.scan_table(name)?;
            for _ in &self.schema.tables[name].row_ids[..] {
                // Charge before reading/decoding the next page-backed row.
                control.step(1)?;
                let (_, row) = scan
                    .next()
                    .ok_or_else(|| corrupt("incomplete page row scan"))??;
                used = used
                    .checked_add(crate::query::batch::row_bytes(&row))
                    .ok_or_else(|| resource("page SQL materialized byte count overflow"))?;
                if used > limits.max_materialized_bytes {
                    return Err(resource("page SQL materialized byte limit exceeded"));
                }
                table.rows.push(row);
            }
            let index_rows = (table.rows.len() as u64)
                .checked_mul(table.indexes.len() as u64)
                .ok_or_else(|| resource("page SQL index work overflow"))?;
            control.step(index_rows)?;
            table.rebuild_indexes()?;
        }
        Ok(catalog)
    }
    /// Execute a read-only SQL batch using page values and the current complete
    /// SQL dialect. All live tables materialize within aggregate bounds first;
    /// unrelated large tables can therefore make this explicit adapter fail.
    pub fn execute_sql(&self, sql: &str, limits: PagedReadLimits) -> Result<Vec<QueryResult>> {
        self.execute_sql_with_cancellation(sql, limits, CancellationToken::new())
    }
    /// One modeled work balance covers row materialization, index rebuilding
    /// and this read batch. Cancellation is cooperative between those steps.
    pub fn execute_sql_with_cancellation(
        &self,
        sql: &str,
        limits: PagedReadLimits,
        cancellation: CancellationToken,
    ) -> Result<Vec<QueryResult>> {
        let control = ExecutionControl::new(limits.execution_limits, cancellation);
        control.step(0)?;
        if sql.len() > limits.max_sql_bytes {
            return Err(resource("page SQL input byte limit exceeded"));
        }
        let statements = crate::parser::parse_statements(sql)?;
        for statement in &statements {
            if !crate::query::is_read(statement) {
                return Err(Error::new(
                    ErrorKind::Sql,
                    "page SQL accepts only read queries",
                ));
            }
            params::preflight(statement, &Bindings::empty())?;
        }
        if statements.is_empty() {
            return Ok(Vec::new());
        }
        let catalog = self.materialize(limits, &control)?;
        statements
            .iter()
            .map(|statement| {
                let empty = Bindings::empty();
                let bindings = Bindings::Controlled {
                    bindings: &empty,
                    control: &control,
                };
                bindings.step(0)?;
                Ok(crate::query::execute(
                    &catalog,
                    statement,
                    &bindings,
                    limits.query_limits,
                )?)
            })
            .collect()
    }
}

pub struct PagedRows {
    snapshot: PagedSqlSnapshot,
    table_id: TableId,
    ids: Arc<[RowId]>,
    width: usize,
    index: usize,
    failed: bool,
}
impl Iterator for PagedRows {
    type Item = Result<(RowId, Row)>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        let id = *self.ids.get(self.index)?;
        self.index += 1;
        let result = self
            .snapshot
            .read_row(self.table_id, id, self.width)
            .map(|row| (id, row));
        if result.is_err() {
            self.failed = true;
        }
        Some(result)
    }
}
impl std::iter::FusedIterator for PagedRows {}

/// Owned only by the commit coordinator. Keep the raw map private: its
/// intermediate physical roots need not correspond to complete SQL commits.
pub(crate) struct Projection {
    map: PagedMap,
    completed: PagedSqlSnapshot,
    options: PagerOptions,
}
impl Projection {
    pub(crate) fn rebuild(
        wal_path: &Path,
        database_id: [u8; 16],
        state: &State,
        durable_lsn: u64,
        options: PagerOptions,
    ) -> Result<Self> {
        if options.max_value_bytes < 48 {
            return Err(resource(
                "pager value budget cannot hold projection metadata",
            ));
        }
        // Each open/rebuild uses a unique file. A surviving reader may retain
        // the preceding map's owner lock even after all SQL connections close.
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let mut suffix = wal_path.as_os_str().to_os_string();
        suffix.push(format!(
            ".rows-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|_| Error::new(ErrorKind::NotCommitted, "system clock predates epoch"))?
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let path = PathBuf::from(suffix);
        let mut map = PagedMap::create_new(&path, options)?;
        let generation = Arc::new(Generation { path });
        let schema = Arc::new(SchemaView::from_state(state)?);
        for (name, ids) in &state.identities {
            for (id, row) in ids
                .rows
                .iter()
                .copied()
                .zip(&state.catalog.tables[name].rows)
            {
                let bytes = encode_row(ids.id, id, row, options.max_value_bytes)?;
                map.put(row_key(ids.id, id), bytes, durable_lsn, durable_lsn)?;
            }
        }
        let marker = Marker {
            database_id,
            commit_seq: state.commit_seq,
            schema_version: state.schema_version,
            durable_lsn,
        };
        map.put(marker_key(), marker.encode(), durable_lsn, durable_lsn)?;
        let completed = PagedSqlSnapshot {
            pages: map.snapshot(),
            schema,
            marker,
            owner: None,
            generation,
        };
        completed.verify_marker()?;
        Ok(Self {
            map,
            completed,
            options,
        })
    }
    pub(crate) fn snapshot(&self) -> PagedSqlSnapshot {
        self.completed.clone()
    }
    pub(crate) fn set_observer(&mut self, observer: Option<PagerObserver>) -> Result<()> {
        self.map.set_observer(observer)?;
        Ok(())
    }
    /// Caller must already have a successful DurableLog receipt for `after`.
    /// An error here invalidates the projection, never the authoritative commit.
    pub(crate) fn apply(
        &mut self,
        before: &State,
        after: &State,
        batch: &WriteBatch,
        durable_lsn: u64,
    ) -> Result<PagedSqlSnapshot> {
        if before.commit_seq != self.completed.commit_seq()
            || before.commit_seq.checked_add(1) != Some(after.commit_seq)
            || durable_lsn < self.completed.durable_lsn()
        {
            return Err(corrupt("noncontiguous page projection update"));
        }
        let schema = Arc::new(SchemaView::from_state(after)?);
        // Pre-encode every changed row before mutating even the private map.
        let puts = batch
            .puts
            .iter()
            .map(|(table, id, row)| {
                Ok((
                    *table,
                    *id,
                    encode_row(*table, *id, row, self.options.max_value_bytes)?,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        // Dropped tables disappear through the complete schema record; logical
        // WAL batches deliberately do not enumerate all their old row deletes.
        for ids in before.identities.values() {
            if !after.identities.values().any(|new| new.id == ids.id) {
                for id in &ids.rows {
                    self.map
                        .remove(row_key(ids.id, *id), durable_lsn, durable_lsn)?;
                }
            }
        }
        for (table, id) in &batch.deletes {
            self.map
                .remove(row_key(*table, *id), durable_lsn, durable_lsn)?;
        }
        for (table, id, bytes) in puts {
            self.map
                .put(row_key(table, id), bytes, durable_lsn, durable_lsn)?;
        }
        let marker = Marker {
            database_id: self.completed.marker.database_id,
            commit_seq: after.commit_seq,
            schema_version: after.schema_version,
            durable_lsn,
        };
        // This marker belongs to the same immutable root as every row update.
        // No SQL snapshot can observe any earlier physical root in this loop.
        self.map
            .put(marker_key(), marker.encode(), durable_lsn, durable_lsn)?;
        let completed = PagedSqlSnapshot {
            pages: self.map.snapshot(),
            schema,
            marker,
            owner: None,
            generation: self.completed.generation.clone(),
        };
        completed.verify_marker()?;
        self.completed = completed.clone();
        Ok(completed)
    }
}

fn encode_row(table: TableId, id: RowId, row: &Row, max: usize) -> Result<Vec<u8>> {
    // Reuse the exact typed binary WAL codec, including REAL bits, instead of
    // formatting values as SQL or defining a second incompatible row codec.
    let batch = WriteBatch {
        puts: vec![(table, id, row.clone())],
        ..WriteBatch::default()
    };
    codec::encode(&batch, max)
}
