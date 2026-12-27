//! Disk-authoritative SQL. Only schema and fixed working buffers reside in RAM.
use super::{
    codec,
    disk_query::{self, DiskRead},
    disk_store::{DiskSnapshot, DiskStore, DiskTxn, PageBatch},
    resources::{self, ConnectionResources, ResourceLimits, ResourceStats},
    spill::{
        buffered::{Relation, RelationBuilder},
        Config,
    },
    write_batch::{Identity, State},
    ColumnId, CommitReceipt, Error, ErrorKind, Options, Result, RowId, SnapshotMetrics, TableId,
    WriteBatch,
};
use crate::{
    ast::*,
    catalog::{resolve_columns, Catalog, Table},
    eval::{eval_expr_bound, sql_truthy},
    execution::{ExecutionControl, SyncMode},
    params::Bindings,
    QueryResult, Row, Value,
};
use std::{
    path::Path,
    rc::Rc,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex, OnceLock,
    },
};

#[path = "disk_insert.rs"]
mod insert;
use insert::{insert_positions, insert_values};
#[path = "disk_dump_import.rs"]
pub mod dump_import;
#[path = "disk_integrity.rs"]
mod integrity;
#[path = "disk_interchange.rs"]
pub mod interchange;
#[path = "disk_migration.rs"]
pub mod migration;
#[path = "disk_point.rs"]
mod point;
#[path = "disk_sqlite.rs"]
pub mod sqlite;
#[path = "disk_validate.rs"]
mod validation;
#[path = "disk_verify.rs"]
mod verify;
#[path = "disk_versions.rs"]
mod versions;
use versions::Versioning;
#[path = "disk_writers.rs"]
mod writers;

const META: i64 = 0;
const DATA: i64 = 1;
const INDEX: i64 = 2;
/// Page-store marker for the collated expression/partial index key layout.
/// Layout 4 uses SQLite JSONB in expressions. Earlier ordered layouts are
/// scanned until the next write rebuilds their keys. Unmarked databases
/// retain the legacy hash lookup path.
const INDEX_LAYOUT: &[u8] = b"4";
fn layout_marker() -> Vec<Value> {
    // Separate keyspace above META/DATA/INDEX keys.
    vec![Value::Integer(3)]
}
/// Pre-filled version-marker cell for snapshots whose writer already knows
/// whether the root uses `MVC1` records, avoiding a marker lookup per snapshot.
pub(super) fn versioned_cell(versioned: bool) -> Arc<OnceLock<bool>> {
    let cell = OnceLock::new();
    let _ = cell.set(versioned);
    Arc::new(cell)
}
/// Pre-filled index-layout cell for a private transaction root whose layout
/// is already known, avoiding a layout-marker lookup per statement view.
fn layout_cell(layout: IndexLayout) -> Arc<OnceLock<IndexLayout>> {
    let cell = OnceLock::new();
    let _ = cell.set(layout);
    Arc::new(cell)
}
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
    let mut bytes = Vec::with_capacity(32);
    bytes.extend_from_slice(b"R2R1");
    crate::storage::packed::values(&mut bytes, row, max).map_err(sql_error)?;
    Ok(bytes)
}
fn decode_row(b: &[u8]) -> crate::Result<Row> {
    let mut row = Vec::new();
    decode_row_into(b, &mut row)?;
    Ok(row)
}
/// Decode into a reusable row buffer. Existing capacity is retained across
/// repeated scans (ANALYZE, verification and cursors that decode in place).
fn decode_row_into(b: &[u8], row: &mut Row) -> crate::Result<()> {
    row.clear();
    if let Some(payload) = b.strip_prefix(b"R2R1") {
        let mut reader = crate::storage::packed::Reader(payload);
        reader.values_into(row).map_err(sql_error)?;
        if !reader.0.is_empty() {
            return Err(sql_error("trailing disk row bytes"));
        }
        return Ok(());
    }
    // Old disk rows were encoded as one-entry logical redo batches.
    let mut x = codec::decode(b).map_err(sql_error)?;
    if x.puts.len() != 1 {
        return Err(sql_error("invalid disk row"));
    }
    *row = x.puts.remove(0).2;
    Ok(())
}
/// SQLite-style rowid of the row just inserted. Tables with a single INTEGER
/// primary key expose that key; other tables fall back to the internal row
/// identifier.
fn inserted_rowid(tx: &Transaction, table: &str, internal: u64) -> i64 {
    let table = Catalog::bare_table_name(table);
    let Some(identity) = tx.state.identities.get(&table) else {
        return internal as i64;
    };
    let Some(definition) = tx.state.catalog.get_table(&table).ok() else {
        return internal as i64;
    };
    let Some(index) = definition.integer_primary_key() else {
        return internal as i64;
    };
    tx.rows
        .get(&row_key(identity.id, RowId(internal)))
        .ok()
        .flatten()
        .and_then(|bytes| {
            versions::decode_row_value(Some(&bytes), tx.versioned, tx.rows.sequence()).ok()
        })
        .flatten()
        .and_then(|row| match row.get(index) {
            Some(Value::Integer(id)) => Some(*id),
            _ => None,
        })
        .unwrap_or(internal as i64)
}
fn next(n: &mut u64) -> crate::Result<u64> {
    *n = n
        .checked_add(1)
        .ok_or_else(|| sql_error("identity space exhausted"))?;
    Ok(*n)
}

#[derive(Clone)]
pub struct Snapshot {
    layout: Arc<OnceLock<IndexLayout>>,
    versioned: Arc<OnceLock<bool>>,
    state: Arc<State>,
    pages: DiskSnapshot,
    /// True for a short-lived statement snapshot owned by `Database::execute`;
    /// engine-state PRAGMAs report pins held by other reads only.
    transient: bool,
    options: Options,
    spill: Config,
    pragmas: crate::execution::PragmaSettings,
    active_writers: Arc<AtomicUsize>,
    resources: Arc<ConnectionResources>,
}
impl Snapshot {
    fn versioned(&self) -> crate::Result<bool> {
        if let Some(versioned) = self.versioned.get() {
            return Ok(*versioned);
        }
        let versioned = match self
            .pages
            .get(&versions::mvcc_marker_key())
            .map_err(sql_error)?
            .as_deref()
        {
            None => false,
            Some(versions::MVCC_MARKER) => true,
            Some(_) => return Err(sql_error("unknown disk MVCC marker")),
        };
        let _ = self.versioned.set(versioned);
        Ok(versioned)
    }
    /// Oldest commit sequence still pinned by any live snapshot handle.
    pub fn oldest_pinned_commit_seq(&self) -> Option<u64> {
        self.pages.oldest_pinned_commit_seq()
    }
    /// Live decode-cache, sort, spill and temporary-directory accounting for
    /// this snapshot's connection.
    pub fn resource_stats(&self) -> ResourceStats {
        self.resources.stats_with_pager(self.pages.pager_stats())
    }
    /// Update the budgets enforced for subsequent reads on this snapshot.
    pub fn set_resource_limits(&self, limits: ResourceLimits) {
        self.resources.set_limits(limits);
        self.pages.set_pager_limits(limits.pager_limits());
    }
    pub(crate) fn set_deadline(&mut self, deadline: std::time::Instant) {
        self.options.cancellation.set_deadline(deadline);
    }
    /// Reduce a private read snapshot before binding any agent statement.
    /// Scans and point probes must agree about which table identities exist.
    pub(crate) fn restrict_tables(&mut self, names: &[String]) -> Result<()> {
        if names.is_empty() {
            return Ok(());
        }
        let allow = names
            .iter()
            .map(|n| n.to_ascii_lowercase())
            .collect::<std::collections::BTreeSet<_>>();
        for name in &allow {
            if !self.state.catalog.tables.contains_key(name) {
                return Err(Error::new(
                    ErrorKind::Sql,
                    format!("unknown base table: {name}"),
                ));
            }
        }
        // Resolve the physical layout using the complete schema before filtering.
        self.index_layout()?;
        let state = Arc::make_mut(&mut self.state);
        state.identities.retain(|name, _| allow.contains(name));
        let catalog = &mut state.catalog;
        catalog.tables.retain(|name, _| allow.contains(name));
        catalog.stats.retain(|name, _| allow.contains(name));
        catalog.autoincrement.retain(|name, _| allow.contains(name));
        catalog.constraints.retain(|name, constraints| {
            constraints.retain(|c| match crate::constraints::inner(c) {
                TableConstraint::ForeignKey {
                    referenced_table, ..
                } => allow.contains(&Catalog::bare_table_name(referenced_table)),
                _ => true,
            });
            allow.contains(name)
        });
        catalog.views.clear();
        catalog.triggers.clear();
        catalog.temp = Default::default();
        catalog.attached.clear();
        catalog.attached_files.clear();
        Ok(())
    }
    fn index_layout(&self) -> crate::Result<IndexLayout> {
        if let Some(layout) = self.layout.get() {
            return Ok(*layout);
        }
        let layout = match self
            .pages
            .get(&layout_marker())
            .map_err(sql_error)?
            .as_deref()
        {
            Some(INDEX_LAYOUT) => IndexLayout::Current,
            Some(b"3") if !json_dependent_schema(&self.state.catalog) => IndexLayout::Current,
            None => IndexLayout::Hash,
            Some(b"2" | b"3") => IndexLayout::Other,
            Some(_) => return Err(sql_error("unknown disk index layout marker")),
        };
        // Concurrent readers may observe the same immutable marker. Errors
        // are never memoized and a private root gets its own empty cell.
        let _ = self.layout.set(layout);
        Ok(layout)
    }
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
        let key = Catalog::bare_table_name(name);
        self.state
            .identities
            .get(&key)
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
            .get(&Catalog::bare_table_name(table))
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
        if let Some(rows) = self.row_sizes(name)? {
            return Ok(rows
                .map(|entry| entry.map(|(id, _)| RowId(id)))
                .collect::<crate::Result<_>>()?);
        }
        Ok(self
            .scan(name)?
            .map(|r| r.map(|(id, _)| RowId(id)))
            .collect::<crate::Result<_>>()?)
    }
    pub fn scan_table(&self, name: &str) -> Result<disk_query::RowScan<'_>> {
        Ok(self.scan(name)?)
    }
    pub fn execute_sql(&self, sql: &str) -> Result<Vec<QueryResult>> {
        let _resources = resources::enter(&self.resources);
        super::check_sql(sql, &self.options)?;
        let statements = crate::parser::parse_statements(sql)?;
        let control = ExecutionControl::new(
            self.options.execution_limits,
            self.options.cancellation.clone(),
        );
        control.set_pragmas(self.pragmas);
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
    /// Analyze one read query: structured plan with estimates, actual rows and
    /// planner costs, per-statement counters and index suggestions.
    pub fn analyze_query(
        &self,
        sql: &str,
        params: &[Value],
    ) -> Result<crate::analysis::QueryAnalysis> {
        let prepared = self.prepare(sql)?;
        self.analyze_prepared(&prepared, params)
    }
    /// Analyze one read query with named parameters.
    pub fn analyze_query_named(
        &self,
        sql: &str,
        params: &[(&str, Value)],
    ) -> Result<crate::analysis::QueryAnalysis> {
        let prepared = self.prepare(sql)?;
        let bindings = Bindings::named(&prepared.inner.parameters, params)?;
        crate::analysis::analyze_bound(self, &prepared.inner.statement, &bindings)
            .map_err(Error::from)
    }
    /// Analyze a previously prepared read statement with positional values.
    pub fn analyze_prepared(
        &self,
        prepared: &crate::PreparedStatement,
        values: &[Value],
    ) -> Result<crate::analysis::QueryAnalysis> {
        super::check_sql(&prepared.inner.sql, &self.options)?;
        let bindings = Bindings::positional(&prepared.inner.parameters, values)?;
        crate::analysis::analyze_bound(self, &prepared.inner.statement, &bindings)
            .map_err(Error::from)
    }
    pub(crate) fn execute_counted(
        &self,
        statement: &Statement,
        values: &Bindings<'_>,
    ) -> Result<(QueryResult, u64)> {
        let _resources = resources::enter(&self.resources);
        if !crate::query::is_read(statement) {
            return Err(Error::new(ErrorKind::Sql, "snapshot accepts only reads"));
        }
        let control = ExecutionControl::new(
            self.options.execution_limits,
            self.options.cancellation.clone(),
        );
        control.set_pragmas(self.pragmas);
        control.step(0)?;
        let bindings = Bindings::Controlled {
            bindings: values,
            control: &control,
        };
        crate::params::preflight(statement, &bindings)?;
        let result = disk_query::execute(
            self,
            statement,
            &bindings,
            self.options.query_limits,
            self.spill,
        )?;
        Ok((result, control.used_steps()))
    }
    pub(crate) fn spill_total_bytes(&self) -> u64 {
        self.resources.spill_total_bytes()
    }
    fn execute_bound(&self, statement: &Statement, values: &Bindings<'_>) -> Result<QueryResult> {
        let _resources = resources::enter(&self.resources);
        if !crate::query::is_read(statement) {
            return Err(Error::new(ErrorKind::Sql, "snapshot accepts only reads"));
        }
        let control = ExecutionControl::new(
            self.options.execution_limits,
            self.options.cancellation.clone(),
        );
        control.set_pragmas(self.pragmas);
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
        self.query_bound(&prepared.inner.statement, &bindings, None)
    }
    pub fn query_prepared_named(
        &self,
        prepared: &crate::PreparedStatement,
        values: &[(&str, Value)],
    ) -> Result<Cursor> {
        super::check_sql(&prepared.inner.sql, &self.options)?;
        let bindings = Bindings::named(&prepared.inner.parameters, values)?;
        self.query_bound(&prepared.inner.statement, &bindings, None)
    }
    pub(crate) fn query_bound(
        &self,
        statement: &Statement,
        values: &Bindings<'_>,
        prefix: Option<usize>,
    ) -> Result<Cursor> {
        let _resources = resources::enter(&self.resources);
        if !crate::query::is_read(statement) {
            return Err(Error::new(ErrorKind::Sql, "cursor requires one read"));
        }
        let control = ExecutionControl::new(
            self.options.execution_limits,
            self.options.cancellation.clone(),
        );
        control.set_pragmas(self.pragmas);
        control.step(0)?;
        let bindings = Bindings::Controlled {
            bindings: values,
            control: &control,
        };
        crate::params::preflight(statement, &bindings)?;
        let output = match self.point_select(statement, &bindings)? {
            Some(output) => output,
            None => disk_query::relation_prefix(
                self,
                statement,
                &bindings,
                self.options.query_limits,
                self.spill,
                prefix,
            )?,
        };
        Ok(Cursor {
            columns: output.columns,
            rows: output.rows.iter()?,
            cancellation: self.options.cancellation.clone(),
            done: false,
        })
    }
    fn temp_table(&self, name: &str) -> Option<&Table> {
        let key = name.to_ascii_lowercase();
        if let Some((schema, table)) = key.split_once('.') {
            if schema == "temp" {
                return self.state.catalog.temp.tables.get(table);
            }
            return None;
        }
        self.state.catalog.temp.tables.get(&key)
    }
    fn main_name(name: &str) -> String {
        let key = name.to_ascii_lowercase();
        if let Some(table) = key.strip_prefix("main.") {
            table.to_string()
        } else {
            key
        }
    }
    fn scan_main(&self, name: &str) -> crate::Result<disk_query::RowScan<'_>> {
        let key = Self::main_name(name);
        let tid = self
            .state
            .identities
            .get(&key)
            .ok_or_else(|| sql_error(format!("no such table: {name}")))?
            .id;
        let (lo, hi) = row_bounds(tid);
        let versioned = self.versioned()?;
        let sequence = self.pages.commit_seq();
        let mut cursor = self.pages.scan(Some(lo), Some(hi));
        let rows = std::iter::from_fn(move || loop {
            let item = cursor.next()?;
            let (k, v) = match item {
                Ok(pair) => pair,
                Err(e) => return Some(Err(sql_error(e))),
            };
            if k.len() != 3 {
                return Some(Err(sql_error("invalid disk row key")));
            }
            let rid = match id(&k[2]) {
                Ok(rid) => rid,
                Err(e) => return Some(Err(e)),
            };
            let payload = if versioned {
                match versions::visible_payload(&v, sequence) {
                    Ok(Some(payload)) => payload,
                    Ok(None) => continue,
                    Err(e) => return Some(Err(e)),
                }
            } else {
                v.as_slice()
            };
            match decode_row(payload) {
                Ok(row) => return Some(Ok((rid, row))),
                Err(e) => return Some(Err(e)),
            }
        });
        Ok(Box::new(rows))
    }
}
pub(crate) fn attached_catalog_from_paged(
    path: &std::path::Path,
) -> crate::Result<crate::catalog::Catalog> {
    let db = Database::open(path).map_err(|e| crate::Error::new(format!("{e:?}")))?;
    let snap = db
        .snapshot()
        .map_err(|e| crate::Error::new(format!("{e:?}")))?;
    let mut catalog = snap.state.catalog.clone();
    catalog.attached.clear();
    catalog.attached_files.clear();
    let names: Vec<String> = catalog.tables.values().map(|t| t.name.clone()).collect();
    let mut loaded = Vec::new();
    for name in &names {
        let mut rows = Vec::new();
        for row in snap.scan(name)? {
            rows.push(row?.1);
        }
        loaded.push((name.clone(), rows));
    }
    for (name, rows) in loaded {
        if let Some(table) = catalog.tables.get_mut(&name.to_ascii_lowercase()) {
            table.rows = rows;
            table.rebuild_indexes()?;
        }
    }
    Ok(catalog)
}

impl Snapshot {
    /// Rebuild requested rows from simple BINARY index entries without
    /// fetching table rows. Uncovered columns are NULL and must not be read
    /// by the caller; returns `None` when the layout cannot cover safely.
    #[allow(clippy::too_many_arguments)]
    fn covering_rows<'a>(
        &'a self,
        name: &str,
        columns: &[String],
        required: &[String],
        wanted: &[Value],
        range_column: Option<&str>,
        lower: Option<&(Value, bool)>,
        upper: Option<&(Value, bool)>,
    ) -> crate::Result<Option<disk_query::RowScan<'a>>> {
        if self.temp_table(name).is_some()
            || (name.contains('.') && Catalog::main_qualified(name).is_none())
            || columns.len() != wanted.len()
        {
            return Ok(None);
        }
        if self.index_layout()? != IndexLayout::Current {
            return Ok(None);
        }
        let lookup = Self::main_name(name);
        let table = self.state.catalog.get_table(name)?;
        let definitions = super::plan::index_definitions(&self.state.catalog, table);
        let selected = definitions
            .iter()
            .enumerate()
            .find_map(|(index_number, candidate)| {
                if candidate.where_clause.is_some()
                    || candidate.columns.len() != candidate.keys.len()
                    || !required.iter().all(|column| {
                        candidate
                            .columns
                            .iter()
                            .any(|covered| covered.eq_ignore_ascii_case(column))
                    })
                {
                    return None;
                }
                let prefix_matches = match range_column {
                    None => {
                        candidate.columns.len() >= columns.len()
                            && candidate.columns[..columns.len()]
                                .iter()
                                .zip(columns)
                                .all(|(a, b)| a.eq_ignore_ascii_case(b))
                    }
                    Some(range) => {
                        candidate.columns.len() > columns.len()
                            && candidate.columns[..columns.len()]
                                .iter()
                                .zip(columns)
                                .all(|(a, b)| a.eq_ignore_ascii_case(b))
                            && candidate.columns[columns.len()].eq_ignore_ascii_case(range)
                    }
                };
                if !prefix_matches {
                    return None;
                }
                let mut positions = Vec::with_capacity(candidate.keys.len());
                for key in &candidate.keys {
                    if !key.collation.is_binary() {
                        return None;
                    }
                    let Expr::Column { table: None, name } = &key.expr else {
                        return None;
                    };
                    let position = table.column_index(name)?;
                    if !table.columns[position]
                        .collation
                        .unwrap_or_default()
                        .is_binary()
                    {
                        return None;
                    }
                    positions.push(position);
                }
                Some((index_number, candidate, positions))
            });
        let Some((index_number, candidate, positions)) = selected else {
            return Ok(None);
        };
        let tid = table_id(&self.state, &lookup)?;
        let short = wanted
            .iter()
            .all(|value| value.encoded_len() <= super::plan::INLINE_KEY_BYTES)
            && lower.is_none_or(|(value, _)| value.encoded_len() <= super::plan::INLINE_KEY_BYTES)
            && upper.is_none_or(|(value, _)| value.encoded_len() <= super::plan::INLINE_KEY_BYTES);
        if !short
            || self
                .pages
                .get(&index_flag_key(tid, index_number))
                .map_err(sql_error)?
                .is_some()
        {
            return Ok(None);
        }
        let expected_len = 3 + candidate.keys.len() + 1;
        let base = index_prefix(tid, index_number, wanted);
        let width = table.columns.len();
        let cursor = self.ordered_entries(base, expected_len, lower, upper)?;
        Ok(Some(Box::new(cursor.map(move |item| {
            let k = item?;
            let rid = id(k.last().expect("index key has a row id"))?;
            let mut row = vec![Value::Null; width];
            for (component, position) in positions.iter().enumerate() {
                row[*position] = k[3 + component].clone();
            }
            Ok((rid, row))
        }))))
    }

    /// Resolve an index-only scan request to its key width and prefix. Returns
    /// `None` when the layout, digest flags or bounds cannot provide exact key
    /// values without touching table rows.
    fn index_only_target(
        &self,
        name: &str,
        scan: &disk_query::IndexScan,
    ) -> crate::Result<Option<(usize, Vec<Value>)>> {
        if self.temp_table(name).is_some()
            || (name.contains('.') && Catalog::main_qualified(name).is_none())
            || self.index_layout()? != IndexLayout::Current
        {
            return Ok(None);
        }
        let table = self.state.catalog.get_table(name)?;
        let definitions = super::plan::index_definitions(&self.state.catalog, table);
        let Some(index) = definitions.get(scan.position) else {
            return Ok(None);
        };
        if super::plan::index_plain_columns(index, table).is_none() {
            return Ok(None);
        }
        let key_count = index.keys.len();
        let short = scan
            .prefix
            .iter()
            .all(|value| value.encoded_len() <= super::plan::INLINE_KEY_BYTES)
            && scan
                .lower
                .as_ref()
                .is_none_or(|(value, _)| value.encoded_len() <= super::plan::INLINE_KEY_BYTES)
            && scan
                .upper
                .as_ref()
                .is_none_or(|(value, _)| value.encoded_len() <= super::plan::INLINE_KEY_BYTES);
        if scan.prefix.len() > key_count || !short {
            return Ok(None);
        }
        let has_bounds = scan.lower.is_some() || scan.upper.is_some();
        match scan.range_offset {
            Some(offset) => {
                if offset != scan.prefix.len() || offset >= key_count {
                    return Ok(None);
                }
            }
            None if has_bounds => return Ok(None),
            None => {}
        }
        let tid = table_id(&self.state, &Self::main_name(name))?;
        if self
            .pages
            .get(&index_flag_key(tid, scan.position))
            .map_err(sql_error)?
            .is_some()
        {
            return Ok(None);
        }
        let base = index_prefix(tid, scan.position, &scan.prefix);
        Ok(Some((key_count, base)))
    }

    /// Stop the underlying pager at the first nonmatching key. Filtering the
    /// rest of the tree would turn a single equality probe into a suffix scan.
    fn ordered_entries(
        &self,
        prefix: Vec<Value>,
        width: usize,
        lower: Option<&(Value, bool)>,
        upper: Option<&(Value, bool)>,
    ) -> crate::Result<impl Iterator<Item = crate::Result<Vec<Value>>> + use<>> {
        let mut start = prefix.clone();
        if let Some((value, _)) = lower {
            start.push(value.clone());
        }
        let (lower, upper) = (lower.cloned(), upper.cloned());
        let versioned = self.versioned()?;
        let sequence = self.pages.commit_seq();
        let mut cursor = self.pages.scan(Some(start), None);
        Ok(std::iter::from_fn(move || loop {
            let item = cursor.next()?;
            let (k, v) = match item {
                Ok(pair) => pair,
                Err(e) => return Some(Err(sql_error(e))),
            };
            if !k.starts_with(&prefix) {
                return None;
            }
            if k.len() != width || k.len() <= prefix.len() {
                return Some(Err(sql_error("invalid disk index key")));
            }
            if versioned {
                match versions::visible_payload(&v, sequence) {
                    Ok(Some(_)) => {}
                    Ok(None) => continue,
                    Err(e) => return Some(Err(e)),
                }
            }
            let value = &k[prefix.len()];
            if lower
                .as_ref()
                .is_some_and(|(v, inclusive)| value < v || (!inclusive && value == v))
            {
                continue;
            }
            if upper
                .as_ref()
                .is_some_and(|(v, inclusive)| value > v || (!inclusive && value == v))
            {
                return None;
            }
            return Some(Ok(k));
        })
        .fuse())
    }

    fn fetch_entries<'a>(
        &'a self,
        tid: TableId,
        entries: impl Iterator<Item = crate::Result<Vec<Value>>> + 'a,
    ) -> disk_query::RowScan<'a> {
        Box::new(entries.map(move |entry| {
            let k = entry?;
            let rid = id(k.last().expect("index key has a row id"))?;
            let row =
                get_row(self, tid, RowId(rid))?.ok_or_else(|| sql_error("dangling disk index"))?;
            Ok((rid, row))
        }))
    }
}

// Plain-column requests (e.g. joins) have no predicate proving that a
// partial index covers the probe. Planned reads carry the exact ordinal.
fn selected_index(
    planned: Option<usize>,
    ordinal: usize,
    candidate: &super::plan::IndexInfo,
) -> bool {
    match planned {
        Some(position) => position == ordinal,
        None => {
            candidate.where_clause.is_none()
                && candidate.keys.iter().all(|key| {
                    key.collation.is_binary()
                        && matches!(key.expr, Expr::Column { table: None, .. })
                })
        }
    }
}

impl DiskRead for Snapshot {
    fn oldest_pinned_commit_seq(&self) -> Option<u64> {
        if self.transient {
            self.pages
                .oldest_pinned_commit_seq_excluding(self.pages.commit_seq())
        } else {
            self.pages.oldest_pinned_commit_seq()
        }
    }
    fn active_writers(&self) -> usize {
        self.active_writers.load(Ordering::SeqCst)
    }
    fn resource_stats(&self) -> ResourceStats {
        Snapshot::resource_stats(self)
    }
    fn ordered_primary(
        &self,
        name: &str,
        lower: Option<(i64, bool)>,
        upper: Option<(i64, bool)>,
        descending: bool,
        key_only: bool,
    ) -> crate::Result<Option<disk_query::RowScan<'_>>> {
        if self.temp_table(name).is_some()
            || (name.contains('.') && Catalog::main_qualified(name).is_none())
            || self.index_layout()? != IndexLayout::Current
        {
            return Ok(None);
        }
        let table = self.state.catalog.get_table(name)?;
        let Some((index, _)) = table.integer_primary_index() else {
            return Ok(None);
        };
        let tid = table_id(&self.state, &Self::main_name(name))?;
        let primary = table.integer_primary_key().expect("integer primary index");
        let width = table.columns.len();
        // A real index key ends in one encoded row ID. A suffix beyond all
        // row IDs implements strict lower or inclusive upper bounds even at
        // i64::MAX without integer arithmetic on the value.
        let bound = |n, after| {
            let mut key = index_prefix(tid, index, &[Value::Integer(n)]);
            if after {
                key.extend([number(u64::MAX), Value::Null]);
            }
            key
        };
        let lo = lower.map_or_else(
            || index_prefix(tid, index, &[]),
            |(n, incl)| bound(n, !incl),
        );
        let hi = upper.map_or_else(
            || index_prefix(tid, index + 1, &[]),
            |(n, incl)| bound(n, incl),
        );
        let versioned = self.versioned()?;
        let sequence = self.pages.commit_seq();
        let mut cursor = if descending {
            self.pages.scan_reverse(Some(lo), Some(hi))
        } else {
            self.pages.scan(Some(lo), Some(hi))
        };
        let rows = std::iter::from_fn(move || loop {
            let item = cursor.next()?;
            let (key, value) = match item {
                Ok(pair) => pair,
                Err(e) => return Some(Err(sql_error(e))),
            };
            if versioned {
                match versions::visible_payload(&value, sequence) {
                    Ok(Some(_)) => {}
                    Ok(None) => continue,
                    Err(e) => return Some(Err(e)),
                }
            }
            let (n, rid) = match key.as_slice() {
                [_, _, _, Value::Integer(n), row_id] => match id(row_id) {
                    Ok(rid) => (*n, rid),
                    Err(e) => return Some(Err(e)),
                },
                _ => return Some(Err(sql_error("invalid integer primary key entry"))),
            };
            let row = if key_only {
                let mut row = vec![Value::Null; width];
                row[primary] = Value::Integer(n);
                row
            } else {
                match get_row(self, tid, RowId(rid)) {
                    Ok(Some(row)) => row,
                    Ok(None) => {
                        return Some(Err(sql_error("dangling disk index")));
                    }
                    Err(e) => return Some(Err(e)),
                }
            };
            return Some(Ok((rid, row)));
        });
        Ok(Some(Box::new(rows)))
    }
    fn index_contains(
        &self,
        name: &str,
        position: usize,
        values: &[Value],
    ) -> crate::Result<Option<bool>> {
        if self.temp_table(name).is_some()
            || (name.contains('.') && Catalog::main_qualified(name).is_none())
            || self.index_layout()? != IndexLayout::Current
            || !exact_components(values)
        {
            return Ok(None);
        }
        let tid = table_id(&self.state, &Self::main_name(name))?;
        let prefix = index_prefix(tid, position, values);
        let width = prefix.len() + 1;
        Ok(Some(
            self.ordered_entries(prefix, width, None, None)?
                .next()
                .transpose()?
                .is_some(),
        ))
    }
    fn check_integrity(&self, inspection: &disk_query::Inspection<'_>) -> crate::Result<()> {
        self.verify_storage(inspection.bindings, inspection.quick)
    }
    fn index_only_supported(
        &self,
        name: &str,
        scan: &disk_query::IndexScan,
    ) -> crate::Result<bool> {
        Ok(self.index_only_target(name, scan)?.is_some())
    }
    fn index_only_batches<'a>(
        &'a self,
        name: &str,
        scan: &disk_query::IndexScan,
    ) -> crate::Result<Option<disk_query::IndexBatches<'a>>> {
        let Some((keys, base)) = self.index_only_target(name, scan)? else {
            return Ok(None);
        };
        let width = 4 + keys;
        let mut entries = self
            .ordered_entries(base, width, scan.lower.as_ref(), scan.upper.as_ref())?
            .map(move |entry| {
                let mut key = entry?;
                if key.len() != width {
                    return Err(sql_error("invalid disk index key"));
                }
                let rid = key
                    .pop()
                    .ok_or_else(|| sql_error("invalid disk index key"))?;
                let row_id = id(&rid)?;
                let values = key.split_off(3);
                Ok(disk_query::IndexEntry { id: row_id, values })
            });
        let mut stopped = false;
        let batches = std::iter::from_fn(move || {
            if stopped {
                return None;
            }
            let mut batch = Vec::with_capacity(disk_query::INDEX_BATCH_ROWS);
            while batch.len() < disk_query::INDEX_BATCH_ROWS {
                match entries.next() {
                    Some(Ok(entry)) => batch.push(entry),
                    Some(Err(error)) => {
                        stopped = true;
                        return Some(Err(error));
                    }
                    None => {
                        stopped = true;
                        break;
                    }
                }
            }
            (!batch.is_empty()).then_some(Ok(batch))
        });
        Ok(Some(Box::new(batches)))
    }
    fn covering_probe(
        &self,
        name: &str,
        columns: &[String],
        required: &[String],
        wanted: &[Value],
    ) -> crate::Result<Option<disk_query::RowScan<'_>>> {
        self.covering_rows(name, columns, required, wanted, None, None, None)
    }
    fn covering_range_probe(
        &self,
        name: &str,
        columns: &[String],
        required: &[String],
        wanted: &[Value],
        range_column: &str,
        lower: Option<&(Value, bool)>,
        upper: Option<&(Value, bool)>,
    ) -> crate::Result<Option<disk_query::RowScan<'_>>> {
        self.covering_rows(
            name,
            columns,
            required,
            wanted,
            Some(range_column),
            lower,
            upper,
        )
    }
    fn row_sizes(&self, name: &str) -> crate::Result<Option<disk_query::RowSizes<'_>>> {
        if self.temp_table(name).is_some()
            || (name.contains('.') && Catalog::main_qualified(name).is_none())
        {
            return Ok(None);
        }
        let tid = table_id(&self.state, &Self::main_name(name))?;
        let (lo, hi) = row_bounds(tid);
        let versioned = self.versioned()?;
        let sequence = self.pages.commit_seq();
        let mut cursor = self.pages.scan(Some(lo), Some(hi));
        let max = self.options.pager_options.max_value_bytes;
        Ok(Some(Box::new(std::iter::from_fn(move || loop {
            let item = cursor.next()?;
            let (key, value) = match item {
                Ok(pair) => pair,
                Err(e) => return Some(Err(sql_error(e))),
            };
            if key.len() != 3 {
                return Some(Err(sql_error("invalid disk row key")));
            }
            let rid = match id(&key[2]) {
                Ok(rid) => rid,
                Err(e) => return Some(Err(e)),
            };
            let len = if versioned {
                match versions::visible_payload(&value, sequence) {
                    Ok(Some(payload)) => payload.len(),
                    Ok(None) => continue,
                    Err(e) => return Some(Err(e)),
                }
            } else {
                value.len()
            };
            if len > max {
                return Some(Err(sql_error("stored value exceeds load budget")));
            }
            return Some(Ok((rid, len)));
        }))))
    }
    fn index_hits(
        &self,
        name: &str,
        position: usize,
        values: &[Value],
        lower: Option<&(Value, bool)>,
        upper: Option<&(Value, bool)>,
    ) -> crate::Result<Option<disk_query::IndexHits<'_>>> {
        if self.temp_table(name).is_some()
            || (name.contains('.') && Catalog::main_qualified(name).is_none())
            || self.index_layout()? != IndexLayout::Current
        {
            return Ok(None);
        }
        let catalog = &self.state.catalog;
        let table = catalog.get_table(name)?;
        let definitions = super::plan::index_definitions(catalog, table);
        let Some(index) = definitions.get(position) else {
            return Ok(None);
        };
        let tid = table_id(&self.state, &Self::main_name(name))?;
        let range = lower.is_some() || upper.is_some();
        if values.len() + usize::from(range) > index.keys.len()
            || range
                && (values
                    .iter()
                    .chain(lower.map(|p| &p.0))
                    .chain(upper.map(|p| &p.0))
                    .any(|v| v.encoded_len() > super::plan::INLINE_KEY_BYTES)
                    || self
                        .pages
                        .get(&index_flag_key(tid, position))
                        .map_err(sql_error)?
                        .is_some())
        {
            return Ok(None);
        }
        let prefix = index_prefix(tid, position, values);
        let entries = self.ordered_entries(prefix, 4 + index.keys.len(), lower, upper)?;
        Ok(Some(disk_query::IndexHits {
            ids: Box::new(entries.map(|entry| id(entry?.last().expect("index key has a row id")))),
            fetch: Box::new(move |rid| {
                get_row(self, tid, RowId(rid))?.ok_or_else(|| sql_error("dangling disk index"))
            }),
        }))
    }
    fn probe(
        &self,
        name: &str,
        columns: &[String],
        wanted: &[Value],
    ) -> crate::Result<Option<disk_query::RowScan<'_>>> {
        self.planned_probe(None, name, columns, wanted)
    }
    fn planned_probe(
        &self,
        position: Option<usize>,
        name: &str,
        columns: &[String],
        wanted: &[Value],
    ) -> crate::Result<Option<disk_query::RowScan<'_>>> {
        if self.temp_table(name).is_some()
            || (name.contains('.') && Catalog::main_qualified(name).is_none())
            || columns.len() != wanted.len()
        {
            return Ok(None);
        }
        let lookup = Self::main_name(name);
        let table = self.state.catalog.get_table(name)?;
        let definitions = super::plan::index_definitions(&self.state.catalog, table);
        let layout = self.index_layout()?;
        let old_hash = layout == IndexLayout::Hash;
        if layout == IndexLayout::Other {
            // Older ordered layouts remain readable through full scans and
            // upgrade on first write.
            return Ok(None);
        }
        let Some((index, candidate)) =
            definitions.iter().enumerate().find(|(ordinal, candidate)| {
                selected_index(position, *ordinal, candidate)
                    && candidate.columns.len() >= columns.len()
                    && (!old_hash || candidate.columns.len() == columns.len())
                    && candidate.columns.len() == candidate.keys.len()
                    && candidate
                        .columns
                        .iter()
                        .zip(columns)
                        .all(|(a, b)| a.eq_ignore_ascii_case(b))
            })
        else {
            return Ok(None);
        };
        let tid = table_id(&self.state, &lookup)?;
        if old_hash {
            let positions = resolve_columns(&table.columns, columns)?;
            let mut prefix = legacy_index_key(tid, index, RowId(0), wanted);
            prefix.pop();
            let mut upper = prefix.clone();
            upper.push(number(u64::MAX));
            upper.push(Value::Null);
            let cursor = self.pages.scan(Some(prefix), Some(upper));
            let wanted = wanted.to_vec();
            let pages = self.pages.clone();
            let versioned = self.versioned()?;
            let sequence = self.pages.commit_seq();
            return Ok(Some(Box::new(cursor.filter_map(move |item| {
                let result = (|| -> crate::Result<Option<(u64, Row)>> {
                    let (k, stored) = item.map_err(sql_error)?;
                    if versioned && !versions::index_live(&stored, true, sequence)? {
                        return Ok(None);
                    }
                    if k.len() != 5 {
                        return Err(sql_error("invalid disk index key"));
                    }
                    let rid = id(&k[4])?;
                    let raw = pages.get(&row_key(tid, RowId(rid))).map_err(sql_error)?;
                    let row = versions::decode_row_value(raw.as_deref(), versioned, sequence)?
                        .ok_or_else(|| sql_error("dangling disk index"))?;
                    Ok(Some((rid, row)))
                })();
                match result {
                    Ok(Some((rid, row))) if key(&row, &positions) == wanted => Some(Ok((rid, row))),
                    Ok(_) => None,
                    Err(e) => Some(Err(e)),
                }
            }))));
        }
        // Ordered layout: keys are [INDEX, table, index, key..., rowid], so a
        // leading column prefix is a contiguous range in Value order.
        let prefix = index_prefix(tid, index, wanted);
        let entries = self.ordered_entries(prefix, 4 + candidate.keys.len(), None, None)?;
        Ok(Some(self.fetch_entries(tid, entries)))
    }
    fn range_probe(
        &self,
        name: &str,
        columns: &[String],
        wanted: &[Value],
        range_column: &str,
        lower: Option<&(Value, bool)>,
        upper: Option<&(Value, bool)>,
    ) -> crate::Result<Option<disk_query::RowScan<'_>>> {
        self.planned_range_probe(None, name, columns, wanted, range_column, lower, upper)
    }
    #[allow(clippy::too_many_arguments)]
    fn planned_range_probe(
        &self,
        position: Option<usize>,
        name: &str,
        columns: &[String],
        wanted: &[Value],
        range_column: &str,
        lower: Option<&(Value, bool)>,
        upper: Option<&(Value, bool)>,
    ) -> crate::Result<Option<disk_query::RowScan<'_>>> {
        if self.temp_table(name).is_some()
            || (name.contains('.') && Catalog::main_qualified(name).is_none())
            || columns.len() != wanted.len()
        {
            return Ok(None);
        }
        if self.index_layout()? != IndexLayout::Current {
            return Ok(None);
        }
        let lookup = Self::main_name(name);
        let table = self.state.catalog.get_table(name)?;
        let definitions = super::plan::index_definitions(&self.state.catalog, table);
        let Some((index, candidate)) =
            definitions.iter().enumerate().find(|(ordinal, candidate)| {
                selected_index(position, *ordinal, candidate)
                    && candidate.columns.len() > columns.len()
                    && candidate.columns.len() == candidate.keys.len()
                    && candidate.columns[..columns.len()]
                        .iter()
                        .zip(columns)
                        .all(|(a, b)| a.eq_ignore_ascii_case(b))
                    && candidate.columns[columns.len()].eq_ignore_ascii_case(range_column)
            })
        else {
            return Ok(None);
        };
        let tid = table_id(&self.state, &lookup)?;
        let short_bounds = lower
            .is_none_or(|(v, _)| v.encoded_len() <= super::plan::INLINE_KEY_BYTES)
            && upper.is_none_or(|(v, _)| v.encoded_len() <= super::plan::INLINE_KEY_BYTES)
            && wanted
                .iter()
                .all(|v| v.encoded_len() <= super::plan::INLINE_KEY_BYTES);
        // Digested long components have no SQL ordering, so any index that
        // holds one (or any long bound) falls back to a scan for range reads.
        if !short_bounds
            || self
                .pages
                .get(&index_flag_key(tid, index))
                .map_err(sql_error)?
                .is_some()
        {
            return Ok(None);
        }
        let prefix = index_prefix(tid, index, wanted);
        let entries = self.ordered_entries(prefix, 4 + candidate.keys.len(), lower, upper)?;
        Ok(Some(self.fetch_entries(tid, entries)))
    }
    fn catalog(&self) -> &Catalog {
        &self.state.catalog
    }
    fn scan(&self, name: &str) -> crate::Result<disk_query::RowScan<'_>> {
        if let Some(table) = self.temp_table(name) {
            let rows = table.rows.clone();
            return Ok(Box::new(
                rows.into_iter()
                    .enumerate()
                    .map(|(i, row)| Ok((i as u64, row))),
            ));
        }
        let key = name.to_ascii_lowercase();
        if let Some((schema, table)) = key.split_once('.') {
            if schema == "main" {
                return self.scan_main(table);
            }
            let rows: Vec<Row> = self.state.catalog.get_table(&key)?.rows.clone();
            return Ok(Box::new(
                rows.into_iter()
                    .enumerate()
                    .map(|(i, row)| Ok((i as u64, row))),
            ));
        }
        self.scan_main(&key)
    }
}
pub struct Cursor {
    columns: Vec<String>,
    rows: super::spill::buffered::RowIter,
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
/// Count matches while materializing the statement-start target IDs. Reject
/// oversized requests at the first excess match and short ones before any
/// assignments, triggers, or row writes. The predicate is evaluated once.
struct MatchGuard {
    expected: usize,
    count: usize,
    rejected: bool,
}
impl MatchGuard {
    fn observe(&mut self) -> crate::Result<()> {
        self.count += 1;
        if self.count > self.expected {
            self.finish()?;
        }
        Ok(())
    }
    fn finish(&mut self) -> crate::Result<()> {
        if self.count != self.expected {
            self.rejected = true;
            return Err(sql_error("unexpected number of matched rows"));
        }
        Ok(())
    }
}
pub(crate) enum GuardedChange {
    Applied(usize),
    Mismatch(usize),
}

struct Transaction {
    id: u64,
    state: State,
    base_state: Arc<State>,
    base_generation: u64,
    rows: DiskTxn,
    ids: Arc<writers::IdAllocator>,
    inserts: Mutex<insert::InsertBuffer>,
    savepoints: Vec<SavepointEntry>,
    // A partial FAIL statement can leave changes pending even after an error.
    // Conservatively recheck at every boundary for the rest of this transaction.
    recheck: bool,
    // The committed base or the current private root passed FK validation.
    // Each staged insert must preserve that guarantee for its own references.
    references_checked: bool,
    versioned: bool,
    layout: IndexLayout,
}
impl Transaction {
    fn allocate_row(&mut self) -> crate::Result<u64> {
        let id = self
            .ids
            .allocate_row()
            .ok_or_else(|| sql_error("identity space exhausted"))?;
        self.state.next_row = self.state.next_row.max(id);
        Ok(id)
    }
    fn allocate_table(&mut self) -> crate::Result<u64> {
        let id = self
            .ids
            .allocate_table()
            .ok_or_else(|| sql_error("identity space exhausted"))?;
        self.state.next_table = self.state.next_table.max(id);
        Ok(id)
    }
    fn allocate_column(&mut self) -> crate::Result<u64> {
        let id = self
            .ids
            .allocate_column()
            .ok_or_else(|| sql_error("identity space exhausted"))?;
        self.state.next_column = self.state.next_column.max(id);
        Ok(id)
    }
    fn versioning(&self) -> crate::Result<Option<Versioning>> {
        if !self.versioned {
            return Ok(None);
        }
        Ok(Some(Versioning::new(
            self.rows.sequence(),
            self.rows.staging_oldest_pinned(),
        )))
    }
    /// Each of these savepoints was taken with an empty insert buffer. A
    /// rollback must discard the in-memory suffix as well as the pages.
    fn restore(
        &mut self,
        save: &super::disk_store::DiskSavepoint,
        state: State,
        layout: IndexLayout,
        versioned: bool,
    ) -> Result<()> {
        self.rows.restore(save)?;
        self.inserts = Mutex::default();
        self.references_checked = false;
        self.state = state;
        self.layout = layout;
        self.versioned = versioned;
        Ok(())
    }
}
struct SavepointEntry {
    name: String,
    rows: super::disk_store::DiskSavepoint,
    state: State,
    layout: IndexLayout,
    versioned: bool,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum IndexLayout {
    Current,
    Hash,
    Other,
}
struct CachedCatalog {
    generation: u64,
    state: Arc<State>,
    layout: Arc<OnceLock<IndexLayout>>,
    versioned: Arc<OnceLock<bool>>,
}
type LayoutHint = (u64, Arc<OnceLock<IndexLayout>>);
type VersionedHint = (u64, Arc<OnceLock<bool>>);
struct Shared {
    store: DiskStore,
    // Only decoded, committed state. Caching a DiskSnapshot would pin old pages.
    catalog_cache: Option<CachedCatalog>,
    writers: writers::WriterRegistry,
    ids: Arc<writers::IdAllocator>,
    // Only a successful commit with enforcement on can attest to this exact
    // generation. Never persist the hint or assume a reopened file is clean.
    checked_references_at: Option<u64>,
    // Marker cells for the most recently published generation, avoiding a
    // marker-key lookup on the first snapshot after every commit.
    layout_hint: Option<LayoutHint>,
    versioned_hint: Option<VersionedHint>,
    next_connection: u64,
    next_tx: u64,
}
impl Drop for Shared {
    fn drop(&mut self) {
        self.store.flush_manifest();
    }
}
pub struct Database {
    shared: Arc<Mutex<Shared>>,
    tx: Option<Transaction>,
    temp: crate::catalog::TempCatalog,
    pragmas: crate::execution::PragmaSettings,
    options: Options,
    spill: Config,
    connection: u64,
    statement_cache: Mutex<crate::statement_cache::StatementCache>,
    /// Rows changed by the last INSERT, UPDATE or DELETE on this connection.
    changes: u64,
    /// Rowid of the last row inserted on this connection.
    last_insert_rowid: i64,
    active_writers: Arc<AtomicUsize>,
    resources: Arc<ConnectionResources>,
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
        let store = DiskStore::open_with_limits(
            path.as_ref(),
            options.pager_options,
            options.resource_limits.pager_limits(),
        )?;
        Self::from_store(store, options)
    }
    /// Open an existing database for concurrent write connections created by
    /// [`Self::connect`]. Single-writer defaults are unchanged by
    /// [`Self::open`].
    pub fn open_multi_writer(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_options(
            path,
            Options {
                multi_writer: true,
                ..Options::default()
            },
        )
    }
    /// Create a fresh database. Never adopt a database already at the path.
    pub fn create_new(path: impl AsRef<Path>) -> Result<Self> {
        Self::create_new_with_options(path, Self::default_options())
    }
    /// Like [`Self::create_new`], with explicit per-connection limits.
    pub fn create_new_with_options(path: impl AsRef<Path>, options: Options) -> Result<Self> {
        migration::ensure_complete(path.as_ref())?;
        let store = DiskStore::create_new_with_limits(
            path.as_ref(),
            options.pager_options,
            options.resource_limits.pager_limits(),
        )?;
        Self::from_store(store, options)
    }
    /// Create a fresh database with concurrent writer admission enabled.
    pub fn create_new_multi_writer(path: impl AsRef<Path>) -> Result<Self> {
        Self::create_new_with_options(
            path,
            Options {
                multi_writer: true,
                ..Options::default()
            },
        )
    }
    pub(crate) fn set_deadline(&mut self, deadline: std::time::Instant) {
        self.options.cancellation.set_deadline(deadline);
    }
    /// Open a writable database without creating it if the path is missing.
    pub fn open_existing(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_existing_with_options(path, Self::default_options())
    }
    /// Like [`Self::open_existing`], with explicit per-connection limits.
    pub fn open_existing_with_options(path: impl AsRef<Path>, options: Options) -> Result<Self> {
        migration::ensure_complete(path.as_ref())?;
        let store = DiskStore::open_existing_with_limits(
            path.as_ref(),
            options.pager_options,
            options.resource_limits.pager_limits(),
        )?;
        Self::from_store(store, options)
    }
    /// Get an immutable snapshot of an existing database with shared file locks.
    /// No database files are created, rewritten or repaired. Queries can still
    /// use temporary scratch files. Drop the last clone before opening a writer.
    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Snapshot> {
        Self::open_read_only_with_options(path, Self::default_options())
    }
    /// Like [`Self::open_read_only`], with explicit per-snapshot limits.
    pub fn open_read_only_with_options(
        path: impl AsRef<Path>,
        options: Options,
    ) -> Result<Snapshot> {
        migration::ensure_complete(path.as_ref())?;
        let limits = options.resource_limits;
        let resources = Arc::new(ConnectionResources::new(limits));
        let pages = DiskStore::open_read_only_with_limits(
            path.as_ref(),
            options.pager_options,
            limits.pager_limits(),
        )?;
        Ok(Snapshot {
            state: Arc::new(Self::decode_catalog(&pages, &options)?),
            layout: Arc::default(),
            versioned: Arc::default(),
            pages,
            transient: false,
            options,
            spill: Config::default(),
            pragmas: Default::default(),
            active_writers: Arc::new(AtomicUsize::new(0)),
            resources,
        })
    }
    fn from_store(store: DiskStore, options: Options) -> Result<Self> {
        let writers = writers::WriterRegistry::default();
        let active_writers = writers.counter();
        let resources = Arc::new(ConnectionResources::new(options.resource_limits));
        let db = Self {
            shared: Arc::new(Mutex::new(Shared {
                store,
                catalog_cache: None,
                writers,
                ids: Arc::new(writers::IdAllocator::default()),
                checked_references_at: None,
                layout_hint: None,
                versioned_hint: None,
                next_connection: 1,
                next_tx: 1,
            })),
            tx: None,
            temp: crate::catalog::TempCatalog::default(),
            pragmas: crate::execution::PragmaSettings::default(),
            options,
            spill: Config::default(),
            connection: 1,
            statement_cache: Mutex::default(),
            changes: 0,
            last_insert_rowid: 0,
            active_writers,
            resources,
        };
        db.snapshot()?;
        Ok(db)
    }
    /// Import a RUSQL legacy/v2/portable snapshot or a SQLite 3 database file
    /// into a fresh destination database. The SQLite reader is read-only and
    /// replays tables, rows, indexes, views and triggers in one validated
    /// transaction; SQLite-only schema syntax is reported as an error.
    pub fn import(source: impl AsRef<Path>, destination: impl AsRef<Path>) -> Result<Self> {
        migration::migrate(source, destination, Self::default_options())
    }
    pub fn export(&self, destination: impl AsRef<Path>) -> Result<()> {
        migration::export(&self.snapshot()?, destination)
    }
    /// Analyze one read query on this connection's current snapshot.
    pub fn analyze_query(
        &self,
        sql: &str,
        params: &[Value],
    ) -> Result<crate::analysis::QueryAnalysis> {
        self.snapshot()?.analyze_query(sql, params)
    }
    /// Analyze one read query with named parameters.
    pub fn analyze_query_named(
        &self,
        sql: &str,
        params: &[(&str, Value)],
    ) -> Result<crate::analysis::QueryAnalysis> {
        self.snapshot()?.analyze_query_named(sql, params)
    }
    /// Copy a consistent exact snapshot while writers continue. The returned
    /// value is the commit sequence pinned by the backup.
    pub fn backup(&self, destination: impl AsRef<Path>) -> Result<u64> {
        let snapshot = self.snapshot()?;
        migration::export(&snapshot, destination)?;
        Ok(snapshot.commit_seq())
    }
    /// Record an incremental backup boundary. The destination is a complete
    /// portable snapshot (restorable on its own); `since_sequence` is the base
    /// commit sequence the caller already retained, and an older base sequence
    /// is accepted after verification.
    pub fn backup_incremental(
        &self,
        base: impl AsRef<Path>,
        destination: impl AsRef<Path>,
        since_sequence: u64,
    ) -> Result<u64> {
        let base_sequence = Self::verify_backup(base)?;
        if base_sequence > since_sequence {
            return Err(sql_error(
                "incremental backup base is newer than the requested commit sequence",
            )
            .into());
        }
        self.backup(destination)
    }
    /// Import and verify a backup into a private temporary database and return
    /// the commit sequence it contains.
    pub fn verify_backup(source: impl AsRef<Path>) -> Result<u64> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let directory = std::env::var_os("RUSQL_TEMP_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join(format!(
                "rusql-verify-backup-{}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|time| time.as_nanos())
                    .unwrap_or(0)
            ));
        std::fs::create_dir_all(&directory).map_err(|e| sql_error(e.to_string()))?;
        let destination = directory.join("db");
        let result = (|| -> Result<u64> {
            let db = Self::import(source.as_ref(), &destination)?;
            let sequence = db.snapshot()?.commit_seq();
            let report = db.verify_storage()?;
            if !report.is_ok() {
                return Err(
                    sql_error(format!("backup verification failed: {}", report.render())).into(),
                );
            }
            Ok(sequence)
        })();
        for suffix in [
            "",
            ".lock",
            ".checkpoint",
            ".pages",
            ".pages.root",
            ".pages.lock",
            ".gate.lock",
        ] {
            let _ = std::fs::remove_file(crate::storage::wal::sidecar(&destination, suffix));
        }
        let _ = std::fs::remove_dir(&directory);
        result
    }
    /// Restore a verified backup to a fresh database path.
    pub fn restore_backup(source: impl AsRef<Path>, destination: impl AsRef<Path>) -> Result<Self> {
        Self::import(source, destination)
    }
    /// Write a compacted copy of all live rows, schema and metadata to a fresh
    /// database destination. Pages left unreachable by updates, deletes and
    /// rollbacks are reclaimed. RAM stays bounded because the copy streams
    /// through a temporary exact snapshot. The source stays open and unchanged;
    /// close all connections and open `destination` to use the compacted file.
    pub fn vacuum(&self, destination: impl AsRef<Path>) -> Result<()> {
        let destination = destination.as_ref();
        let snapshot = self.snapshot()?;
        snapshot.validate_export_path(destination)?;
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let directory = std::env::var_os("RUSQL_TEMP_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| sql_error(e.to_string()))?
            .as_nanos();
        let temporary = directory.join(format!(
            "rusql-vacuum-{}-{stamp}-{}.snapshot",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let remove_temporary = || {
            for suffix in [
                "",
                ".lock",
                ".checkpoint",
                ".pages",
                ".pages.root",
                ".pages.lock",
                ".gate.lock",
            ] {
                let _ = std::fs::remove_file(crate::storage::wal::sidecar(&temporary, suffix));
            }
        };
        remove_temporary();
        let result = (|| {
            migration::export(&snapshot, &temporary)?;
            migration::migrate(&temporary, destination, self.options.clone())?;
            Ok(())
        })();
        remove_temporary();
        result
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
        if !shared.writers.is_empty() {
            return Err(Error::new(ErrorKind::Busy, "writer is active"));
        }
        shared.store.set_backend_factory(factory)?;
        Ok(())
    }
    pub fn prepare(&self, sql: &str) -> Result<crate::PreparedStatement> {
        super::check_sql(sql, &self.options)?;
        Ok(crate::PreparedStatement::parse(sql)?)
    }
    /// Cache owned syntax only. Every execution still binds the current schema
    /// and parameter values. Each connection starts with a 32-entry LRU.
    pub fn prepare_cached(&self, sql: &str) -> Result<crate::PreparedStatement> {
        super::check_sql(sql, &self.options)?;
        let mut cache = self
            .statement_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(stmt) = cache.get(sql) {
            return Ok(stmt);
        }
        let stmt = crate::PreparedStatement::parse(sql)?;
        cache.insert(stmt.clone());
        Ok(stmt)
    }
    pub fn set_statement_cache_capacity(&mut self, capacity: usize) {
        self.statement_cache
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .set_capacity(capacity);
    }
    pub fn clear_statement_cache(&mut self) {
        self.statement_cache
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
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
    /// Live decode-cache, sort, spill and temporary-directory accounting for
    /// this connection.
    pub fn resource_stats(&self) -> ResourceStats {
        let pager = self
            .shared
            .lock()
            .map(|shared| shared.store.pager_stats())
            .unwrap_or_default();
        self.resources.stats_with_pager(pager)
    }
    /// Change byte budgets and free-page reclamation thresholds for this
    /// connection and its pager.
    pub fn set_resource_limits(&mut self, limits: ResourceLimits) {
        self.options.resource_limits = limits;
        self.resources.set_limits(limits);
        if let Ok(shared) = self.shared.lock() {
            shared.store.set_pager_limits(limits.pager_limits());
        }
    }
    /// Stream an arbitrarily large input through one private transaction root.
    /// Rows never collect into a transaction-sized Vec; final constraints run
    /// before publication. Existing transactions retain a statement savepoint.
    pub fn bulk_insert<I>(&mut self, table: &str, columns: &[String], rows: I) -> Result<usize>
    where
        I: IntoIterator<Item = crate::Result<Row>>,
    {
        let _resources = resources::enter(&self.resources);
        let entry_control = ExecutionControl::new(
            self.options.execution_limits,
            self.options.cancellation.clone(),
        );
        entry_control.set_pragmas(self.pragmas);
        entry_control.step(0)?;
        let own = self.tx.is_none();
        if own {
            self.begin()?
        }
        let tx = self.tx.as_mut().unwrap();
        tx.flush_inserts()?;
        let save = tx.rows.statement_savepoint();
        let old = tx.state.clone();
        let old_layout = tx.layout;
        let old_versioned = tx.versioned;
        let result = (|| -> Result<(usize, Option<i64>)> {
            tx.state.catalog.invalidate_stats_for_dml(table);
            super::write_batch::sync_stats(&tx.state.catalog, &mut tx.state.metadata);
            let definition = tx.state.catalog.get_table(table)?.clone();
            let positions = insert_positions(&definition, columns)?;
            let name = Catalog::bare_table_name(table);
            // Resolve shadowing before looking up a physical table id. Only
            // main tables have page identities, even when names coincide.
            let tid = if tx.state.catalog.table_is_temp(table) {
                None
            } else {
                Some(table_id(&tx.state, &name)?)
            };
            let control = ExecutionControl::new(
                self.options.execution_limits,
                self.options.cancellation.clone(),
            );
            control.set_pragmas(self.pragmas);
            let empty = Bindings::empty();
            let b = Bindings::Controlled {
                bindings: &empty,
                control: &control,
            };
            if tid.is_some() {
                upgrade_layout(tx, &self.options, self.spill, &b)?;
            }
            let versioning = tx.versioning()?;
            let auto = definition.columns.iter().position(|c| c.autoincrement);
            let mut auto_base = match (tid, auto) {
                (_, None) => 0,
                (None, Some(index)) => {
                    let mut high = tx.state.catalog.get_autoincrement(table).unwrap_or(0);
                    for row in &definition.rows {
                        b.step(1)?;
                        commit_autoincrement(row, Some(index), &mut high);
                    }
                    high
                }
                (Some(tid), Some(_)) => autoincrement_base(tx, &definition, tid)?,
            };
            let definitions = super::plan::index_definitions(&tx.state.catalog, &definition);
            let primary = definition.integer_primary_key();
            let mut batch = PageBatch::default();
            let mut count = 0;
            let mut last = None;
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
                assign_autoincrement(&mut row, auto, auto_base)?;
                commit_autoincrement(&row, auto, &mut auto_base);
                let explicit = primary.and_then(|i| match row[i] {
                    Value::Integer(id) => Some(id),
                    _ => None,
                });
                if let Some(tid) = tid {
                    let rid = RowId(tx.allocate_row()?);
                    batch_indexes(
                        &mut batch,
                        &mut tx.rows,
                        tid,
                        rid,
                        &definition,
                        definitions.iter().enumerate(),
                        &row,
                        versioning,
                    )?;
                    let key = row_key(tid, rid);
                    let encoded = encode_row(&row, self.options.pager_options.max_value_bytes)?;
                    let value =
                        write_value(&mut tx.rows, &key, Some(encoded.as_slice()), versioning)?
                            .ok_or_else(|| sql_error("disk row version disappeared"))?;
                    batch.put(&mut tx.rows, key, value)?;
                    last = Some(explicit.unwrap_or(rid.0 as i64));
                } else {
                    let target = tx.state.catalog.get_table_mut(table)?;
                    target.rows.push(row);
                    last = Some(explicit.unwrap_or(target.rows.len() as i64));
                }
                count += 1;
            }
            if tid.is_some() {
                batch.flush(&mut tx.rows)?;
                if auto.is_some() && count != 0 {
                    store_autoincrement(tx, &name, auto_base);
                }
            } else {
                tx.state.catalog.get_table_mut(table)?.rebuild_indexes()?;
                if auto.is_some() && count != 0 {
                    tx.state.catalog.set_autoincrement(table, auto_base);
                }
            }
            validate(&view(tx, &self.options, self.spill), &b, self.spill, true)?;
            tx.references_checked = b.foreign_keys();
            Ok((count, last))
        })();
        match result {
            Ok((count, last)) => {
                if own {
                    self.commit_owned()?;
                }
                self.changes = count as u64;
                if let Some(id) = last {
                    self.last_insert_rowid = id;
                }
                Ok(count)
            }
            Err(e) => {
                if own {
                    self.rollback()?;
                } else {
                    self.tx
                        .as_mut()
                        .unwrap()
                        .restore(&save, old, old_layout, old_versioned)?;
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
        let resources = Arc::new(ConnectionResources::new(self.options.resource_limits));
        Ok(Self {
            shared: self.shared.clone(),
            tx: None,
            temp: crate::catalog::TempCatalog::default(),
            pragmas: crate::execution::PragmaSettings::default(),
            options: self.options.clone(),
            spill: self.spill,
            connection: g.next_connection,
            statement_cache: Mutex::default(),
            changes: 0,
            last_insert_rowid: 0,
            active_writers: self.active_writers.clone(),
            resources,
        })
    }
    fn load(
        shared: &mut Shared,
        options: Options,
        spill: Config,
        resources: Arc<ConnectionResources>,
    ) -> Result<Snapshot> {
        let pages = shared.store.snapshot();
        let seq = pages.commit_seq();
        if shared
            .catalog_cache
            .as_ref()
            .is_none_or(|entry| entry.generation != seq)
        {
            let layout = shared
                .layout_hint
                .as_ref()
                .filter(|(generation, _)| *generation == seq)
                .map(|(_, cell)| cell.clone())
                .unwrap_or_default();
            let versioned = shared
                .versioned_hint
                .as_ref()
                .filter(|(generation, _)| *generation == seq)
                .map(|(_, cell)| cell.clone())
                .unwrap_or_default();
            shared.catalog_cache = Some(CachedCatalog {
                generation: seq,
                state: Arc::new(Self::decode_catalog(&pages, &options)?),
                layout,
                versioned,
            });
        }
        let cached = shared.catalog_cache.as_ref().expect("cache initialized");
        Ok(Snapshot {
            state: cached.state.clone(),
            layout: cached.layout.clone(),
            versioned: cached.versioned.clone(),
            pages,
            transient: false,
            options,
            spill,
            pragmas: Default::default(),
            active_writers: shared.writers.counter(),
            resources,
        })
    }
    fn decode_catalog(pages: &DiskSnapshot, options: &Options) -> Result<State> {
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
        super::check_metadata(&state, options)?;
        Ok(state)
    }
    pub fn snapshot(&self) -> Result<Snapshot> {
        if let Some(tx) = &self.tx {
            tx.flush_inserts()?;
            return Ok(Snapshot {
                state: Arc::new(tx.state.clone()),
                pages: tx.rows.snapshot(),
                layout: layout_cell(tx.layout),
                versioned: versioned_cell(tx.versioned),
                transient: false,
                options: self.options.clone(),
                spill: self.spill,
                pragmas: self.pragmas,
                active_writers: self.active_writers.clone(),
                resources: self.resources.clone(),
            });
        }
        let mut g = self
            .shared
            .lock()
            .map_err(|_| Error::new(ErrorKind::Sql, "coordinator poisoned"))?;
        let mut snapshot = Self::load(
            &mut g,
            self.options.clone(),
            self.spill,
            self.resources.clone(),
        )?;
        snapshot.pragmas = self.pragmas;
        if self.temp.is_empty() {
            return Ok(snapshot);
        }
        let mut state = (*snapshot.state).clone();
        state.catalog.temp = self.temp.clone();
        Ok(Snapshot {
            state: Arc::new(state),
            pages: snapshot.pages,
            layout: snapshot.layout,
            versioned: snapshot.versioned,
            transient: false,
            options: snapshot.options,
            spill: snapshot.spill,
            pragmas: self.pragmas,
            active_writers: snapshot.active_writers,
            resources: snapshot.resources,
        })
    }
    /// Oldest commit sequence still pinned by any live snapshot handle.
    pub fn oldest_pinned_commit_seq(&self) -> Result<Option<u64>> {
        let g = self
            .shared
            .lock()
            .map_err(|_| Error::new(ErrorKind::Sql, "coordinator poisoned"))?;
        Ok(g.store.oldest_pinned_commit_seq())
    }
    /// Current committed sequence, oldest pinned sequence, pin age and count.
    pub fn snapshot_metrics(&self) -> Result<SnapshotMetrics> {
        let g = self
            .shared
            .lock()
            .map_err(|_| Error::new(ErrorKind::Sql, "coordinator poisoned"))?;
        let current = g.store.live_root()?.generation;
        let oldest = g.store.oldest_pinned_commit_seq();
        let age = g.store.oldest_pinned_age();
        Ok(SnapshotMetrics {
            current_commit_seq: current,
            oldest_snapshot_seq: oldest,
            oldest_snapshot_age: age,
            retained_bytes: if oldest.is_some_and(|sequence| sequence < current) {
                g.store.storage_bytes()
            } else {
                0
            },
            pinned_snapshots: g.store.pinned_snapshots(),
        })
    }
    /// Active write transactions/connections on this shared coordinator.
    pub fn active_writers(&self) -> usize {
        self.active_writers.load(Ordering::SeqCst)
    }
    pub fn begin(&mut self) -> Result<()> {
        self.begin_with(false)
    }
    /// Begin a transaction holding the single-writer lease. In default mode
    /// this is the same as `begin`; in multi-writer mode it succeeds only when
    /// no other writer is active and blocks new writers with `Busy` until
    /// commit, rollback or drop.
    pub fn begin_single_writer(&mut self) -> Result<()> {
        self.begin_with(true)
    }
    fn begin_with(&mut self, exclusive: bool) -> Result<()> {
        if self.tx.is_some() {
            return Err(Error::new(ErrorKind::Sql, "transaction already active"));
        }
        let mut g = self
            .shared
            .lock()
            .map_err(|_| Error::new(ErrorKind::Sql, "coordinator poisoned"))?;
        g.writers
            .begin(self.connection, self.options.multi_writer, exclusive)
            .map_err(Error::from)?;
        let result = (|| -> Result<Transaction> {
            let snapshot = Self::load(
                &mut g,
                self.options.clone(),
                self.spill,
                self.resources.clone(),
            )?;
            // Never modify a database written with an unrecognized index layout.
            let layout = snapshot.index_layout()?;
            let versioned = snapshot.versioned()?;
            let base_generation = snapshot.pages.commit_seq();
            let references_checked = g.checked_references_at == Some(base_generation);
            let base_state = snapshot.state.clone();
            g.ids.observe(base_state.as_ref());
            let mut state = (*base_state).clone();
            drop(snapshot);
            state.catalog.temp = self.temp.clone();
            let rows = g.store.begin()?;
            let id = g.next_tx;
            g.next_tx = g.next_tx.checked_add(1).ok_or_else(|| {
                Error::new(ErrorKind::ResourceLimit, "transaction identity exhausted")
            })?;
            let ids = g.ids.clone();
            Ok(Transaction {
                id,
                state,
                base_state,
                base_generation,
                rows,
                ids,
                inserts: Mutex::default(),
                savepoints: Vec::new(),
                recheck: false,
                references_checked,
                versioned,
                layout,
            })
        })();
        match result {
            Ok(tx) => {
                self.tx = Some(tx);
                Ok(())
            }
            Err(error) => {
                g.writers.end(self.connection);
                Err(error)
            }
        }
    }
    /// Create a named savepoint inside the active transaction. A savepoint
    /// issued outside a transaction starts one; COMMIT or ROLLBACK ends it.
    pub fn savepoint(&mut self, name: &str) -> Result<()> {
        if name.is_empty() {
            return Err(Error::new(ErrorKind::Sql, "savepoint name cannot be empty"));
        }
        if self.tx.is_none() {
            self.begin()?;
        }
        let tx = self.tx.as_mut().expect("transaction started");
        tx.flush_inserts()?;
        let rows = tx.rows.savepoint();
        let state = tx.state.clone();
        let layout = tx.layout;
        let versioned = tx.versioned;
        tx.savepoints.push(SavepointEntry {
            name: name.to_string(),
            rows,
            state,
            layout,
            versioned,
        });
        Ok(())
    }
    /// Discard a savepoint and every savepoint created after it. The
    /// transaction itself remains active until COMMIT or ROLLBACK.
    pub fn release_savepoint(&mut self, name: &str) -> Result<()> {
        let tx = self
            .tx
            .as_mut()
            .ok_or_else(|| Error::new(ErrorKind::Sql, "no transaction in progress"))?;
        let index = tx
            .savepoints
            .iter()
            .rposition(|savepoint| savepoint.name == name)
            .ok_or_else(|| Error::new(ErrorKind::Sql, format!("no such savepoint: {name}")))?;
        tx.savepoints.truncate(index);
        Ok(())
    }
    /// Restore rows and schema to a savepoint. The named savepoint stays
    /// active; later savepoints are discarded.
    pub fn rollback_to_savepoint(&mut self, name: &str) -> Result<()> {
        let tx = self
            .tx
            .as_mut()
            .ok_or_else(|| Error::new(ErrorKind::Sql, "no transaction in progress"))?;
        let index = tx
            .savepoints
            .iter()
            .rposition(|savepoint| savepoint.name == name)
            .ok_or_else(|| Error::new(ErrorKind::Sql, format!("no such savepoint: {name}")))?;
        let rows = tx.savepoints[index].rows.clone();
        let state = tx.savepoints[index].state.clone();
        let layout = tx.savepoints[index].layout;
        let versioned = tx.savepoints[index].versioned;
        tx.restore(&rows, state, layout, versioned)?;
        tx.savepoints.truncate(index + 1);
        Ok(())
    }
    pub fn in_transaction(&self) -> bool {
        self.tx.is_some()
    }
    pub fn rollback(&mut self) -> Result<()> {
        let old = self.tx.take();
        let mut g = self
            .shared
            .lock()
            .map_err(|_| Error::new(ErrorKind::Sql, "coordinator poisoned"))?;
        g.writers.end(self.connection);
        drop(g);
        drop(old);
        Ok(())
    }
    fn validate_boundary(&mut self, view: &Snapshot, bindings: &Bindings<'_>) -> Result<()> {
        bindings.step(0)?;
        let cat = &view.state.catalog;
        let checked = self.tx.as_ref().is_some_and(|tx| tx.references_checked);
        if self.tx.as_ref().is_some_and(|tx| tx.recheck)
            || !(isolated_writes(cat) && (checked || !definitions_have_foreign_keys(cat)))
        {
            validate(view, bindings, self.spill, true)?;
            // An atomic script can be followed immediately by commit. Share
            // the check only while this exact private state is unchanged.
            if let Some(tx) = &mut self.tx {
                tx.references_checked = bindings.foreign_keys();
            }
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
    /// Commit transactions from several connections of this database with one
    /// group WAL sync. Each connection commits its own transaction atomically;
    /// the group becomes durable together before receipts are returned.
    pub fn commit_group(connections: &mut [&mut Database]) -> Result<Vec<CommitReceipt>> {
        if connections.is_empty() {
            return Ok(Vec::new());
        }
        let shared = connections[0].shared.clone();
        if connections
            .iter()
            .any(|database| !Arc::ptr_eq(&database.shared, &shared))
        {
            return Err(Error::new(
                ErrorKind::Sql,
                "group commit requires connections of one database",
            ));
        }
        let modes = connections
            .iter()
            .map(|database| database.pragmas.synchronous)
            .collect::<Vec<_>>();
        for index in 0..connections.len() {
            connections[index].pragmas.synchronous = SyncMode::Normal;
        }
        let mut receipts = Vec::with_capacity(connections.len());
        let mut first_error = None;
        for index in 0..connections.len() {
            match connections[index].commit() {
                Ok(receipt) => receipts.push(receipt),
                Err(error) => {
                    first_error = Some(error);
                    break;
                }
            }
        }
        for (index, mode) in modes.into_iter().enumerate() {
            connections[index].pragmas.synchronous = mode;
        }
        let sync_result =
            if let Some(target) = receipts.iter().map(|receipt| receipt.durable_lsn).max() {
                let mut g = shared
                    .lock()
                    .map_err(|_| Error::new(ErrorKind::Sql, "coordinator poisoned"))?;
                if g.store.synced_wal_lsn() < target {
                    g.store.sync_wal_to(target).map_err(Error::from)
                } else {
                    Ok(())
                }
            } else {
                Ok(())
            };
        if let Some(error) = first_error {
            return Err(error);
        }
        sync_result?;
        Ok(receipts)
    }
    pub fn commit(&mut self) -> Result<CommitReceipt> {
        let _resources = resources::enter(&self.resources);
        let view = self.snapshot()?;
        let control = ExecutionControl::new(
            self.options.execution_limits,
            self.options.cancellation.clone(),
        );
        control.set_pragmas(self.pragmas);
        let empty = Bindings::empty();
        let b = Bindings::Controlled {
            bindings: &empty,
            control: &control,
        };
        self.validate_boundary(&view, &b)?;
        // Release the validation snapshot before commit so in-place page reuse
        // can proceed when no caller snapshot is alive.
        drop(view);
        let tx = self
            .tx
            .as_mut()
            .ok_or_else(|| Error::new(ErrorKind::Sql, "no active transaction"))?;
        let id = tx.id;
        let publish_checked = self.pragmas.foreign_keys
            && isolated_writes(&tx.state.catalog)
            && tx.references_checked
            && !tx.recheck;
        let temp = tx.state.catalog.temp.clone();
        // The coordinator lock serializes publication, fast-path checkpoints
        // and the multi-writer commit sequencer.
        let mut g = self
            .shared
            .lock()
            .map_err(|_| Error::new(ErrorKind::Sql, "coordinator poisoned"))?;
        if !g.writers.contains(self.connection) {
            return Err(
                Error::new(ErrorKind::RetryConflict, "writer lease is not held").transaction(id),
            );
        }
        let (sync_wal, sync_pages) = match self.pragmas.synchronous {
            SyncMode::Full => (true, true),
            SyncMode::Normal => (false, true),
            SyncMode::Off => (false, false),
        };
        g.store.set_sync_mode(sync_wal, sync_pages);
        let live = g.store.live_root().map_err(Error::from)?;
        if live.generation == tx.base_generation {
            let encoded = codec::checkpoint(&tx.state, 0, self.options.max_wal_payload_bytes)?;
            // Incremental commit: only rewrite the catalog checkpoint when the
            // schema/metadata state changed; row-only commits add just data pages.
            if tx.rows.get(&[Value::Integer(META)])?.as_deref() != Some(encoded.as_slice()) {
                tx.rows.put(vec![Value::Integer(META)], encoded)?;
            }
            let layout = tx.layout;
            let versioned = tx.versioned;
            let mut taken = self.tx.take().unwrap();
            if let Err(error) = gc_versions(&mut taken) {
                g.writers.end(self.connection);
                return Err(Error::from(error));
            }
            let receipt = g.store.commit(taken.rows);
            g.writers.end(self.connection);
            match receipt {
                Ok(receipt) => {
                    g.checked_references_at = publish_checked.then_some(receipt.commit_seq);
                    g.layout_hint = Some((receipt.commit_seq, layout_cell(layout)));
                    g.versioned_hint = Some((receipt.commit_seq, versioned_cell(versioned)));
                    drop(g);
                    self.temp = temp;
                    Ok(receipt)
                }
                Err(error) => {
                    g.checked_references_at = None;
                    Err(Error::from(error))
                }
            }
        } else {
            // Another connection committed since this transaction began. Rebase
            // under the coordinator lock; conflicts publish nothing and leave the
            // transaction active for rollback/drop.
            let checked_after_rebase = self.pragmas.foreign_keys;
            let current_snapshot = Self::load(
                &mut g,
                self.options.clone(),
                self.spill,
                self.resources.clone(),
            )?;
            let current_state = current_snapshot.state.clone();
            let current_pages = current_snapshot.pages.clone();
            let current_layout = current_snapshot.index_layout()?;
            let current_versioned = current_snapshot.versioned()?;
            let rebase_layout =
                if tx.layout == IndexLayout::Current || current_layout == IndexLayout::Current {
                    Some(IndexLayout::Current)
                } else if tx.layout == current_layout {
                    Some(tx.layout)
                } else {
                    None
                };
            let rebase_versioned = tx.versioned || current_versioned;
            // A lone writer's rebased commit may reclaim its own replaced pages;
            // another active writer may still reference pages of its base root.
            let writer_limit = if g.writers.count() == 1 { 2 } else { 1 };
            let result = writers::rebase_commit(
                &mut g.store,
                &*tx,
                &current_state,
                &current_pages,
                &self.options,
                self.spill,
                self.pragmas,
                writer_limit,
            );
            drop(current_pages);
            drop(current_snapshot);
            match result {
                Ok(receipt) => {
                    let taken = self.tx.take().unwrap();
                    g.writers.end(self.connection);
                    g.checked_references_at = checked_after_rebase.then_some(receipt.commit_seq);
                    g.layout_hint =
                        rebase_layout.map(|layout| (receipt.commit_seq, layout_cell(layout)));
                    g.versioned_hint = Some((receipt.commit_seq, versioned_cell(rebase_versioned)));
                    drop(g);
                    drop(taken);
                    self.temp = temp;
                    Ok(receipt)
                }
                Err(error) => Err(Error::from(error).transaction(id)),
            }
        }
    }
    pub fn checkpoint(&self) -> Result<()> {
        if self.tx.is_some() {
            return Err(Error::new(
                ErrorKind::Sql,
                "cannot checkpoint active transaction",
            ));
        }
        let mut g = self
            .shared
            .lock()
            .map_err(|_| Error::new(ErrorKind::Sql, "coordinator poisoned"))?;
        if !g.writers.is_empty() {
            return Err(Error::new(ErrorKind::Busy, "writer is active"));
        }
        g.store.checkpoint()?;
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
                Statement::Begin
                    | Statement::Commit
                    | Statement::Rollback
                    | Statement::Savepoint(_)
                    | Statement::ReleaseSavepoint(_)
                    | Statement::RollbackTo(_)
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
        self.tx.as_ref().unwrap().flush_inserts()?;
        let save = self.tx.as_ref().unwrap().rows.statement_savepoint();
        let state = self.tx.as_ref().unwrap().state.clone();
        let layout = self.tx.as_ref().unwrap().layout;
        let versioned = self.tx.as_ref().unwrap().versioned;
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
            control.set_pragmas(self.pragmas);
            let empty = Bindings::empty();
            let b = Bindings::Controlled {
                bindings: &empty,
                control: &control,
            };
            self.validate_boundary(&view, &b)?;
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
                    self.rollback()?;
                } else if let Some(t) = self.tx.as_mut() {
                    t.restore(&save, state, layout, versioned)?;
                }
                Err(e)
            }
        }
    }
    pub fn query(&self, sql: &str) -> Result<Cursor> {
        self.query_params(sql, &[])
    }
    /// Execute a SQL script without collecting output, like one `sqlite3_exec`
    /// call. Statements run in order and stop at the first error. Without an
    /// active transaction each statement commits on its own, so earlier
    /// statements stay committed when a later one fails.
    pub fn execute_batch(&mut self, sql: &str) -> Result<()> {
        super::check_sql(sql, &self.options)?;
        let statements = crate::parser::parse_statements(sql)?;
        for statement in &statements {
            crate::params::preflight(statement, &Bindings::empty())?;
        }
        for statement in &statements {
            self.execute(statement)?;
        }
        Ok(())
    }
    /// Number of rows changed by the last INSERT, UPDATE or DELETE on this
    /// connection (SQLite `changes()`).
    pub fn changes(&self) -> u64 {
        self.changes
    }
    /// Rowid of the last inserted row on this connection (SQLite
    /// `last_insert_rowid()`).
    pub fn last_insert_rowid(&self) -> i64 {
        self.last_insert_rowid
    }
    pub fn query_params(&self, sql: &str, values: &[Value]) -> Result<Cursor> {
        self.query_prepared(&self.prepare_cached(sql)?, values)
    }
    pub fn query_named(&self, sql: &str, values: &[(&str, Value)]) -> Result<Cursor> {
        self.query_prepared_named(&self.prepare_cached(sql)?, values)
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
        let prepared = self.prepare_cached(sql)?;
        self.execute_prepared_named(&prepared, values)
    }
    pub fn execute_prepared_named(
        &mut self,
        prepared: &crate::PreparedStatement,
        values: &[(&str, Value)],
    ) -> Result<QueryResult> {
        super::check_sql(&prepared.inner.sql, &self.options)?;
        let bindings = Bindings::named(&prepared.inner.parameters, values)?;
        self.execute_bound(&prepared.inner.statement, &bindings, false, None)
    }
    pub fn execute_params(&mut self, sql: &str, values: &[Value]) -> Result<QueryResult> {
        let p = self.prepare_cached(sql)?;
        self.execute_prepared(&p, values)
    }
    pub fn execute_prepared(
        &mut self,
        p: &crate::PreparedStatement,
        values: &[Value],
    ) -> Result<QueryResult> {
        super::check_sql(&p.inner.sql, &self.options)?;
        let b = Bindings::positional(&p.inner.parameters, values)?;
        self.execute_bound(&p.inner.statement, &b, false, None)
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
        self.execute_bound(s, &empty, defer, None)
    }
    /// The agent only accepts an unqualified base-table mutation in an
    /// active preview, without an ORDER BY, LIMIT, RETURNING or FROM clause.
    pub(crate) fn execute_guarded(
        &mut self,
        p: &crate::PreparedStatement,
        bindings: &Bindings<'_>,
        expected: usize,
    ) -> Result<GuardedChange> {
        super::check_sql(&p.inner.sql, &self.options)?;
        if !self.in_transaction()
            || !matches!(
                &p.inner.statement,
                Statement::Update { .. } | Statement::Delete { .. }
            )
        {
            return Err(sql_error("expected UPDATE or DELETE in an active transaction").into());
        }
        let mut guard = MatchGuard {
            expected,
            count: 0,
            rejected: false,
        };
        let result = self.execute_bound(&p.inner.statement, bindings, false, Some(&mut guard));
        if guard.rejected && matches!(&result, Err(e) if e.kind == ErrorKind::Sql) {
            return Ok(GuardedChange::Mismatch(guard.count));
        }
        match result? {
            QueryResult::Command { affected, .. } if affected == expected => {
                Ok(GuardedChange::Applied(affected))
            }
            _ => Err(sql_error("unexpected change count in guarded mutation").into()),
        }
    }
    fn execute_bound(
        &mut self,
        s: &Statement,
        values: &Bindings<'_>,
        defer: bool,
        guard: Option<&mut MatchGuard>,
    ) -> Result<QueryResult> {
        let _resources = resources::enter(&self.resources);
        if let Statement::Pragma { name, argument } = s {
            if argument.is_some() && crate::pragma::is_session_setter(name) {
                return crate::pragma::set_session(name, argument.as_ref(), &mut self.pragmas)
                    .map_err(Error::from);
            }
        }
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
            Statement::Savepoint(name) => {
                self.savepoint(name)?;
                return Ok(QueryResult::command("SAVEPOINT"));
            }
            Statement::ReleaseSavepoint(name) => {
                self.release_savepoint(name)?;
                return Ok(QueryResult::command("RELEASE"));
            }
            Statement::RollbackTo(name) => {
                self.rollback_to_savepoint(name)?;
                return Ok(QueryResult::command("ROLLBACK"));
            }
            _ => {}
        }
        let mut control = ExecutionControl::new(
            self.options.execution_limits,
            self.options.cancellation.clone(),
        );
        control.defer_constraints = defer;
        control.set_pragmas(self.pragmas);
        control.step(0)?;
        let bindings = Bindings::Controlled {
            bindings: values,
            control: &control,
        };
        crate::params::preflight(s, &bindings)?;
        if let Statement::Pragma { name, argument } = s {
            if name.eq_ignore_ascii_case("wal_checkpoint") {
                if let Some(argument) = argument {
                    let valid = match argument {
                        Value::Text(mode) => matches!(
                            mode.to_ascii_uppercase().as_str(),
                            "PASSIVE" | "FULL" | "RESTART" | "TRUNCATE"
                        ),
                        _ => false,
                    };
                    if !valid {
                        return Err(Error::new(
                            ErrorKind::Sql,
                            "PRAGMA wal_checkpoint requires PASSIVE, FULL, RESTART or TRUNCATE",
                        ));
                    }
                }
                self.checkpoint()?;
                return Ok(QueryResult::Select {
                    columns: vec!["busy".into(), "log".into(), "checkpointed".into()],
                    rows: vec![vec![
                        Value::Integer(0),
                        Value::Integer(0),
                        Value::Integer(0),
                    ]],
                });
            }
        }
        if crate::query::is_read(s) {
            let mut snapshot = self.snapshot()?;
            snapshot.transient = true;
            return Ok(disk_query::execute(
                &snapshot,
                s,
                &bindings,
                self.options.query_limits,
                self.spill,
            )?);
        }
        let own = self.tx.is_none();
        if own {
            self.begin()?;
        }
        let tx = self.tx.as_mut().expect("active transaction");
        match tx.stage_insert(s, &bindings, &self.options) {
            Ok(Some(rowid)) => {
                if own {
                    self.commit_owned()?;
                }
                self.changes = 1;
                self.last_insert_rowid = rowid;
                return Ok(QueryResult::Command {
                    tag: "INSERT".into(),
                    affected: 1,
                });
            }
            Err(error) => {
                if own {
                    self.rollback()?;
                }
                return Err(error);
            }
            Ok(None) => {}
        }
        let before = self.snapshot()?;
        let tx = self.tx.as_mut().unwrap();
        tx.references_checked = false;
        let save = tx.rows.statement_savepoint();
        let old = tx.state.clone();
        let old_layout = tx.layout;
        let old_versioned = tx.versioned;
        let spill = self.spill;
        let options = self.options.clone();
        let result = disk_query::with_statement(
            &before,
            s,
            &bindings,
            self.options.query_limits,
            spill,
            |body, b| mutate(tx, &before, body, b, &options, spill, 0, guard).map_err(sql_error),
        )
        .map_err(Error::from)
        .and_then(|r| {
            // Base-table INSERT/UPSERT validates each candidate. UPDATE
            // validates the final keys after all swaps. Deletes introduce no
            // new local values. Keep the full path for cross-table effects.
            let tx = self.tx.as_ref().expect("active write");
            if !tx.recheck
                && local_writes(&tx.state.catalog)
                && matches!(
                    s,
                    Statement::Insert { .. }
                        | Statement::InsertSelect { .. }
                        | Statement::Update { .. }
                        | Statement::Delete { .. }
                )
            {
                bindings.step(0)?;
            } else {
                let after = self.snapshot()?;
                let scope = if !tx.recheck
                    && local_writes(&tx.state.catalog)
                    && local_writes(&before.state.catalog)
                {
                    ValidationScope::for_local_statement(s)
                } else if !tx.recheck && isolated_writes(&tx.state.catalog) && plain_insert(s) {
                    // Plain inserts enforce local keys and checks per candidate.
                    // Existing FK violations may still need repair, including in
                    // other tables, but unrelated payloads cannot affect them.
                    ValidationScope::References
                } else {
                    ValidationScope::All
                };
                validate_scoped(&after, &bindings, spill, !defer, scope)?;
                after.state.catalog.save_attached().map_err(Error::from)?;
                self.tx.as_mut().expect("active write").references_checked =
                    !defer && bindings.foreign_keys();
            }
            Ok(r)
        });
        // The statement-start read snapshot must not survive into commit, or
        // it would pin old pages and block page reuse.
        drop(before);
        let rollback = control.rollback_transaction();
        let partial = control.partial_statement();
        match result {
            Ok(r) => {
                match s {
                    Statement::Insert { table, .. } | Statement::InsertSelect { table, .. } => {
                        let affected = match &r {
                            QueryResult::Command { affected, .. } => *affected,
                            QueryResult::Select { rows, .. } => rows.len(),
                        };
                        self.changes = affected as u64;
                        if affected > 0 {
                            if let Some(tx) = &self.tx {
                                self.last_insert_rowid =
                                    inserted_rowid(tx, table, tx.state.next_row);
                            }
                        }
                    }
                    Statement::Update { .. } | Statement::Delete { .. } => {
                        let affected = match &r {
                            QueryResult::Command { affected, .. } => *affected,
                            QueryResult::Select { rows, .. } => rows.len(),
                        };
                        self.changes = affected as u64;
                    }
                    _ => {}
                }
                if own {
                    self.commit_owned()?;
                }
                Ok(r)
            }
            Err(e) if rollback => {
                self.rollback()?;
                Err(e)
            }
            Err(e) if partial => {
                if let Some(tx) = &mut self.tx {
                    tx.recheck = true;
                }
                if own {
                    self.commit_owned()?;
                }
                Err(e)
            }
            Err(e) => {
                if own {
                    self.rollback()?;
                } else {
                    self.tx
                        .as_mut()
                        .unwrap()
                        .restore(&save, old, old_layout, old_versioned)?;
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
        layout: layout_cell(tx.layout),
        versioned: versioned_cell(tx.versioned),
        transient: false,
        options: options.clone(),
        spill,
        pragmas: crate::execution::PragmaSettings::default(),
        active_writers: Arc::new(AtomicUsize::new(0)),
        resources: resources::current_or_new(options.resource_limits),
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
    let raw = snapshot.pages.get(&row_key(t, r)).map_err(sql_error)?;
    versions::decode_row_value(
        raw.as_deref(),
        snapshot.versioned()?,
        snapshot.pages.commit_seq(),
    )
}
/// Stage the row and all of its changed secondary entries together. The
/// statement snapshot supplies the old values for trigger-free mutations.
struct RowWriter<'a> {
    table: &'a Table,
    tid: TableId,
    indexes: Vec<super::plan::IndexInfo>,
    batch: PageBatch,
    versioning: Option<Versioning>,
}
impl<'a> RowWriter<'a> {
    fn new(
        catalog: &Catalog,
        table: &'a Table,
        tid: TableId,
        versioning: Option<Versioning>,
    ) -> Self {
        Self {
            table,
            tid,
            indexes: super::plan::index_definitions(catalog, table),
            batch: PageBatch::default(),
            versioning,
        }
    }
    fn change(
        &mut self,
        rows: &mut DiskTxn,
        rid: RowId,
        old: Option<&Row>,
        new: Option<&Row>,
        max: usize,
    ) -> crate::Result<()> {
        let encoded = new.map(|row| encode_row(row, max)).transpose()?;
        for (index, definition) in self.indexes.iter().enumerate() {
            let parts = |row: &Row| {
                crate::index::key_for_parts(
                    self.table,
                    &definition.keys,
                    definition.where_clause.as_ref(),
                    row,
                )
            };
            let new_key = new.map(parts).transpose()?.flatten();
            if let Some(old_key) = old.map(parts).transpose()?.flatten() {
                if new_key
                    .as_ref()
                    .is_some_and(|new| super::write_batch::same_stored_row(&old_key, new))
                {
                    continue;
                }
                let key = index_key(self.tid, index, rid, &old_key).0;
                let value = write_value(rows, &key, None, self.versioning)?;
                self.batch.set(rows, key, value).map_err(sql_error)?;
            }
            if let Some(values) = new_key {
                let (key, digested) = index_key(self.tid, index, rid, &values);
                let value = write_value(rows, &key, Some(versions::EMPTY), self.versioning)?
                    .ok_or_else(|| sql_error("disk index version disappeared"))?;
                self.batch.put(rows, key, value).map_err(sql_error)?;
                if digested {
                    self.batch
                        .put(rows, index_flag_key(self.tid, index), vec![1])
                        .map_err(sql_error)?;
                }
            }
        }
        let key = row_key(self.tid, rid);
        let value = write_value(rows, &key, encoded.as_deref(), self.versioning)?;
        self.batch.set(rows, key, value).map_err(sql_error)
    }
    fn finish(mut self, rows: &mut DiskTxn) -> crate::Result<()> {
        self.batch.flush(rows).map_err(sql_error)
    }
}

fn write_value(
    rows: &mut DiskTxn,
    key: &[Value],
    value: Option<&[u8]>,
    versioning: Option<Versioning>,
) -> crate::Result<Option<Vec<u8>>> {
    match versioning {
        Some(versioning) => versions::write_record(rows, key, value, versioning),
        None => Ok(value.map(<[u8]>::to_vec)),
    }
}

fn get_row_tx(tx: &Transaction, tid: TableId, rid: RowId) -> crate::Result<Option<Row>> {
    let raw = tx.rows.get(&row_key(tid, rid)).map_err(sql_error)?;
    versions::decode_row_value(raw.as_deref(), tx.versioned, tx.rows.sequence())
}

/// Discard versions no live snapshot can reach once the oldest pin advances.
/// Called with the coordinator publication lock held; the transaction's own
/// base pin is released before the watermark is re-read.
fn gc_versions(tx: &mut Transaction) -> crate::Result<()> {
    gc_pages(&mut tx.rows)
}

/// Version cleanup hook shared with the multi-writer rebase path. The caller
/// must hold the coordinator publication lock. It releases the transaction's
/// own base pin, then re-reads the watermark from the shared pin registry.
pub(super) fn gc_pages(rows: &mut DiskTxn) -> crate::Result<()> {
    rows.release_base_pin();
    let versioned = match rows
        .get(&versions::mvcc_marker_key())
        .map_err(sql_error)?
        .as_deref()
    {
        None => false,
        Some(versions::MVCC_MARKER) => true,
        Some(_) => return Err(sql_error("unknown disk MVCC marker")),
    };
    if !versioned {
        return Ok(());
    }
    let history = rows
        .get(&versions::history_marker_key())
        .map_err(sql_error)?
        .is_some();
    let watermark = Versioning::new(rows.sequence(), rows.oldest_pinned_commit_seq()).watermark;
    if !rows.should_gc_versions(watermark, history) {
        return Ok(());
    }
    let mut batch = PageBatch::default();
    let mut any_history = false;
    for (area, minimum_key_len) in [(DATA, 3usize), (INDEX, 4usize)] {
        let mut cursor = rows.scan_transient(
            Some(vec![Value::Integer(area)]),
            Some(vec![Value::Integer(area + 1)]),
        );
        for item in &mut cursor {
            let (key, raw) = item.map_err(sql_error)?;
            if key.len() < minimum_key_len || key[0] != Value::Integer(area) {
                return Err(sql_error("invalid disk key in version cleanup"));
            }
            let pruned = versions::prune_record(&raw, watermark)?;
            any_history |= pruned.history;
            if pruned.changed {
                batch.set(rows, key, pruned.encoded).map_err(sql_error)?;
            }
        }
    }
    if !any_history {
        batch
            .set(rows, versions::history_marker_key(), None)
            .map_err(sql_error)?;
    }
    batch.flush(rows).map_err(sql_error)?;
    rows.note_gc_versions(watermark);
    Ok(())
}

fn write_one(
    tx: &mut Transaction,
    tid: TableId,
    rid: RowId,
    new: Option<&Row>,
    max: usize,
) -> crate::Result<()> {
    let name = tx
        .state
        .identities
        .iter()
        .find(|(_, i)| i.id == tid)
        .map(|(name, _)| name)
        .ok_or_else(|| sql_error("missing table identity"))?;
    let table = tx.state.catalog.get_table(name)?;
    let old = get_row_tx(tx, tid, rid)?;
    let versioning = tx.versioning()?;
    let mut writer = RowWriter::new(&tx.state.catalog, table, tid, versioning);
    writer.change(&mut tx.rows, rid, old.as_ref(), new, max)?;
    writer.finish(&mut tx.rows)
}
fn put_row(
    tx: &mut Transaction,
    t: TableId,
    rid: RowId,
    row: &Row,
    options: &Options,
) -> crate::Result<()> {
    write_one(tx, t, rid, Some(row), options.pager_options.max_value_bytes)
}
fn remove_row(tx: &mut Transaction, t: TableId, rid: RowId) -> crate::Result<()> {
    write_one(tx, t, rid, None, 0)
}

fn scope(table: &Table, row: &Row) -> crate::eval::Scope {
    let mut scope = crate::validate::table_scope(table, &table.name);
    for (e, v) in scope.entries.iter_mut().zip(row) {
        e.2 = v.clone()
    }
    scope
}
fn autoincrement_counter(tx: &Transaction, key: &str) -> crate::Result<Option<i64>> {
    tx.state
        .metadata
        .get(&format!("autoinc:{key}"))
        .map(|bytes| {
            let value = bytes
                .as_slice()
                .try_into()
                .map_err(|_| sql_error("invalid AUTOINCREMENT counter"))?;
            Ok(i64::from_le_bytes(value))
        })
        .transpose()
}
/// UPDATE can move a live key above the persisted insertion counter. The
/// current transaction has already upgraded the index layout. Seek the last
/// live key instead of scanning rows, even after a reopen or a savepoint.
fn autoincrement_base(tx: &Transaction, table: &Table, tid: TableId) -> crate::Result<i64> {
    let base = autoincrement_counter(tx, &table.name)?.unwrap_or(0).max(0);
    let (index, _) = table
        .integer_primary_index()
        .ok_or_else(|| sql_error("missing AUTOINCREMENT primary index"))?;
    let lower = index_prefix(tid, index, &[Value::Integer(base)]);
    let upper = index_prefix(tid, index + 1, &[]);
    let versioned = tx.versioned;
    let sequence = tx.rows.sequence();
    let mut cursor = tx.rows.snapshot().scan_reverse(Some(lower), Some(upper));
    for item in &mut cursor {
        let (key, value) = item.map_err(sql_error)?;
        if versioned && !versions::index_live(&value, true, sequence)? {
            continue;
        }
        match key.as_slice() {
            [_, _, _, Value::Integer(value), _] => return Ok(*value),
            _ => return Err(sql_error("invalid AUTOINCREMENT index key")),
        }
    }
    Ok(base)
}
fn store_autoincrement(tx: &mut Transaction, table: &str, base: i64) {
    tx.state.metadata.insert(
        format!("autoinc:{}", table.to_ascii_lowercase()),
        base.to_le_bytes().to_vec(),
    );
}
fn mutation_slice(
    limit: &Option<Expr>,
    offset: &Option<Expr>,
    b: &Bindings<'_>,
) -> crate::Result<(usize, usize)> {
    for expr in limit.iter().chain(offset.iter()) {
        crate::query::validate_constant(expr, b)?;
    }
    let offset = offset
        .as_ref()
        .map(|e| crate::eval::eval_const_int_bound(e, b))
        .transpose()?
        .unwrap_or(0);
    let limit = limit
        .as_ref()
        .map(|e| crate::eval::eval_const_int_bound(e, b))
        .transpose()?
        .unwrap_or(usize::MAX);
    Ok((offset, limit))
}
// Keep only sort keys, a stable row identity and any matching FROM values.
// Wide target rows stay on the pinned statement root until they are needed.
fn mutation_order(matched: RelationBuilder, order_by: &[OrderBy]) -> crate::Result<Relation> {
    let records = matched.finish()?;
    if order_by.is_empty() {
        return Ok(records);
    }
    records.sort_by(|a, b| {
        for (i, order) in order_by.iter().enumerate() {
            let cmp = a[i].cmp(&b[i]);
            if !cmp.is_eq() {
                return if order.desc { cmp.reverse() } else { cmp };
            }
        }
        std::cmp::Ordering::Equal
    })
}
fn mutation_record(
    before: &Snapshot,
    tid: TableId,
    record: &[Value],
    key_count: usize,
) -> crate::Result<(u64, Row)> {
    let rid = id(record
        .get(key_count)
        .ok_or_else(|| sql_error("missing mutation identity"))?)?;
    let row =
        get_row(before, tid, RowId(rid))?.ok_or_else(|| sql_error("missing statement row"))?;
    Ok((rid, row))
}

fn extend_from_scope(
    scope: &mut crate::eval::Scope,
    layout: &[(String, String, Collation)],
    row: &[Value],
) {
    scope.entries.extend(
        layout
            .iter()
            .zip(row)
            .map(|((table, column, collation), value)| {
                (
                    Rc::from(table.as_str()),
                    Rc::from(column.as_str()),
                    value.clone(),
                    *collation,
                )
            }),
    );
}

fn conflict_index_numbers(
    cat: &Catalog,
    table: &Table,
    keys: &[crate::conflict::UniqueKey],
) -> crate::Result<Vec<usize>> {
    let definitions = super::plan::index_definitions(cat, table);
    let mut out = Vec::with_capacity(keys.len());
    for key in keys {
        let index = definitions
            .iter()
            .position(|definition| {
                if definition.columns.len() != definition.keys.len() {
                    return false;
                }
                if let Some(name) = &key.index {
                    return definition
                        .name
                        .as_ref()
                        .is_some_and(|candidate| candidate.eq_ignore_ascii_case(name));
                }
                if definition.where_clause.is_some() {
                    return false;
                }
                let positions = match definition
                    .keys
                    .iter()
                    .map(|key| match &key.expr {
                        Expr::Column { table: None, name } => {
                            resolve_columns(&table.columns, std::slice::from_ref(name))
                                .map(|p| p[0])
                        }
                        _ => Err(sql_error("expression key")),
                    })
                    .collect::<crate::Result<Vec<_>>>()
                {
                    Ok(positions) => positions,
                    Err(_) => return false,
                };
                positions == key.positions
                    && definition
                        .keys
                        .iter()
                        .zip(&key.collations)
                        .all(|(definition, collation)| definition.collation == *collation)
            })
            .ok_or_else(|| sql_error("missing disk index for uniqueness constraint"))?;
        out.push(index);
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn disk_conflicts(
    tx: &Transaction,
    table: &Table,
    tid: TableId,
    keys: &[crate::conflict::UniqueKey],
    key_indexes: &[usize],
    candidate: &Row,
    skip: Option<u64>,
    mut pending: Option<&mut PageBatch>,
    b: &Bindings<'_>,
) -> crate::Result<Vec<(usize, u64, Row)>> {
    let mut out = Vec::new();
    for (index, key) in keys.iter().enumerate() {
        let Some(values) = crate::conflict::key_values(table, candidate, key)? else {
            continue;
        };
        let index_no = key_indexes[index];
        let prefix = index_prefix(tid, index_no, &values);
        let prefix_len = prefix.len();
        // A previous row in this SQL statement may still be buffered. Flush
        // a matching prefix for the ordinary full-value collision check.
        if let Some(batch) = pending.as_deref_mut() {
            if batch.contains_prefix(&prefix) {
                batch.flush_shared(&tx.rows).map_err(sql_error)?;
            }
        }
        let mut upper = prefix.clone();
        upper.extend([number(u64::MAX), Value::Null]);
        let versioned = tx.versioned;
        let sequence = tx.rows.sequence();
        for item in tx.rows.scan_transient(Some(prefix.clone()), Some(upper)) {
            b.step(1)?;
            let (stored, value) = item.map_err(sql_error)?;
            if stored.len() != prefix_len + 1 || stored[..prefix_len] != prefix[..] {
                break;
            }
            if versioned && !versions::index_live(&value, true, sequence)? {
                continue;
            }
            let rid = id(&stored[prefix_len])?;
            if skip == Some(rid) {
                continue;
            }
            // A flush can split the index and row across two batches.
            let row_key = row_key(tid, RowId(rid));
            let bytes = match pending.as_deref() {
                Some(batch) => batch.get(&tx.rows, &row_key),
                None => tx.rows.get(&row_key),
            }
            .map_err(sql_error)?;
            let row = versions::decode_row_value(bytes.as_deref(), versioned, sequence)?
                .ok_or_else(|| sql_error("dangling disk index"))?;
            if crate::conflict::matches(table, key, candidate, &row)? {
                out.push((index, rid, row));
            }
        }
    }
    Ok(out)
}

fn assign_autoincrement(
    row: &mut Row,
    auto_col: Option<usize>,
    auto_base: i64,
) -> crate::Result<()> {
    if let Some(ci) = auto_col {
        if row[ci].is_null() {
            let next = auto_base
                .checked_add(1)
                .ok_or_else(|| sql_error("AUTOINCREMENT counter exhausted"))?;
            row[ci] = Value::Integer(next);
        }
    }
    Ok(())
}
fn commit_autoincrement(row: &Row, auto_col: Option<usize>, auto_base: &mut i64) {
    if let Some(ci) = auto_col {
        if let Some(Value::Integer(value)) = row.get(ci) {
            *auto_base = (*auto_base).max(*value);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn insert_disk_candidate(
    tx: &mut Transaction,
    table: &str,
    tid: TableId,
    definition: &Table,
    keys: &[crate::conflict::UniqueKey],
    key_indexes: &[usize],
    upsert: Option<&crate::conflict::UpsertPlan<'_>>,
    algorithm: ConflictAlgorithm,
    auto_col: Option<usize>,
    auto_base: &mut i64,
    mut writer: Option<&mut RowWriter<'_>>,
    mut row: Row,
    b: &Bindings<'_>,
    options: &Options,
    spill: Config,
    depth: usize,
) -> crate::Result<Option<Row>> {
    assign_autoincrement(&mut row, auto_col, *auto_base)?;
    if algorithm == ConflictAlgorithm::Replace {
        crate::conflict::apply_replace_defaults(&definition.columns, &mut row);
    }
    if let Err(error) = crate::conflict::check_row_in(&tx.state.catalog, definition, &row, b, false)
    {
        return match algorithm {
            ConflictAlgorithm::Ignore => Ok(None),
            _ => Err(crate::conflict::mark_error(algorithm, b, error)),
        };
    }
    let matches = if keys.is_empty() {
        Vec::new()
    } else {
        disk_conflicts(
            tx,
            definition,
            tid,
            keys,
            key_indexes,
            &row,
            None,
            writer.as_mut().map(|w| &mut w.batch),
            b,
        )?
    };
    if matches.is_empty() {
        if let Some(writer) = writer {
            let rid = RowId(tx.allocate_row()?);
            writer.change(
                &mut tx.rows,
                rid,
                None,
                Some(&row),
                options.pager_options.max_value_bytes,
            )?;
            commit_autoincrement(&row, auto_col, auto_base);
            return Ok(Some(row));
        }
        let before = crate::exec::matching_triggers(
            &tx.state.catalog,
            table,
            TriggerTiming::Before,
            TriggerEvent::Insert,
            None,
        );
        disk_fire_triggers(
            tx,
            &before,
            &definition.columns,
            None,
            Some(&row),
            b,
            options,
            spill,
            depth,
        )?;
        let rid = RowId(tx.allocate_row()?);
        put_row(tx, tid, rid, &row, options)?;
        let after = crate::exec::matching_triggers(
            &tx.state.catalog,
            table,
            TriggerTiming::After,
            TriggerEvent::Insert,
            None,
        );
        disk_fire_triggers(
            tx,
            &after,
            &definition.columns,
            None,
            Some(&row),
            b,
            options,
            spill,
            depth,
        )?;
        commit_autoincrement(&row, auto_col, auto_base);
        return Ok(Some(row));
    }
    if let Some(plan) = upsert {
        let target_match = plan
            .target
            .map(|target| matches.iter().any(|(key, _, _)| *key == target))
            .unwrap_or(!matches.is_empty());
        if target_match {
            if !plan.update {
                return Ok(None);
            }
            let target = plan
                .target
                .ok_or_else(|| sql_error("ON CONFLICT DO UPDATE requires a conflict target"))?;
            let (_, rid, existing) = matches
                .iter()
                .find(|(key, _, _)| *key == target)
                .cloned()
                .expect("target conflict exists");
            let take = match plan.where_clause {
                Some(expr) => {
                    let scope = crate::conflict::upsert_scope(definition, &existing, &row);
                    sql_truthy(&eval_expr_bound(expr, &scope, None, b)?)?
                }
                None => true,
            };
            if !take {
                return Ok(None);
            }
            let updated =
                crate::conflict::update_row(definition, &existing, &row, &plan.assignments, b)?;
            if let Err(error) =
                crate::conflict::check_row_in(&tx.state.catalog, definition, &updated, b, false)
            {
                return match algorithm {
                    ConflictAlgorithm::Ignore => Ok(None),
                    _ => Err(crate::conflict::mark_error(algorithm, b, error)),
                };
            }
            let conflicts = disk_conflicts(
                tx,
                definition,
                tid,
                keys,
                key_indexes,
                &updated,
                Some(rid),
                None,
                b,
            )?;
            if let Some((index, _, _)) = conflicts.first() {
                let error = crate::conflict::unique_error(&keys[*index]);
                return match algorithm {
                    ConflictAlgorithm::Ignore => Ok(None),
                    _ => Err(crate::conflict::mark_error(algorithm, b, error)),
                };
            }
            let changed: Vec<String> = definition
                .columns
                .iter()
                .zip(existing.iter().zip(updated.iter()))
                .filter(|(_, (old, new))| old != new)
                .map(|(column, _)| column.name.clone())
                .collect();
            let before = crate::exec::matching_triggers(
                &tx.state.catalog,
                table,
                TriggerTiming::Before,
                TriggerEvent::Update(Vec::new()),
                Some(&changed),
            );
            disk_fire_triggers(
                tx,
                &before,
                &definition.columns,
                Some(&existing),
                Some(&updated),
                b,
                options,
                spill,
                depth,
            )?;
            put_row(tx, tid, RowId(rid), &updated, options)?;
            let after = crate::exec::matching_triggers(
                &tx.state.catalog,
                table,
                TriggerTiming::After,
                TriggerEvent::Update(Vec::new()),
                Some(&changed),
            );
            disk_fire_triggers(
                tx,
                &after,
                &definition.columns,
                Some(&existing),
                Some(&updated),
                b,
                options,
                spill,
                depth,
            )?;
            commit_autoincrement(&updated, auto_col, auto_base);
            return Ok(Some(updated));
        }
    }
    match algorithm {
        ConflictAlgorithm::Ignore => Ok(None),
        ConflictAlgorithm::Replace => {
            let mut rids = Vec::new();
            for (_, rid, _) in &matches {
                if !rids.contains(rid) {
                    rids.push(*rid);
                }
            }
            let before = crate::exec::matching_triggers(
                &tx.state.catalog,
                table,
                TriggerTiming::Before,
                TriggerEvent::Insert,
                None,
            );
            disk_fire_triggers(
                tx,
                &before,
                &definition.columns,
                None,
                Some(&row),
                b,
                options,
                spill,
                depth,
            )?;
            for rid in rids {
                remove_row(tx, tid, RowId(rid))?;
            }
            let rid = RowId(tx.allocate_row()?);
            put_row(tx, tid, rid, &row, options)?;
            let after = crate::exec::matching_triggers(
                &tx.state.catalog,
                table,
                TriggerTiming::After,
                TriggerEvent::Insert,
                None,
            );
            disk_fire_triggers(
                tx,
                &after,
                &definition.columns,
                None,
                Some(&row),
                b,
                options,
                spill,
                depth,
            )?;
            commit_autoincrement(&row, auto_col, auto_base);
            Ok(Some(row))
        }
        ConflictAlgorithm::Fail | ConflictAlgorithm::Rollback | ConflictAlgorithm::Abort => {
            let error = crate::conflict::unique_error(&keys[matches[0].0]);
            Err(crate::conflict::mark_error(algorithm, b, error))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn mutate(
    tx: &mut Transaction,
    before: &Snapshot,
    s: &Statement,
    b: &Bindings<'_>,
    options: &Options,
    spill: Config,
    depth: usize,
    guard: Option<&mut MatchGuard>,
) -> crate::Result<QueryResult> {
    let target = match s {
        Statement::Insert { table, .. }
        | Statement::InsertSelect { table, .. }
        | Statement::Update { table, .. }
        | Statement::Delete { table, .. } => Some(table.as_str()),
        _ => None,
    };
    if let Some(table) = target {
        if matches!(
            s,
            Statement::Insert { .. }
                | Statement::InsertSelect { .. }
                | Statement::Update { .. }
                | Statement::Delete { .. }
        ) {
            tx.state.catalog.invalidate_stats_for_dml(table);
            super::write_batch::sync_stats(&tx.state.catalog, &mut tx.state.metadata);
        }
    }
    if let Some(table) = target {
        if table.contains('.')
            && Catalog::main_qualified(table).is_none()
            && Catalog::temp_qualified(table).is_none()
        {
            return mutate_attached(tx, before, s, table, b, options, spill, depth);
        }
    }
    if statement_is_temporary(&tx.state.catalog, s) {
        return execute_temporary(tx, s, b, options);
    }
    if let Some(table) = target {
        if let Some(view) = tx.state.catalog.dml_view(table).cloned() {
            return mutate_view(tx, before, s, &view, b, options, spill, depth);
        }
    }
    upgrade_layout(tx, options, spill, b)?;
    mutate_table(tx, before, s, b, options, spill, depth, guard)
}

#[allow(clippy::too_many_arguments)]
fn mutate_table(
    tx: &mut Transaction,
    before: &Snapshot,
    s: &Statement,
    b: &Bindings<'_>,
    options: &Options,
    spill: Config,
    depth: usize,
    mut guard: Option<&mut MatchGuard>,
) -> crate::Result<QueryResult> {
    let mut count = 0;
    let result = match s {
        Statement::Insert {
            table,
            columns,
            rows,
            or_conflict,
            on_conflict,
            returning,
        } => {
            let definition = tx.state.catalog.get_table(table)?.clone();
            let table_key = definition.name.clone();
            let tid = table_id(&tx.state, &table_key)?;
            let auto_col = definition.columns.iter().position(|c| c.autoincrement);
            let mut auto_base = match auto_col {
                Some(_) => autoincrement_base(tx, &definition, tid)?,
                None => 0,
            };
            let positions = insert_positions(&definition, columns)?;
            let keys = crate::conflict::unique_keys_in(&tx.state.catalog, &definition, false)?;
            let key_indexes = conflict_index_numbers(&tx.state.catalog, &definition, &keys)?;
            let upsert = match on_conflict {
                Some(clause) => Some(crate::conflict::resolve_upsert(
                    &definition,
                    &keys,
                    clause,
                    b,
                )?),
                None => None,
            };
            let returning_plan = if returning.is_empty() {
                None
            } else {
                Some(crate::returning::ReturningPlan::compile(
                    &definition,
                    returning,
                    b,
                )?)
            };
            let algorithm = or_conflict.unwrap_or(ConflictAlgorithm::Abort);
            let versioning = tx.versioning()?;
            let mut writer = (tx.state.catalog.triggers.is_empty()
                && upsert.is_none()
                && algorithm == ConflictAlgorithm::Abort
                && returning.is_empty())
            .then(|| RowWriter::new(&tx.state.catalog, &definition, tid, versioning));
            let mut failure = None;
            let mut returned_rows = Vec::new();
            let mut output_bytes = 0usize;
            for exprs in rows {
                let row = insert_values(&definition, &positions, exprs, b)?;
                match insert_disk_candidate(
                    tx,
                    &table_key,
                    tid,
                    &definition,
                    &keys,
                    &key_indexes,
                    upsert.as_ref(),
                    algorithm,
                    auto_col,
                    &mut auto_base,
                    writer.as_mut(),
                    row,
                    b,
                    options,
                    spill,
                    depth,
                ) {
                    Ok(Some(inserted)) => {
                        if auto_col.is_some() && !tx.state.catalog.triggers.is_empty() {
                            // A trigger may have advanced this same table's sequence.
                            auto_base = auto_base.max(autoincrement_base(tx, &definition, tid)?);
                        }
                        if let Some(plan) = &returning_plan {
                            plan.evaluate(
                                &definition,
                                &inserted,
                                b,
                                &mut returned_rows,
                                &mut output_bytes,
                            )?;
                        }
                        count += 1;
                    }
                    Ok(None) => {}
                    Err(error) => {
                        failure = Some(error);
                        break;
                    }
                }
            }
            if let Some(writer) = writer {
                if failure.is_none() {
                    writer.finish(&mut tx.rows)?;
                }
            }
            if auto_col.is_some() {
                store_autoincrement(tx, &table_key, auto_base);
            }
            if let Some(error) = failure {
                if b.partial_statement() && !b.rollback_transaction() {
                    cascade(tx, before, b, options, spill)?;
                    let after = view(tx, options, spill);
                    validate(&after, b, spill, !b.defer_constraints())
                        .map_err(|e| crate::Error::new(e.to_string()))?;
                }
                return Err(error);
            }
            if let Some(plan) = returning_plan {
                QueryResult::Select {
                    columns: plan.columns,
                    rows: returned_rows,
                }
            } else {
                QueryResult::Command {
                    tag: "INSERT".into(),
                    affected: count,
                }
            }
        }
        Statement::InsertSelect {
            table,
            columns,
            query,
            or_conflict,
            on_conflict,
            returning,
        } => {
            let definition = tx.state.catalog.get_table(table)?.clone();
            let table_key = definition.name.clone();
            let tid = table_id(&tx.state, &table_key)?;
            let positions = insert_positions(&definition, columns)?;
            let auto_col = definition.columns.iter().position(|c| c.autoincrement);
            let mut auto_base = match auto_col {
                Some(_) => autoincrement_base(tx, &definition, tid)?,
                None => 0,
            };
            let keys = crate::conflict::unique_keys_in(&tx.state.catalog, &definition, false)?;
            let key_indexes = conflict_index_numbers(&tx.state.catalog, &definition, &keys)?;
            let upsert = match on_conflict {
                Some(clause) => Some(crate::conflict::resolve_upsert(
                    &definition,
                    &keys,
                    clause,
                    b,
                )?),
                None => None,
            };
            let returning_plan = if returning.is_empty() {
                None
            } else {
                Some(crate::returning::ReturningPlan::compile(
                    &definition,
                    returning,
                    b,
                )?)
            };
            let algorithm = or_conflict.unwrap_or(ConflictAlgorithm::Abort);
            let source = disk_query::relation(before, query, b, options.query_limits, spill)?;
            if source.columns.len() != positions.len() {
                return Err(sql_error(
                    "INSERT query width does not match target columns",
                ));
            }
            let versioning = tx.versioning()?;
            let mut writer = (tx.state.catalog.triggers.is_empty()
                && upsert.is_none()
                && algorithm == ConflictAlgorithm::Abort
                && returning.is_empty())
            .then(|| RowWriter::new(&tx.state.catalog, &definition, tid, versioning));
            let mut failure = None;
            let mut returned_rows = Vec::new();
            let mut output_bytes = 0usize;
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
                match insert_disk_candidate(
                    tx,
                    &table_key,
                    tid,
                    &definition,
                    &keys,
                    &key_indexes,
                    upsert.as_ref(),
                    algorithm,
                    auto_col,
                    &mut auto_base,
                    writer.as_mut(),
                    row,
                    b,
                    options,
                    spill,
                    depth,
                ) {
                    Ok(Some(inserted)) => {
                        if auto_col.is_some() && !tx.state.catalog.triggers.is_empty() {
                            // A trigger may have advanced this same table's sequence.
                            auto_base = auto_base.max(autoincrement_base(tx, &definition, tid)?);
                        }
                        if let Some(plan) = &returning_plan {
                            plan.evaluate(
                                &definition,
                                &inserted,
                                b,
                                &mut returned_rows,
                                &mut output_bytes,
                            )?;
                        }
                        count += 1;
                    }
                    Ok(None) => {}
                    Err(error) => {
                        failure = Some(error);
                        break;
                    }
                }
            }
            if let Some(writer) = writer {
                if failure.is_none() {
                    writer.finish(&mut tx.rows)?;
                }
            }
            if auto_col.is_some() {
                store_autoincrement(tx, &table_key, auto_base);
            }
            if let Some(error) = failure {
                if b.partial_statement() && !b.rollback_transaction() {
                    cascade(tx, before, b, options, spill)?;
                    let after = view(tx, options, spill);
                    validate(&after, b, spill, !b.defer_constraints())
                        .map_err(|e| crate::Error::new(e.to_string()))?;
                }
                return Err(error);
            }
            if let Some(plan) = returning_plan {
                QueryResult::Select {
                    columns: plan.columns,
                    rows: returned_rows,
                }
            } else {
                QueryResult::Command {
                    tag: "INSERT".into(),
                    affected: count,
                }
            }
        }
        Statement::Update {
            table,
            alias,
            assignments,
            from,
            where_clause,
            order_by,
            limit,
            offset,
            returning,
        } => {
            let definition = tx.state.catalog.get_table(table)?.clone();
            let tid = table_id(&tx.state, &definition.name)?;
            let label = alias.clone().unwrap_or_else(|| definition.name.clone());
            let mut positions = Vec::with_capacity(assignments.len());
            for (name, _) in assignments {
                let position = definition
                    .column_index(name)
                    .ok_or_else(|| sql_error(format!("no such column: {name}")))?;
                if positions.contains(&position) {
                    return Err(sql_error("duplicate UPDATE column"));
                }
                positions.push(position);
            }
            let target_scope = crate::validate::table_scope(&definition, &label);
            let (offset, limit) = mutation_slice(limit, offset, b)?;
            let from_layout = if let Some(from) = from {
                let base_label = crate::query::table_label(&from.name, &from.alias);
                if base_label.eq_ignore_ascii_case(&label) {
                    return Err(sql_error(format!(
                        "duplicate table alias in UPDATE FROM: {base_label}"
                    )));
                }
                let mut seen = vec![label.to_ascii_lowercase(), base_label.to_ascii_lowercase()];
                for join in &from.joins {
                    let join_label = crate::query::table_label(&join.table, &join.alias);
                    if seen
                        .iter()
                        .any(|name| name.eq_ignore_ascii_case(&join_label))
                    {
                        return Err(sql_error(format!(
                            "duplicate table alias in UPDATE FROM: {join_label}"
                        )));
                    }
                    seen.push(join_label.to_ascii_lowercase());
                }
                let source =
                    crate::validate::source_scope(&before.state.catalog, &Some(from.clone()), b)?;
                let mut validation = target_scope.clone();
                validation.entries.extend(source.entries);
                if let Some(e) = where_clause {
                    crate::validate::expression(e, &validation, false, b)?;
                }
                for order in order_by {
                    crate::validate::expression(&order.expr, &validation, false, b)?;
                }
                for (_, expr) in assignments {
                    crate::validate::expression(expr, &validation, false, b)?;
                }
                let (layout, relation) =
                    disk_query::from_rows(before, from, b, options.query_limits, spill)?;
                Some((layout, relation))
            } else {
                if let Some(e) = where_clause {
                    crate::validate::expression(e, &target_scope, false, b)?;
                }
                for order in order_by {
                    crate::validate::expression(&order.expr, &target_scope, false, b)?;
                }
                for (_, expr) in assignments {
                    crate::validate::expression(expr, &target_scope, false, b)?;
                }
                None
            };
            let returning_plan = if returning.is_empty() {
                None
            } else {
                Some(crate::returning::ReturningPlan::compile(
                    &definition,
                    returning,
                    b,
                )?)
            };
            let mut returned_rows = Vec::new();
            let mut output_bytes = 0usize;
            let mut matched = RelationBuilder::with_cancellation(spill, b.cancellation_token())?;
            let no_filter = None;
            let filter = if from_layout.is_some() {
                &no_filter
            } else {
                where_clause
            };
            for item in mutation_rows(before, &definition, table, filter, b)? {
                b.step(1)?;
                let (rid, old) = item?;
                let mut scope = labeled_scope(&definition, &old, &label);
                let keep = |scope: &crate::eval::Scope| -> crate::Result<bool> {
                    where_clause
                        .as_ref()
                        .map(|e| eval_expr_bound(e, scope, None, b).and_then(|v| sql_truthy(&v)))
                        .transpose()
                        .map(|v| v.unwrap_or(true))
                };
                let source = if let Some((layout, relation)) = &from_layout {
                    let width = scope.entries.len();
                    let mut chosen = None;
                    for source in relation.iter()? {
                        b.step(1)?;
                        let source = source?;
                        scope.entries.truncate(width);
                        extend_from_scope(&mut scope, layout, &source);
                        if keep(&scope)? {
                            chosen = Some(source);
                            break;
                        }
                    }
                    let Some(chosen) = chosen else {
                        continue;
                    };
                    chosen
                } else {
                    if !keep(&scope)? {
                        continue;
                    }
                    Vec::new()
                };
                if let Some(check) = &mut guard {
                    check.observe()?;
                }
                let mut record = Vec::with_capacity(order_by.len() + 1 + source.len());
                for order in order_by {
                    let value = eval_expr_bound(&order.expr, &scope, None, b)?;
                    record.push(
                        crate::eval::expression_collation(&order.expr, &scope).normalize(value),
                    );
                }
                record.push(number(rid));
                record.extend(source);
                matched.push(&record)?;
            }
            if let Some(check) = &mut guard {
                check.finish()?;
            }
            let chosen = mutation_order(matched, order_by)?;
            let incremental = local_writes(&tx.state.catalog);
            let versioning = tx.versioning()?;
            let mut writer = tx
                .state
                .catalog
                .triggers
                .is_empty()
                .then(|| RowWriter::new(&tx.state.catalog, &definition, tid, versioning));
            let mut modified = Vec::new();
            let full_check = chosen.len().saturating_sub(offset as u64).min(limit as u64) > 256;
            for record in chosen.iter()?.skip(offset).take(limit) {
                let record = record?;
                let (rid, old) = mutation_record(before, tid, &record, order_by.len())?;
                let mut scope = labeled_scope(&definition, &old, &label);
                if let Some((layout, _)) = &from_layout {
                    extend_from_scope(&mut scope, layout, &record[order_by.len() + 1..]);
                }
                let old_row = old.clone();
                let mut row = old;
                for ((_, e), &i) in assignments.iter().zip(&positions) {
                    row[i] = eval_expr_bound(e, &scope, None, b)?
                        .coerce_to(definition.columns[i].data_type)?;
                }
                let changed: Vec<String> = positions
                    .iter()
                    .filter(|&&i| old_row[i] != row[i])
                    .map(|&i| definition.columns[i].name.clone())
                    .collect();
                let before_trigger = crate::exec::matching_triggers(
                    &tx.state.catalog,
                    table,
                    TriggerTiming::Before,
                    TriggerEvent::Update(Vec::new()),
                    Some(&changed),
                );
                disk_fire_triggers(
                    tx,
                    &before_trigger,
                    &definition.columns,
                    Some(&old_row),
                    Some(&row),
                    b,
                    options,
                    spill,
                    depth,
                )?;
                if let Some(plan) = &returning_plan {
                    plan.evaluate(&definition, &row, b, &mut returned_rows, &mut output_bytes)?;
                }
                if incremental && !full_check {
                    definition.validate_row(&row)?;
                    crate::conflict::check_row_in(&tx.state.catalog, &definition, &row, b, false)?;
                    modified.push(rid);
                }
                if let Some(writer) = &mut writer {
                    writer.change(
                        &mut tx.rows,
                        RowId(rid),
                        Some(&old_row),
                        Some(&row),
                        options.pager_options.max_value_bytes,
                    )?;
                } else {
                    put_row(tx, tid, RowId(rid), &row, options)?;
                }
                let after_trigger = crate::exec::matching_triggers(
                    &tx.state.catalog,
                    table,
                    TriggerTiming::After,
                    TriggerEvent::Update(Vec::new()),
                    Some(&changed),
                );
                disk_fire_triggers(
                    tx,
                    &after_trigger,
                    &definition.columns,
                    Some(&old_row),
                    Some(&row),
                    b,
                    options,
                    spill,
                    depth,
                )?;
                count += 1;
            }
            if let Some(writer) = writer {
                writer.finish(&mut tx.rows)?;
            }
            if incremental && full_check {
                validate(&view(tx, options, spill), b, spill, false).map_err(sql_error)?;
            } else if !modified.is_empty() {
                let keys = crate::conflict::unique_keys_in(&tx.state.catalog, &definition, false)?;
                if !keys.is_empty() {
                    let indexes = conflict_index_numbers(&tx.state.catalog, &definition, &keys)?;
                    for rid in modified {
                        let row = get_row_tx(tx, tid, RowId(rid))?
                            .ok_or_else(|| sql_error("updated row is missing"))?;
                        let conflicts = disk_conflicts(
                            tx,
                            &definition,
                            tid,
                            &keys,
                            &indexes,
                            &row,
                            Some(rid),
                            None,
                            b,
                        )?;
                        if let Some((index, _, _)) = conflicts.first() {
                            return Err(crate::conflict::unique_error(&keys[*index]));
                        }
                    }
                }
            }
            if let Some(plan) = returning_plan {
                QueryResult::Select {
                    columns: plan.columns,
                    rows: returned_rows,
                }
            } else {
                QueryResult::Command {
                    tag: "UPDATE".into(),
                    affected: count,
                }
            }
        }
        Statement::Delete {
            table,
            where_clause,
            order_by,
            limit,
            offset,
            returning,
        } => {
            let definition = tx.state.catalog.get_table(table)?.clone();
            let tid = table_id(&tx.state, &definition.name)?;
            let layout = crate::validate::table_scope(&definition, &definition.name);
            if let Some(e) = where_clause {
                crate::validate::expression(e, &layout, false, b)?
            }
            for order in order_by {
                crate::validate::expression(&order.expr, &layout, false, b)?;
            }
            let (offset, limit) = mutation_slice(limit, offset, b)?;
            let returning_plan = if returning.is_empty() {
                None
            } else {
                Some(crate::returning::ReturningPlan::compile(
                    &definition,
                    returning,
                    b,
                )?)
            };
            let mut returned_rows = Vec::new();
            let mut output_bytes = 0usize;
            let mut matched = RelationBuilder::with_cancellation(spill, b.cancellation_token())?;
            for old in mutation_rows(before, &definition, table, where_clause, b)? {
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
                if let Some(check) = &mut guard {
                    check.observe()?;
                }
                let mut keys = Vec::with_capacity(order_by.len() + 1);
                for order in order_by {
                    let value = eval_expr_bound(&order.expr, &scope, None, b)?;
                    keys.push(
                        crate::eval::expression_collation(&order.expr, &scope).normalize(value),
                    );
                }
                keys.push(number(rid));
                matched.push(&keys)?;
            }
            let versioning = tx.versioning()?;
            let mut writer = tx
                .state
                .catalog
                .triggers
                .is_empty()
                .then(|| RowWriter::new(&tx.state.catalog, &definition, tid, versioning));
            if let Some(check) = &mut guard {
                check.finish()?;
            }
            let chosen = mutation_order(matched, order_by)?;
            for record in chosen.iter()?.skip(offset).take(limit) {
                let (rid, old) = mutation_record(before, tid, &record?, order_by.len())?;
                let before_trigger = crate::exec::matching_triggers(
                    &tx.state.catalog,
                    table,
                    TriggerTiming::Before,
                    TriggerEvent::Delete,
                    None,
                );
                disk_fire_triggers(
                    tx,
                    &before_trigger,
                    &definition.columns,
                    Some(&old),
                    None,
                    b,
                    options,
                    spill,
                    depth,
                )?;
                if let Some(plan) = &returning_plan {
                    plan.evaluate(&definition, &old, b, &mut returned_rows, &mut output_bytes)?;
                }
                if let Some(writer) = &mut writer {
                    writer.change(&mut tx.rows, RowId(rid), Some(&old), None, 0)?;
                } else {
                    remove_row(tx, tid, RowId(rid))?;
                }
                let after_trigger = crate::exec::matching_triggers(
                    &tx.state.catalog,
                    table,
                    TriggerTiming::After,
                    TriggerEvent::Delete,
                    None,
                );
                disk_fire_triggers(
                    tx,
                    &after_trigger,
                    &definition.columns,
                    Some(&old),
                    None,
                    b,
                    options,
                    spill,
                    depth,
                )?;
                count += 1;
            }
            if let Some(writer) = writer {
                writer.finish(&mut tx.rows)?;
            }
            if let Some(plan) = returning_plan {
                QueryResult::Select {
                    columns: plan.columns,
                    rows: returned_rows,
                }
            } else {
                QueryResult::Command {
                    tag: "DELETE".into(),
                    affected: count,
                }
            }
        }
        Statement::CreateTableAs {
            name,
            if_not_exists,
            query,
            ..
        } => {
            return create_table_as_disk(
                tx,
                before,
                name,
                *if_not_exists,
                query,
                b,
                options,
                spill,
            );
        }
        Statement::Analyze { table } => {
            return analyze_disk(tx, table.as_deref(), b);
        }
        _ => return schema_change(tx, before, s, b, options, spill),
    };
    if !plain_insert(s) || !before.state.catalog.triggers.is_empty() {
        cascade(tx, before, b, options, spill)?;
    }
    Ok(result)
}

// Without triggers, plain inserts cannot remove or change an existing parent.
fn plain_insert(s: &Statement) -> bool {
    matches!(
        s,
        Statement::Insert {
            or_conflict: None,
            on_conflict: None,
            ..
        } | Statement::InsertSelect {
            or_conflict: None,
            on_conflict: None,
            ..
        }
    )
}

fn analyze_disk(
    tx: &mut Transaction,
    table: Option<&str>,
    b: &Bindings<'_>,
) -> crate::Result<QueryResult> {
    let targets = crate::stats::analyze_targets(&tx.state.catalog, table).map_err(sql_error)?;
    let mut computed = Vec::with_capacity(targets.len());
    let versioned = tx.versioned;
    let sequence = tx.rows.sequence();
    for key in targets {
        let definition = tx
            .state
            .catalog
            .tables
            .get(&key)
            .ok_or_else(|| sql_error(format!("no such table: {key}")))?;
        let tid = table_id(&tx.state, &key)?;
        let definitions = super::plan::index_definitions(&tx.state.catalog, definition);
        let mut specs: Vec<(String, usize, crate::ast::Collation)> = Vec::new();
        for info in &definitions {
            for key in &info.keys {
                if let crate::ast::Expr::Column { name, .. } = &key.expr {
                    if let Some(position) = definition.column_index(name) {
                        let lower = name.to_ascii_lowercase();
                        if !specs.iter().any(|(existing, _, _)| *existing == lower) {
                            specs.push((lower, position, key.collation));
                        }
                    }
                }
            }
        }
        let mut sketches: std::collections::BTreeMap<String, crate::stats::ColumnSketch> = specs
            .iter()
            .map(|(name, _, _)| (name.clone(), crate::stats::ColumnSketch::new()))
            .collect();
        let (lo, hi) = row_bounds(tid);
        let mut rows = 0u64;
        let mut scratch = Row::new();
        for item in tx.rows.scan_transient(Some(lo), Some(hi)) {
            b.step(1)?;
            let (_, value) = item.map_err(sql_error)?;
            let payload = if versioned {
                match versions::visible_payload(&value, sequence)? {
                    Some(payload) => payload,
                    None => continue,
                }
            } else {
                value.as_slice()
            };
            rows = rows
                .checked_add(1)
                .ok_or_else(|| sql_error("table row count overflow"))?;
            if !specs.is_empty() {
                decode_row_into(payload, &mut scratch).map_err(sql_error)?;
                for (name, position, collation) in &specs {
                    if let Some(value) = scratch.get(*position).filter(|value| !value.is_null()) {
                        sketches
                            .get_mut(name.as_str())
                            .expect("column sketch initialized")
                            .add(collation.normalize(value.clone()));
                    }
                }
            }
        }
        let mut columns = std::collections::BTreeMap::new();
        for (name, sketch) in sketches {
            columns.insert(name, sketch.finish());
        }
        let mut stats = crate::stats::TableStats {
            rows,
            indexes: std::collections::BTreeMap::new(),
            columns,
        };
        for (index, info) in definitions.iter().enumerate() {
            if info.keys.is_empty() {
                continue;
            }
            let stat_key = crate::stats::index_key(info.name.as_deref(), &info.columns);
            let expected_len = 3 + info.keys.len() + 1;
            let table_key = number(tid.0);
            let index_key = number(index as u64);
            let start = vec![Value::Integer(INDEX), table_key.clone(), index_key.clone()];
            let end = vec![
                Value::Integer(INDEX),
                table_key.clone(),
                number(index as u64 + 1),
            ];
            let mut entries = 0u64;
            let mut present = vec![0u64; info.keys.len()];
            let mut distinct = vec![0u64; info.keys.len()];
            let mut last: Vec<Option<Vec<Value>>> = vec![None; info.keys.len()];
            for item in tx.rows.scan_transient(Some(start), Some(end)) {
                b.step(1)?;
                let (entry_key, value) = item.map_err(sql_error)?;
                if entry_key.len() < 3
                    || entry_key[0] != Value::Integer(INDEX)
                    || entry_key[1] != table_key
                    || entry_key[2] != index_key
                {
                    break;
                }
                if entry_key.len() != expected_len {
                    return Err(sql_error("invalid disk index key"));
                }
                if versioned && !versions::index_live(&value, true, sequence)? {
                    continue;
                }
                entries = entries
                    .checked_add(1)
                    .ok_or_else(|| sql_error("index statistics overflow"))?;
                let components = &entry_key[3..entry_key.len() - 1];
                for prefix in 1..=info.keys.len() {
                    if components[..prefix].iter().any(Value::is_null) {
                        continue;
                    }
                    present[prefix - 1] = present[prefix - 1]
                        .checked_add(1)
                        .ok_or_else(|| sql_error("index statistics overflow"))?;
                    let tuple = components[..prefix].to_vec();
                    if last[prefix - 1].as_ref() != Some(&tuple) {
                        distinct[prefix - 1] = distinct[prefix - 1]
                            .checked_add(1)
                            .ok_or_else(|| sql_error("index statistics overflow"))?;
                        last[prefix - 1] = Some(tuple);
                    }
                }
            }
            let prefixes = present
                .into_iter()
                .zip(distinct)
                .map(|(present, distinct)| crate::stats::PrefixStats { present, distinct })
                .collect();
            stats
                .indexes
                .insert(stat_key, crate::stats::IndexStats { entries, prefixes });
        }
        computed.push((key, stats));
    }
    let known: std::collections::BTreeSet<String> =
        tx.state.catalog.tables.keys().cloned().collect();
    tx.state.catalog.stats.retain(|key, _| known.contains(key));
    for (key, stats) in computed {
        tx.state.catalog.stats.insert(key, stats);
    }
    super::write_batch::sync_stats(&tx.state.catalog, &mut tx.state.metadata);
    Ok(QueryResult::command("ANALYZE"))
}

#[allow(clippy::too_many_arguments)]
fn create_table_as_disk(
    tx: &mut Transaction,
    before: &Snapshot,
    name: &str,
    if_not_exists: bool,
    query: &Statement,
    b: &Bindings<'_>,
    options: &Options,
    spill: Config,
) -> crate::Result<QueryResult> {
    let key = Catalog::bare_table_name(name);
    if tx.state.catalog.tables.contains_key(&key) {
        if if_not_exists {
            return Ok(QueryResult::command("CREATE TABLE"));
        }
        return Err(sql_error(format!("table '{name}' already exists")));
    }
    if tx.state.catalog.views.contains_key(&key) {
        return Err(sql_error(format!("view '{name}' already exists")));
    }
    if !crate::query::is_read(query) {
        return Err(sql_error("CREATE TABLE AS requires a read query"));
    }
    let disk_query::Output {
        columns,
        rows: relation_rows,
    } = disk_query::relation(before, query, b, options.query_limits, spill)?;
    if columns.is_empty() {
        return Err(sql_error("CREATE TABLE AS needs at least one column"));
    }
    let mut seen = std::collections::HashSet::new();
    let mut names = Vec::with_capacity(columns.len());
    for column in &columns {
        let lower = column.to_ascii_lowercase();
        if lower.is_empty() {
            return Err(sql_error("column name cannot be empty"));
        }
        if !seen.insert(lower.clone()) {
            return Err(sql_error(format!("duplicate column name: {column}")));
        }
        names.push(lower);
    }
    let mut types = crate::exec::ctas_static_types(&before.state.catalog, query, b, columns.len())
        .unwrap_or_else(|| vec![None; columns.len()]);
    let infer = types.iter().any(Option::is_none);
    let mut bytes = 0usize;
    let mut charge = |count: usize, row: &Row| -> crate::Result<()> {
        b.step(1)?;
        b.execution_limits()
            .check_rows(count.saturating_add(1), "output")?;
        b.execution_limits()
            .charge_bytes(&mut bytes, crate::query::batch::row_bytes(row), "output")
    };
    if infer {
        // Replay the completed result, never the SQL. This also preserves
        // volatile expression values and keeps only one type per column.
        let mut inferred = vec![crate::exec::InferredType::default(); columns.len()];
        for (count, item) in relation_rows.iter()?.enumerate() {
            let row = item?;
            charge(count, &row)?;
            for (state, value) in inferred.iter_mut().zip(&row) {
                state.observe(value);
            }
        }
        for (ty, state) in types.iter_mut().zip(inferred) {
            if ty.is_none() {
                *ty = state.finish();
            }
        }
    }
    let types = types
        .into_iter()
        .map(|ty| ty.unwrap_or(crate::value::DataType::Text))
        .collect::<Vec<_>>();
    let defs: Vec<ColumnDef> = names
        .iter()
        .zip(types.iter())
        .map(|(name, data_type)| ColumnDef {
            name: name.clone(),
            data_type: *data_type,
            not_null: false,
            primary_key: false,
            unique: false,
            default: None,
            autoincrement: false,
            collation: None,
            hidden: false,
        })
        .collect();
    let tid = TableId(tx.allocate_table()?);
    let mut column_ids = Vec::with_capacity(defs.len());
    for _ in &defs {
        column_ids.push(ColumnId(tx.allocate_column()?));
    }
    let mut table = Table {
        name: key.clone(),
        columns: defs,
        rows: Vec::new(),
        indexes: std::collections::BTreeMap::new(),
    };
    table.rebuild_indexes()?;
    tx.state.catalog.tables.insert(key.clone(), table);
    tx.state.identities.insert(
        key.clone(),
        Identity {
            id: tid,
            columns: column_ids,
            rows: Vec::new(),
        },
    );
    // A fresh CTAS table has no indexes. All existing index numbers and
    // keys are unchanged, so only the new table's DATA range needs writes.
    let mut batch = PageBatch::default();
    let versioning = tx.versioning()?;
    for (count, item) in relation_rows.iter()?.enumerate() {
        let mut row = item?;
        if !infer {
            charge(count, &row)?;
        } else {
            b.step(0)?;
        }
        for (value, ty) in row.iter_mut().zip(&types) {
            *value = value.coerce_to(*ty)?;
        }
        let rid = RowId(tx.allocate_row()?);
        let key = row_key(tid, rid);
        let encoded = encode_row(&row, options.pager_options.max_value_bytes)?;
        let value = write_value(&mut tx.rows, &key, Some(encoded.as_slice()), versioning)?
            .ok_or_else(|| sql_error("disk row version disappeared"))?;
        batch.put(&mut tx.rows, key, value).map_err(sql_error)?;
    }
    batch.flush(&mut tx.rows).map_err(sql_error)?;
    tx.state.schema_version = tx
        .state
        .schema_version
        .checked_add(1)
        .ok_or_else(|| sql_error("schema version exhausted"))?;
    super::write_batch::sync_views(&tx.state.catalog, &mut tx.state.metadata).map_err(sql_error)?;
    super::write_batch::sync_triggers(&tx.state.catalog, &mut tx.state.metadata)
        .map_err(sql_error)?;
    super::write_batch::sync_attached(&tx.state.catalog, &mut tx.state.metadata)
        .map_err(sql_error)?;
    // execute_bound validates the new schema and rows before publication.
    Ok(QueryResult::command("CREATE TABLE"))
}

fn statement_is_temporary(catalog: &Catalog, statement: &Statement) -> bool {
    match statement {
        Statement::CreateTable {
            name, temporary, ..
        }
        | Statement::CreateConstrainedTable {
            name, temporary, ..
        }
        | Statement::CreateTableAs {
            name, temporary, ..
        } => *temporary || Catalog::temp_qualified(name).is_some(),
        Statement::DropTable { name, .. } | Statement::AlterTable { name, .. } => {
            let key = name.to_ascii_lowercase();
            Catalog::temp_qualified(&key).is_some()
                || (Catalog::main_qualified(&key).is_none()
                    && catalog
                        .temp
                        .tables
                        .contains_key(&Catalog::bare_table_name(&key)))
        }
        Statement::CreateIndex { table, .. } => {
            let key = table.to_ascii_lowercase();
            Catalog::temp_qualified(&key).is_some()
                || (Catalog::main_qualified(&key).is_none()
                    && catalog
                        .temp
                        .tables
                        .contains_key(&Catalog::bare_table_name(&key)))
        }
        Statement::DropIndex { name, table, .. } => {
            if let Some(table) = table {
                let key = table.to_ascii_lowercase();
                Catalog::temp_qualified(&key).is_some()
                    || (Catalog::main_qualified(&key).is_none()
                        && catalog
                            .temp
                            .tables
                            .contains_key(&Catalog::bare_table_name(&key)))
            } else {
                let key = name.to_ascii_lowercase();
                catalog.temp.tables.values().any(|table| {
                    table
                        .indexes
                        .keys()
                        .any(|index| index.eq_ignore_ascii_case(&key))
                })
            }
        }
        Statement::Insert { table, .. }
        | Statement::InsertSelect { table, .. }
        | Statement::Update { table, .. }
        | Statement::Delete { table, .. } => {
            let key = table.to_ascii_lowercase();
            Catalog::temp_qualified(&key).is_some()
                || (Catalog::main_qualified(&key).is_none()
                    && catalog
                        .temp
                        .tables
                        .contains_key(&Catalog::bare_table_name(&key)))
        }
        _ => false,
    }
}

fn execute_temporary(
    tx: &mut Transaction,
    statement: &Statement,
    b: &Bindings<'_>,
    options: &Options,
) -> crate::Result<QueryResult> {
    // Only the connection-local destination is resident. Read SELECTs,
    // UPDATE sources and subqueries through the original disk bindings,
    // which also preserve lexical CTEs and statement-start visibility.
    let mut working = tx.state.catalog.clone();
    let result = crate::exec::execute_stmt_bound(&mut working, statement, b, options.query_limits);
    if result.is_ok() || b.partial_statement() {
        tx.state.catalog.temp = working.temp;
    }
    result
}

fn labeled_scope(table: &Table, row: &Row, label: &str) -> crate::eval::Scope {
    let mut scope = crate::validate::table_scope(table, label);
    for (entry, value) in scope.entries.iter_mut().zip(row) {
        entry.2 = value.clone();
    }
    scope
}

#[allow(clippy::too_many_arguments)]
fn disk_fire_triggers(
    tx: &mut Transaction,
    triggers: &[crate::catalog::TriggerDef],
    columns: &[crate::ast::ColumnDef],
    old: Option<&Row>,
    new: Option<&Row>,
    b: &Bindings<'_>,
    options: &Options,
    spill: Config,
    depth: usize,
) -> crate::Result<()> {
    if triggers.is_empty() {
        return Ok(());
    }
    if depth >= 64 {
        return Err(sql_error("trigger recursion depth exceeded"));
    }
    for trigger in triggers {
        let scope = crate::exec::trigger_scope(columns, old, new);
        if let Some(when) = &trigger.when {
            crate::validate::expression(when, &scope, false, b)?;
            if !sql_truthy(&eval_expr_bound(when, &scope, None, b)?)? {
                continue;
            }
        }
        for statement in &trigger.body {
            let snap = view(tx, options, spill);
            crate::query::with_catalog(&snap.state.catalog, b, options.query_limits, |bound| {
                crate::query::with_outer(bound, Some(&scope), false, |outer_bound| {
                    disk_query::with_statement(
                        &snap,
                        statement,
                        outer_bound,
                        options.query_limits,
                        spill,
                        |body, bb| mutate(tx, &snap, body, bb, options, spill, depth + 1, None),
                    )
                })
            })?;
        }
    }
    Ok(())
}

fn view_scope_row(label: &str, columns: &[ColumnDef], row: &Row) -> crate::eval::Scope {
    let names = crate::exec::column_names(label, columns);
    crate::exec::scope_from_row(&names, row)
}

fn ordered_view_rows(
    mut matched: Vec<(Vec<Value>, Row)>,
    order_by: &[OrderBy],
    offset: usize,
    limit: usize,
) -> Vec<Row> {
    if !order_by.is_empty() {
        matched.sort_by(|a, b| {
            for (i, order) in order_by.iter().enumerate() {
                let cmp = a.0[i].cmp(&b.0[i]);
                if cmp != std::cmp::Ordering::Equal {
                    return if order.desc { cmp.reverse() } else { cmp };
                }
            }
            std::cmp::Ordering::Equal
        });
    }
    matched
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|(_, row)| row)
        .collect()
}

fn view_result(
    tag: &str,
    plan: Option<crate::returning::ReturningPlan<'_>>,
    rows: Vec<Row>,
    affected: usize,
) -> QueryResult {
    if let Some(plan) = plan {
        QueryResult::Select {
            columns: plan.columns,
            rows,
        }
    } else {
        QueryResult::Command {
            tag: tag.to_string(),
            affected,
        }
    }
}

fn view_requires_trigger(
    tx: &Transaction,
    view: &crate::catalog::ViewDef,
    event: &TriggerEvent,
) -> crate::Result<()> {
    if crate::exec::view_has_instead_trigger(&tx.state.catalog, &view.name, event) {
        Ok(())
    } else {
        Err(sql_error(format!(
            "cannot modify view '{}' because it is a view",
            view.name
        )))
    }
}

#[allow(clippy::too_many_arguments)]
fn mutate_view(
    tx: &mut Transaction,
    before: &Snapshot,
    s: &Statement,
    view: &crate::catalog::ViewDef,
    b: &Bindings<'_>,
    options: &Options,
    spill: Config,
    depth: usize,
) -> crate::Result<QueryResult> {
    if depth >= 64 {
        let recurse = match s {
            Statement::Insert { .. } | Statement::InsertSelect { .. } => {
                crate::exec::view_has_instead_trigger(
                    &tx.state.catalog,
                    &view.name,
                    &TriggerEvent::Insert,
                )
            }
            Statement::Update { .. } => crate::exec::view_has_instead_trigger(
                &tx.state.catalog,
                &view.name,
                &TriggerEvent::Update(Vec::new()),
            ),
            Statement::Delete { .. } => crate::exec::view_has_instead_trigger(
                &tx.state.catalog,
                &view.name,
                &TriggerEvent::Delete,
            ),
            _ => false,
        };
        if recurse {
            return Err(sql_error("trigger recursion depth exceeded"));
        }
    }
    let view_columns = crate::exec::view_columns(&tx.state.catalog, view, b)?;
    let table = crate::exec::view_table(view, view_columns.clone());
    match s {
        Statement::Insert { .. } => {
            view_insert(tx, s, view, &view_columns, &table, b, options, spill, depth)
        }
        Statement::InsertSelect { .. } => view_insert_select(
            tx,
            before,
            s,
            view,
            &view_columns,
            &table,
            b,
            options,
            spill,
            depth,
        ),
        Statement::Update { .. } => view_update(
            tx,
            before,
            s,
            view,
            &view_columns,
            &table,
            b,
            options,
            spill,
            depth,
        ),
        Statement::Delete { .. } => view_delete(
            tx,
            before,
            s,
            view,
            &view_columns,
            &table,
            b,
            options,
            spill,
            depth,
        ),
        _ => Err(sql_error("view DML requires INSERT, UPDATE or DELETE")),
    }
}

#[allow(clippy::too_many_arguments)]
fn view_insert(
    tx: &mut Transaction,
    s: &Statement,
    view: &crate::catalog::ViewDef,
    view_columns: &[ColumnDef],
    table: &Table,
    b: &Bindings<'_>,
    options: &Options,
    spill: Config,
    depth: usize,
) -> crate::Result<QueryResult> {
    let Statement::Insert {
        columns,
        rows,
        or_conflict,
        on_conflict,
        returning,
        ..
    } = s
    else {
        return Err(sql_error("view DML requires INSERT, UPDATE or DELETE"));
    };
    if or_conflict.is_some() || on_conflict.is_some() {
        return Err(sql_error("conflict clauses are not supported on views"));
    }
    view_requires_trigger(tx, view, &TriggerEvent::Insert)?;
    let positions = crate::exec::view_column_positions(view_columns, columns)?;
    let returning_plan = if returning.is_empty() {
        None
    } else {
        Some(crate::returning::ReturningPlan::compile(
            table, returning, b,
        )?)
    };
    let triggers = crate::exec::matching_view_triggers(
        &tx.state.catalog,
        &view.name,
        TriggerEvent::Insert,
        None,
    );
    let mut returned_rows = Vec::new();
    let mut output_bytes = 0usize;
    let mut affected = 0usize;
    for exprs in rows {
        b.step(1)?;
        if exprs.len() != positions.len() {
            return Err(sql_error(format!(
                "INSERT has {} values but {} columns",
                exprs.len(),
                positions.len()
            )));
        }
        let mut row = vec![Value::Null; view_columns.len()];
        for (expr, &position) in exprs.iter().zip(positions.iter()) {
            let empty = crate::eval::Scope::default();
            crate::validate::expression(expr, &empty, false, b)?;
            row[position] = eval_expr_bound(expr, &empty, None, b)?;
        }
        disk_fire_triggers(
            tx,
            &triggers,
            view_columns,
            None,
            Some(&row),
            b,
            options,
            spill,
            depth,
        )?;
        if let Some(plan) = &returning_plan {
            plan.evaluate(table, &row, b, &mut returned_rows, &mut output_bytes)?;
        }
        affected += 1;
    }
    Ok(view_result(
        "INSERT",
        returning_plan,
        returned_rows,
        affected,
    ))
}

#[allow(clippy::too_many_arguments)]
fn view_insert_select(
    tx: &mut Transaction,
    before: &Snapshot,
    s: &Statement,
    view: &crate::catalog::ViewDef,
    view_columns: &[ColumnDef],
    table: &Table,
    b: &Bindings<'_>,
    options: &Options,
    spill: Config,
    depth: usize,
) -> crate::Result<QueryResult> {
    let Statement::InsertSelect {
        columns,
        query,
        or_conflict,
        on_conflict,
        returning,
        ..
    } = s
    else {
        return Err(sql_error("view DML requires INSERT, UPDATE or DELETE"));
    };
    if or_conflict.is_some() || on_conflict.is_some() {
        return Err(sql_error("conflict clauses are not supported on views"));
    }
    view_requires_trigger(tx, view, &TriggerEvent::Insert)?;
    let positions = crate::exec::view_column_positions(view_columns, columns)?;
    let source = disk_query::relation(before, query, b, options.query_limits, spill)?;
    if source.columns.len() != positions.len() {
        return Err(sql_error(
            "INSERT query width does not match target columns",
        ));
    }
    let returning_plan = if returning.is_empty() {
        None
    } else {
        Some(crate::returning::ReturningPlan::compile(
            table, returning, b,
        )?)
    };
    let triggers = crate::exec::matching_view_triggers(
        &tx.state.catalog,
        &view.name,
        TriggerEvent::Insert,
        None,
    );
    let mut returned_rows = Vec::new();
    let mut output_bytes = 0usize;
    let mut affected = 0usize;
    for item in source.rows.iter()? {
        b.step(1)?;
        let source_row = item?;
        let mut row = vec![Value::Null; view_columns.len()];
        for (&position, value) in positions.iter().zip(source_row) {
            row[position] = value;
        }
        disk_fire_triggers(
            tx,
            &triggers,
            view_columns,
            None,
            Some(&row),
            b,
            options,
            spill,
            depth,
        )?;
        if let Some(plan) = &returning_plan {
            plan.evaluate(table, &row, b, &mut returned_rows, &mut output_bytes)?;
        }
        affected += 1;
    }
    Ok(view_result(
        "INSERT",
        returning_plan,
        returned_rows,
        affected,
    ))
}

#[allow(clippy::too_many_arguments)]
fn view_update(
    tx: &mut Transaction,
    before: &Snapshot,
    s: &Statement,
    view: &crate::catalog::ViewDef,
    view_columns: &[ColumnDef],
    table: &Table,
    b: &Bindings<'_>,
    options: &Options,
    spill: Config,
    depth: usize,
) -> crate::Result<QueryResult> {
    let Statement::Update {
        alias,
        assignments,
        from,
        where_clause,
        order_by,
        limit,
        offset,
        returning,
        ..
    } = s
    else {
        return Err(sql_error("view DML requires INSERT, UPDATE or DELETE"));
    };
    if from.is_some() {
        return Err(sql_error("UPDATE ... FROM is not supported on views"));
    }
    view_requires_trigger(tx, view, &TriggerEvent::Update(Vec::new()))?;
    let label = alias.clone().unwrap_or_else(|| view.name.clone());
    let mut resolved = Vec::with_capacity(assignments.len());
    for (name, expr) in assignments {
        let position = view_columns
            .iter()
            .position(|column| column.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| sql_error(format!("no such column: {name}")))?;
        if resolved.iter().any(|(existing, _)| *existing == position) {
            return Err(sql_error("duplicate UPDATE column"));
        }
        resolved.push((position, expr));
    }
    let binding = crate::validate::table_scope(table, &label);
    if let Some(expr) = where_clause {
        crate::validate::expression(expr, &binding, false, b)?;
    }
    for order in order_by {
        crate::validate::expression(&order.expr, &binding, false, b)?;
    }
    for (_, expr) in &resolved {
        crate::validate::expression(expr, &binding, false, b)?;
    }
    let (offset, limit) = mutation_slice(limit, offset, b)?;
    let select = crate::exec::view_select_statement(view);
    let rows = disk_query::relation(before, &select, b, options.query_limits, spill)?;
    let mut matched = Vec::new();
    for item in rows.rows.iter()? {
        b.step(1)?;
        let row = item?;
        let scope = view_scope_row(&label, view_columns, &row);
        let keep = match where_clause {
            Some(expr) => sql_truthy(&eval_expr_bound(expr, &scope, None, b)?)?,
            None => true,
        };
        if !keep {
            continue;
        }
        let mut keys = Vec::with_capacity(order_by.len());
        for order in order_by {
            let value = eval_expr_bound(&order.expr, &scope, None, b)?;
            keys.push(crate::eval::expression_collation(&order.expr, &scope).normalize(value));
        }
        matched.push((keys, row));
    }
    let chosen = ordered_view_rows(matched, order_by, offset, limit);
    let returning_plan = if returning.is_empty() {
        None
    } else {
        Some(crate::returning::ReturningPlan::compile(
            table, returning, b,
        )?)
    };
    let mut returned_rows = Vec::new();
    let mut output_bytes = 0usize;
    let mut affected = 0usize;
    for old_row in &chosen {
        b.step(1)?;
        let scope = view_scope_row(&label, view_columns, old_row);
        let mut new_row = old_row.clone();
        for (position, expr) in &resolved {
            new_row[*position] = eval_expr_bound(expr, &scope, None, b)?;
        }
        let changed: Vec<String> = resolved
            .iter()
            .filter(|(position, _)| old_row[*position] != new_row[*position])
            .map(|(position, _)| view_columns[*position].name.clone())
            .collect();
        let triggers = crate::exec::matching_view_triggers(
            &tx.state.catalog,
            &view.name,
            TriggerEvent::Update(Vec::new()),
            Some(&changed),
        );
        disk_fire_triggers(
            tx,
            &triggers,
            view_columns,
            Some(old_row),
            Some(&new_row),
            b,
            options,
            spill,
            depth,
        )?;
        if let Some(plan) = &returning_plan {
            plan.evaluate(table, &new_row, b, &mut returned_rows, &mut output_bytes)?;
        }
        affected += 1;
    }
    Ok(view_result(
        "UPDATE",
        returning_plan,
        returned_rows,
        affected,
    ))
}

#[allow(clippy::too_many_arguments)]
fn view_delete(
    tx: &mut Transaction,
    before: &Snapshot,
    s: &Statement,
    view: &crate::catalog::ViewDef,
    view_columns: &[ColumnDef],
    table: &Table,
    b: &Bindings<'_>,
    options: &Options,
    spill: Config,
    depth: usize,
) -> crate::Result<QueryResult> {
    let Statement::Delete {
        where_clause,
        order_by,
        limit,
        offset,
        returning,
        ..
    } = s
    else {
        return Err(sql_error("view DML requires INSERT, UPDATE or DELETE"));
    };
    view_requires_trigger(tx, view, &TriggerEvent::Delete)?;
    let binding = crate::validate::table_scope(table, &view.name);
    if let Some(expr) = where_clause {
        crate::validate::expression(expr, &binding, false, b)?;
    }
    for order in order_by {
        crate::validate::expression(&order.expr, &binding, false, b)?;
    }
    let (offset, limit) = mutation_slice(limit, offset, b)?;
    let select = crate::exec::view_select_statement(view);
    let rows = disk_query::relation(before, &select, b, options.query_limits, spill)?;
    let mut matched = Vec::new();
    for item in rows.rows.iter()? {
        b.step(1)?;
        let row = item?;
        let scope = view_scope_row(&view.name, view_columns, &row);
        let keep = match where_clause {
            Some(expr) => sql_truthy(&eval_expr_bound(expr, &scope, None, b)?)?,
            None => true,
        };
        if !keep {
            continue;
        }
        let mut keys = Vec::with_capacity(order_by.len());
        for order in order_by {
            let value = eval_expr_bound(&order.expr, &scope, None, b)?;
            keys.push(crate::eval::expression_collation(&order.expr, &scope).normalize(value));
        }
        matched.push((keys, row));
    }
    let chosen = ordered_view_rows(matched, order_by, offset, limit);
    let returning_plan = if returning.is_empty() {
        None
    } else {
        Some(crate::returning::ReturningPlan::compile(
            table, returning, b,
        )?)
    };
    let triggers = crate::exec::matching_view_triggers(
        &tx.state.catalog,
        &view.name,
        TriggerEvent::Delete,
        None,
    );
    let mut returned_rows = Vec::new();
    let mut output_bytes = 0usize;
    let mut affected = 0usize;
    for old_row in &chosen {
        b.step(1)?;
        disk_fire_triggers(
            tx,
            &triggers,
            view_columns,
            Some(old_row),
            None,
            b,
            options,
            spill,
            depth,
        )?;
        if let Some(plan) = &returning_plan {
            plan.evaluate(table, old_row, b, &mut returned_rows, &mut output_bytes)?;
        }
        affected += 1;
    }
    Ok(view_result(
        "DELETE",
        returning_plan,
        returned_rows,
        affected,
    ))
}

#[allow(clippy::too_many_arguments)]
fn mutate_attached(
    tx: &mut Transaction,
    before: &Snapshot,
    s: &Statement,
    table: &str,
    b: &Bindings<'_>,
    options: &Options,
    spill: Config,
    depth: usize,
) -> crate::Result<QueryResult> {
    tx.state.catalog.ensure_writable(table)?;
    let key = table.to_ascii_lowercase();
    let (schema, name) = key
        .split_once('.')
        .ok_or_else(|| sql_error(format!("no such table: {table}")))?;
    let mut sub = tx
        .state
        .catalog
        .attached
        .remove(schema)
        .ok_or_else(|| sql_error(format!("no such table: {table}")))?;
    let rewritten = match s {
        Statement::InsertSelect {
            columns,
            query,
            or_conflict,
            on_conflict,
            returning,
            ..
        } => {
            let source = disk_query::relation(before, query, b, options.query_limits, spill)?;
            let mut rows: Vec<Vec<crate::ast::Expr>> = Vec::new();
            for row in source.rows.iter()? {
                rows.push(row?.into_iter().map(crate::ast::Expr::Literal).collect());
            }
            Statement::Insert {
                table: name.to_string(),
                columns: columns.clone(),
                rows,
                or_conflict: *or_conflict,
                on_conflict: on_conflict.clone(),
                returning: returning.clone(),
            }
        }
        Statement::Insert {
            table: _,
            columns,
            rows,
            or_conflict,
            on_conflict,
            returning,
        } => Statement::Insert {
            table: name.to_string(),
            columns: columns.clone(),
            rows: rows.clone(),
            or_conflict: *or_conflict,
            on_conflict: on_conflict.clone(),
            returning: returning.clone(),
        },
        Statement::Update {
            alias,
            assignments,
            from,
            where_clause,
            order_by,
            limit,
            offset,
            returning,
            ..
        } => Statement::Update {
            table: name.to_string(),
            alias: alias.clone(),
            assignments: assignments.clone(),
            from: from.clone(),
            where_clause: where_clause.clone(),
            order_by: order_by.clone(),
            limit: limit.clone(),
            offset: offset.clone(),
            returning: returning.clone(),
        },
        Statement::Delete {
            where_clause,
            order_by,
            limit,
            offset,
            returning,
            ..
        } => Statement::Delete {
            table: name.to_string(),
            where_clause: where_clause.clone(),
            order_by: order_by.clone(),
            limit: limit.clone(),
            offset: offset.clone(),
            returning: returning.clone(),
        },
        _ => return Err(sql_error("unsupported statement on attached table")),
    };
    let _ = depth;
    let result =
        crate::exec::execute_stmt_bound(&mut sub, &rewritten, b, crate::QueryLimits::default());
    let partial = b.partial_statement();
    tx.state.catalog.attached.insert(schema.to_string(), sub);
    if result.is_ok() || (partial && !b.rollback_transaction()) {
        super::write_batch::sync_views(&tx.state.catalog, &mut tx.state.metadata)
            .map_err(sql_error)?;
        super::write_batch::sync_attached(&tx.state.catalog, &mut tx.state.metadata)
            .map_err(sql_error)?;
    }
    result
}

fn schema_change(
    tx: &mut Transaction,
    before: &Snapshot,
    s: &Statement,
    b: &Bindings<'_>,
    options: &Options,
    spill: Config,
) -> crate::Result<QueryResult> {
    let old = &before.state.catalog;
    if matches!(s, Statement::Pragma { .. }) {
        let result =
            crate::exec::execute_stmt_bound(&mut tx.state.catalog, s, b, options.query_limits)?;
        super::write_batch::sync_user_version(&tx.state.catalog, &mut tx.state.metadata);
        return Ok(result);
    }
    let result =
        crate::exec::execute_stmt_bound(&mut tx.state.catalog, s, b, options.query_limits)?;
    super::write_batch::sync_stats(&tx.state.catalog, &mut tx.state.metadata);
    // Update only schema identities; data IDs are never kept in an in-memory vector.
    match s {
        Statement::CreateTable { name, .. } | Statement::CreateConstrainedTable { name, .. } => {
            let name = Catalog::bare_table_name(name);
            if !tx.state.identities.contains_key(&name) {
                let tid = TableId(tx.allocate_table()?);
                let mut ids = Vec::new();
                let columns = tx.state.catalog.tables[&name].columns.len();
                for _ in 0..columns {
                    ids.push(ColumnId(tx.allocate_column()?))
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
            let name = Catalog::bare_table_name(name);
            tx.state.metadata.remove(&format!("autoinc:{name}"));
            if let Some(ids) = tx.state.identities.remove(&name) {
                let (lo, hi) = row_bounds(ids.id);
                let mut batch = PageBatch::default();
                delete_range(&mut tx.rows, &mut batch, lo, hi, b)?;
                batch.flush(&mut tx.rows).map_err(sql_error)?;
            }
        }
        Statement::AlterTable { name, action } => {
            let name = Catalog::bare_table_name(name);
            match action {
                AlterTableAction::RenameTo(new) => {
                    let ids = tx
                        .state
                        .identities
                        .remove(&name)
                        .ok_or_else(|| sql_error("missing identity"))?;
                    if let Some(counter) = tx.state.metadata.remove(&format!("autoinc:{name}")) {
                        tx.state
                            .metadata
                            .insert(format!("autoinc:{}", new.to_ascii_lowercase()), counter);
                    }
                    tx.state.identities.insert(new.to_ascii_lowercase(), ids);
                }
                AlterTableAction::RenameColumn { .. }
                | AlterTableAction::AddConstraint(_)
                | AlterTableAction::DropConstraint(_) => {}
                AlterTableAction::AddColumn(_) | AlterTableAction::AddConstrainedColumn { .. } => {
                    let cid = ColumnId(tx.allocate_column()?);
                    tx.state
                        .identities
                        .get_mut(&name)
                        .unwrap()
                        .columns
                        .push(cid);
                    let definition = tx
                        .state
                        .catalog
                        .tables
                        .get(&name)
                        .ok_or_else(|| sql_error(format!("no such table: {name}")))?
                        .clone();
                    let value = definition
                        .columns
                        .last()
                        .unwrap()
                        .default
                        .clone()
                        .unwrap_or(Value::Null);
                    let tid = table_id(&tx.state, &name)?;
                    let versioning = tx.versioning()?;
                    let mut batch = PageBatch::default();
                    for row in before.scan_main(&name)? {
                        b.step(1)?;
                        let (rid, mut row) = row?;
                        row.push(value.clone());
                        let key = row_key(tid, RowId(rid));
                        let encoded = encode_row(&row, options.pager_options.max_value_bytes)?;
                        let encoded =
                            write_value(&mut tx.rows, &key, Some(encoded.as_slice()), versioning)?
                                .ok_or_else(|| sql_error("disk row version disappeared"))?;
                        batch.put(&mut tx.rows, key, encoded).map_err(sql_error)?;
                    }
                    batch.flush(&mut tx.rows).map_err(sql_error)?;
                }
                AlterTableAction::DropColumn(column) => {
                    let position = old
                        .tables
                        .get(&name)
                        .ok_or_else(|| sql_error(format!("no such table: {name}")))?
                        .column_index(column)
                        .ok_or_else(|| sql_error("no such column"))?;
                    tx.state
                        .identities
                        .get_mut(&name)
                        .unwrap()
                        .columns
                        .remove(position);
                    let tid = table_id(&tx.state, &name)?;
                    let versioning = tx.versioning()?;
                    let mut batch = PageBatch::default();
                    for row in before.scan_main(&name)? {
                        b.step(1)?;
                        let (rid, mut row) = row?;
                        row.remove(position);
                        let key = row_key(tid, RowId(rid));
                        let encoded = encode_row(&row, options.pager_options.max_value_bytes)?;
                        let encoded =
                            write_value(&mut tx.rows, &key, Some(encoded.as_slice()), versioning)?
                                .ok_or_else(|| sql_error("disk row version disappeared"))?;
                        batch.put(&mut tx.rows, key, encoded).map_err(sql_error)?;
                    }
                    batch.flush(&mut tx.rows).map_err(sql_error)?;
                }
            }
        }
        _ => {}
    }
    super::write_batch::sync_views(&tx.state.catalog, &mut tx.state.metadata).map_err(sql_error)?;
    super::write_batch::sync_triggers(&tx.state.catalog, &mut tx.state.metadata)
        .map_err(sql_error)?;
    super::write_batch::sync_attached(&tx.state.catalog, &mut tx.state.metadata)
        .map_err(sql_error)?;
    tx.state.schema_version = tx
        .state
        .schema_version
        .checked_add(1)
        .ok_or_else(|| sql_error("schema version exhausted"))?;
    if matches!(
        s,
        Statement::CreateIndex { .. }
            | Statement::DropIndex { .. }
            | Statement::AlterTable { .. }
            | Statement::DropTable { .. }
    ) {
        sync_schema_indexes(tx, before, options, spill, b)?;
    }
    // execute_bound checks the resulting constraints before publication.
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
// Every statement still checks its catalog. For isolated DDL, existing
// rows outside the changed table retain the same values and constraints.
enum ValidationScope {
    All,
    References,
    SchemaOnly,
    Table(String),
}
impl ValidationScope {
    fn for_local_statement(statement: &Statement) -> Self {
        match statement {
            Statement::CreateTable { .. }
            | Statement::CreateConstrainedTable { .. }
            | Statement::DropTable { .. }
            | Statement::CreateView { .. }
            | Statement::DropView { .. }
            | Statement::DropIndex { .. }
            | Statement::CreateIndex { unique: false, .. } => Self::SchemaOnly,
            Statement::AlterTable {
                action: AlterTableAction::RenameTo(new),
                ..
            } => Self::Table(new.to_ascii_lowercase()),
            Statement::CreateTableAs { name, .. }
            | Statement::AlterTable { name, .. }
            | Statement::CreateIndex { table: name, .. } => {
                Self::Table(Catalog::bare_table_name(name))
            }
            _ => Self::All,
        }
    }
}

fn validate(source: &Snapshot, b: &Bindings<'_>, spill: Config, foreign: bool) -> Result<()> {
    validate_scoped(source, b, spill, foreign, ValidationScope::All)
}

fn validate_scoped(
    source: &Snapshot,
    b: &Bindings<'_>,
    spill: Config,
    foreign: bool,
    selection: ValidationScope,
) -> Result<()> {
    b.step(0)?;
    if foreign {
        crate::constraints::validate_catalog_bound(&source.state.catalog, b)?;
    } else {
        crate::constraints::validate_local_bound(&source.state.catalog, b)?;
    }
    for (name, table) in &source.state.catalog.tables {
        table.validate_schema()?;
        match &selection {
            ValidationScope::SchemaOnly => continue,
            ValidationScope::Table(target) if target != name => continue,
            _ => {}
        }
        let mut references = if foreign && b.foreign_keys() {
            crate::constraints::foreign::references(&source.state.catalog, table, false, true)?
        } else {
            Vec::new()
        };
        let (unique, constraints) = if matches!(selection, ValidationScope::References) {
            if references.is_empty() {
                continue;
            }
            // Keep the row shape check before accessing child columns.
            (Vec::new(), Vec::new())
        } else {
            let unique = super::plan::index_definitions(&source.state.catalog, table)
                .into_iter()
                .filter(|index| index.unique)
                .collect::<Vec<_>>();
            let constraints = source
                .state
                .catalog
                .constraints
                .get(name)
                .cloned()
                .unwrap_or_default();
            (unique, constraints)
        };
        let primary_positions = constraints
            .iter()
            .filter_map(|constraint| {
                if let TableConstraint::PrimaryKey { columns } = inner(constraint) {
                    resolve_columns(&table.columns, columns).ok()
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        // One row buffer at a time. Unique keys spill and sort independently of table size.
        let mut builders = unique
            .iter()
            .map(|_| validation::UniqueCheck::new(spill, b))
            .collect::<crate::Result<Vec<_>>>()?;
        for item in source.scan_main(name)? {
            b.step(1)?;
            let (rid, row) = item?;
            table.validate_row(&row)?;
            for positions in &primary_positions {
                let k = key(&row, positions);
                if k.iter().any(Value::is_null) {
                    return Err(sql_error("PRIMARY KEY columns cannot be NULL").into());
                }
            }
            for (index, builder) in unique.iter().zip(builders.iter_mut()) {
                let Some(k) = crate::index::key_for_parts(
                    table,
                    &index.keys,
                    index.where_clause.as_ref(),
                    &row,
                )?
                else {
                    continue;
                };
                if !k.iter().any(Value::is_null) {
                    builder.push(&k, rid, b)?;
                }
            }
            let mut check_scope = None;
            for c in &constraints {
                if let TableConstraint::Check { expr } = inner(c) {
                    let row_scope = check_scope.get_or_insert_with(|| scope(table, &row));
                    let v = eval_expr_bound(expr, row_scope, None, b)?;
                    if !v.is_null() && !sql_truthy(&v)? {
                        return Err(sql_error(format!(
                            "CHECK constraint failed on table '{name}'"
                        ))
                        .into());
                    }
                }
            }
            for check in &mut references {
                check.enforce(name, &row, Some(source), b)?;
            }
        }
        for (index, builder) in unique.iter().zip(builders) {
            builder.verify(source, table, index, b)?;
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
    if !b.foreign_keys() {
        return Ok(());
    }
    if !definitions_have_foreign_keys(&before.state.catalog) {
        return Ok(());
    }
    let direct = view(tx, options, spill);
    let temporary = TemporaryStore::new()?;
    let demands = super::disk_store::DiskStore::create_new_with_limits(
        &temporary.0,
        options.pager_options,
        options.resource_limits.pager_limits(),
    )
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
                let parent_table = before.state.catalog.get_table(referenced_table)?;
                let normalized = |values| {
                    crate::constraints::foreign::normalized(parent_table, &parent_positions, values)
                };
                let binary = parent_positions.iter().all(|&i| {
                    parent_table.columns[i]
                        .collation
                        .unwrap_or_default()
                        .is_binary()
                });
                let parent_tid = table_id(&before.state, referenced_table)?;
                for parent in before.scan_main(referenced_table)? {
                    b.step(1)?;
                    let (parent_id, old_parent) = parent?;
                    let old_key = normalized(key(&old_parent, &parent_positions));
                    if old_key.iter().any(Value::is_null) {
                        continue;
                    }
                    let new_parent = get_row(&current, parent_tid, RowId(parent_id))?;
                    let new_key = new_parent.as_ref().map(|r| key(r, &parent_positions));
                    if new_key
                        .as_ref()
                        .is_some_and(|k| normalized(k.clone()) == old_key)
                    {
                        continue;
                    }
                    let action = if new_parent.is_none() {
                        on_delete
                    } else {
                        on_update
                    };
                    if *action == ForeignKeyAction::NoAction {
                        continue;
                    }
                    let candidates = if binary {
                        before.foreign_candidates(child_name, columns, &old_key)?
                    } else {
                        before.scan_main(child_name)?
                    };
                    for child in candidates {
                        b.step(1)?;
                        let (child_id, old_child) = child?;
                        let old_child_key = key(&old_child, &child_positions);
                        if old_child_key.iter().any(Value::is_null)
                            || normalized(old_child_key.clone()) != old_key
                        {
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
                for old in before.scan_main(name)? {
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
    for item in demand_tx.scan_transient(None, None) {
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

fn isolated_writes(cat: &Catalog) -> bool {
    cat.triggers.is_empty() && cat.attached.is_empty() && cat.temp.is_empty()
}
fn local_writes(cat: &Catalog) -> bool {
    isolated_writes(cat) && !definitions_have_foreign_keys(cat)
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
            ".gate.lock",
        ] {
            let mut p = self.0.as_os_str().to_os_string();
            p.push(suffix);
            let _ = std::fs::remove_file(std::path::PathBuf::from(p));
        }
    }
}

fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}
/// Encode index key components in order. Components whose storage encoding is
/// larger than the inline limit become fixed-size digests so a page key always
/// fits; the executor rechecks full predicates, so digest collisions only add
/// candidates. The boolean reports whether any component was digested.
/// Long components are replaced by a tagged 11-byte BLOB. An ordinary
/// inline BLOB with that tag can collide too, so both require a row recheck.
fn exact_components(values: &[Value]) -> bool {
    values.iter().all(|v| {
        v.encoded_len() <= super::plan::INLINE_KEY_BYTES
            && !matches!(v,Value::Blob(bytes) if bytes.len()==11 && bytes.starts_with(&DIGEST_TAG))
    })
}
const DIGEST_TAG: [u8; 3] = [0xff, 0xff, 0x01];
fn index_components(key: &[Value]) -> (Vec<Value>, bool) {
    let mut out = Vec::with_capacity(key.len());
    let mut digested = false;
    for value in key {
        if value.encoded_len() <= super::plan::INLINE_KEY_BYTES {
            out.push(value.clone());
        } else {
            digested = true;
            let mut bytes = DIGEST_TAG.to_vec();
            bytes.extend_from_slice(&hash_bytes(value.encode().as_bytes()).to_be_bytes());
            out.push(Value::Blob(bytes));
        }
    }
    (out, digested)
}
fn index_prefix(t: TableId, index: usize, key: &[Value]) -> Vec<Value> {
    let mut k = vec![Value::Integer(INDEX), number(t.0), number(index as u64)];
    k.extend(index_components(key).0);
    k
}
fn index_key(t: TableId, index: usize, r: RowId, key: &[Value]) -> (Vec<Value>, bool) {
    let (components, digested) = index_components(key);
    let mut k = vec![Value::Integer(INDEX), number(t.0), number(index as u64)];
    k.extend(components);
    k.push(number(r.0));
    (k, digested)
}
fn index_flag_key(t: TableId, index: usize) -> Vec<Value> {
    vec![Value::Integer(4), number(t.0), number(index as u64)]
}
fn legacy_index_key(t: TableId, index: usize, r: RowId, key: &[Value]) -> Vec<Value> {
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
/// Candidate rows for a DML WHERE clause, chosen by the same cost planner as
/// reads. The full predicate is still evaluated by the caller.
fn mutation_rows<'a>(
    before: &'a Snapshot,
    definition: &Table,
    table: &str,
    where_clause: &Option<Expr>,
    b: &Bindings<'_>,
) -> crate::Result<disk_query::RowScan<'a>> {
    let plan = super::plan::plan_access(
        &before.state.catalog,
        definition,
        &[table.to_string(), definition.name.clone()],
        true,
        where_clause.as_ref(),
        b,
    );
    let source: &dyn DiskRead = before;
    disk_query::access_rows(source, table, &plan, b, before.spill)
}
// Only expression keys, predicates and CHECK clauses can persist a
// dependency on the earlier JSON representation or scalar semantics.
fn json_dependent_schema(catalog: &Catalog) -> bool {
    fn uses_json(expr: &Expr) -> bool {
        match expr {
            Expr::Function { name, .. }
                if crate::json::is_json_function(&name.to_ascii_lowercase()) =>
            {
                true
            }
            Expr::Binary {
                op: BinaryOp::JsonArrow | BinaryOp::JsonArrowText,
                ..
            } => true,
            _ => crate::validate::children(expr).into_iter().any(uses_json),
        }
    }
    catalog
        .tables
        .values()
        .flat_map(|t| t.indexes.values())
        .any(|index| {
            index.keys.iter().any(|key| uses_json(&key.expr))
                || index.where_clause.as_ref().is_some_and(uses_json)
        })
        || catalog
            .constraints
            .values()
            .flatten()
            .any(|c| matches!(inner(c), TableConstraint::Check{expr} if uses_json(expr)))
}

fn upgrade_layout(
    tx: &mut Transaction,
    options: &Options,
    spill: Config,
    b: &Bindings<'_>,
) -> crate::Result<()> {
    let layout = tx.rows.get(&layout_marker()).map_err(sql_error)?;
    let mvcc = tx
        .rows
        .get(&versions::mvcc_marker_key())
        .map_err(sql_error)?;
    let versioned = match mvcc.as_deref() {
        None => false,
        Some(versions::MVCC_MARKER) => true,
        Some(_) => return Err(sql_error("unknown disk MVCC marker")),
    };
    if !versioned {
        let sequence = tx.rows.sequence();
        let rebuild = match layout.as_deref() {
            Some(INDEX_LAYOUT) => false,
            Some(b"3") if !json_dependent_schema(&tx.state.catalog) => false,
            None | Some(b"2" | b"3") => true,
            _ => return Err(sql_error("unknown disk index layout marker")),
        };
        convert_rows_to_versioned(tx, sequence)?;
        if rebuild {
            tx.recheck |= json_dependent_schema(&tx.state.catalog);
            tx.rows
                .put(versions::mvcc_marker_key(), versions::MVCC_MARKER.to_vec())
                .map_err(sql_error)?;
            tx.versioned = true;
            return rebuild_indexes(tx, options, spill, b);
        }
        wrap_index_values(tx, sequence)?;
        tx.rows
            .put(versions::mvcc_marker_key(), versions::MVCC_MARKER.to_vec())
            .map_err(sql_error)?;
        tx.versioned = true;
        if layout.as_deref() != Some(INDEX_LAYOUT) {
            tx.rows
                .put(layout_marker(), INDEX_LAYOUT.to_vec())
                .map_err(sql_error)?;
        }
        tx.layout = IndexLayout::Current;
        return Ok(());
    }
    tx.versioned = true;
    let result = match layout.as_deref() {
        Some(INDEX_LAYOUT) => Ok(()),
        // Plain layout-3 keys are already current. Avoid a full row scan on
        // the first write to an unrelated (potentially very large) database.
        Some(b"3") if !json_dependent_schema(&tx.state.catalog) => tx
            .rows
            .put(layout_marker(), INDEX_LAYOUT.to_vec())
            .map_err(sql_error),
        None | Some(b"2" | b"3") => {
            tx.recheck |= json_dependent_schema(&tx.state.catalog);
            rebuild_indexes(tx, options, spill, b)
        }
        _ => Err(sql_error("unknown disk index layout marker")),
    };
    if result.is_ok() {
        tx.layout = IndexLayout::Current;
    }
    result
}

/// Upgrade former unversioned row values to single live version records.
fn convert_rows_to_versioned(tx: &mut Transaction, sequence: u64) -> crate::Result<()> {
    let mut batch = PageBatch::default();
    let mut cursor = tx.rows.scan_transient(
        Some(vec![Value::Integer(DATA)]),
        Some(vec![Value::Integer(DATA + 1)]),
    );
    for item in &mut cursor {
        let (key, raw) = item.map_err(sql_error)?;
        if key.len() != 3 || key[0] != Value::Integer(DATA) {
            return Err(sql_error("invalid disk row key"));
        }
        let wrapped = versions::initial_live(&raw, sequence)?;
        batch.put(&mut tx.rows, key, wrapped).map_err(sql_error)?;
    }
    batch.flush(&mut tx.rows).map_err(sql_error)
}

/// Upgrade former unversioned live index entries to version records.
fn wrap_index_values(tx: &mut Transaction, sequence: u64) -> crate::Result<()> {
    let mut batch = PageBatch::default();
    let mut cursor = tx.rows.scan_transient(
        Some(vec![Value::Integer(INDEX)]),
        Some(vec![Value::Integer(INDEX + 1)]),
    );
    for item in &mut cursor {
        let (key, raw) = item.map_err(sql_error)?;
        if key.len() < 4 || key[0] != Value::Integer(INDEX) {
            return Err(sql_error("invalid disk index key"));
        }
        if !raw.is_empty() {
            return Err(sql_error("invalid legacy disk index payload"));
        }
        let wrapped = versions::initial_live(versions::EMPTY, sequence)?;
        batch.put(&mut tx.rows, key, wrapped).map_err(sql_error)?;
    }
    batch.flush(&mut tx.rows).map_err(sql_error)
}

/// Visit only keys. In particular DROP TABLE need not read overflow values.
fn delete_range(
    rows: &mut DiskTxn,
    batch: &mut PageBatch,
    lo: Row,
    hi: Row,
    b: &Bindings<'_>,
) -> crate::Result<()> {
    let mut cursor = rows.scan_transient(Some(lo), Some(hi));
    while let Some(entry) = cursor.next_size(|key, _| key.to_vec()) {
        b.step(1)?;
        batch
            .set(rows, entry.map_err(sql_error)?, None)
            .map_err(sql_error)?;
    }
    Ok(())
}

/// Index keys are prefixed by stable table ID and ordinal, not index name.
/// Inserting a named index can move implicit constraints to new ordinals.
/// Retain a slot only if its full definition is unchanged, including the
/// partial predicate and collation. New tables start without rows.
fn sync_schema_indexes(
    tx: &mut Transaction,
    before: &Snapshot,
    options: &Options,
    spill: Config,
    b: &Bindings<'_>,
) -> crate::Result<()> {
    use super::plan::index_definitions;
    let mut batch = PageBatch::default();
    let after = view(tx, options, spill);
    let versioning = tx.versioning()?;
    let names = after
        .state
        .identities
        .iter()
        .map(|(name, identity)| (identity.id, name))
        .collect::<std::collections::BTreeMap<_, _>>();
    let old = &before.state.catalog;
    let new = &after.state.catalog;
    for (name, table) in &old.tables {
        let tid = table_id(&before.state, name)?;
        let prior = index_definitions(old, table);
        let target = names
            .get(&tid)
            .map(|name| {
                new.tables
                    .get(*name)
                    .ok_or_else(|| sql_error("missing table for index identity"))
            })
            .transpose()?;
        let current = target
            .map(|table| index_definitions(new, table))
            .unwrap_or_default();
        for (i, definition) in prior.iter().enumerate() {
            if Some(definition) == current.get(i) {
                continue;
            }
            delete_range(
                &mut tx.rows,
                &mut batch,
                index_prefix(tid, i, &[]),
                index_prefix(tid, i + 1, &[]),
                b,
            )?;
            let key = index_flag_key(tid, i);
            if tx.rows.get(&key).map_err(sql_error)?.is_some() {
                batch.set(&mut tx.rows, key, None).map_err(sql_error)?;
            }
        }
        let Some(table) = target else { continue };
        let changed = current
            .iter()
            .enumerate()
            .filter(|(i, def)| prior.get(*i) != Some(*def))
            .collect::<Vec<_>>();
        if changed.is_empty() {
            continue;
        }
        for item in after.scan_main(&table.name)? {
            b.step(1)?;
            let (rid, row) = item?;
            batch_indexes(
                &mut batch,
                &mut tx.rows,
                tid,
                RowId(rid),
                table,
                changed.iter().copied(),
                &row,
                versioning,
            )?;
        }
    }
    batch.flush(&mut tx.rows).map_err(sql_error)
}

fn rebuild_indexes(
    tx: &mut Transaction,
    options: &Options,
    spill: Config,
    b: &Bindings<'_>,
) -> crate::Result<()> {
    tx.rows
        .put(layout_marker(), INDEX_LAYOUT.to_vec())
        .map_err(sql_error)?;
    tx.layout = IndexLayout::Current;
    let mut batch = PageBatch::default();
    for area in [INDEX, 4] {
        delete_range(
            &mut tx.rows,
            &mut batch,
            vec![Value::Integer(area)],
            vec![Value::Integer(area + 1)],
            b,
        )?;
    }
    batch.flush(&mut tx.rows).map_err(sql_error)?;
    let snapshot = view(tx, options, spill);
    let versioning = tx.versioning()?;
    for (name, table) in &snapshot.state.catalog.tables {
        let t = table_id(&snapshot.state, name)?;
        let defs = super::plan::index_definitions(&snapshot.state.catalog, table);
        for item in snapshot.scan_main(name)? {
            b.step(1)?;
            let (rid, row) = item?;
            batch_indexes(
                &mut batch,
                &mut tx.rows,
                t,
                RowId(rid),
                table,
                defs.iter().enumerate(),
                &row,
                versioning,
            )?;
        }
    }
    batch.flush(&mut tx.rows).map_err(sql_error)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn batch_indexes<'a>(
    batch: &mut PageBatch,
    tx: &mut DiskTxn,
    t: TableId,
    rid: RowId,
    table: &Table,
    definitions: impl Iterator<Item = (usize, &'a super::plan::IndexInfo)>,
    row: &Row,
    versioning: Option<Versioning>,
) -> crate::Result<()> {
    for (index, definition) in definitions {
        let Some(values) = crate::index::key_for_parts(
            table,
            &definition.keys,
            definition.where_clause.as_ref(),
            row,
        )?
        else {
            continue;
        };
        let (key, digested) = index_key(t, index, rid, &values);
        let value = write_value(tx, &key, Some(versions::EMPTY), versioning)?
            .ok_or_else(|| sql_error("disk index version disappeared"))?;
        batch.put(tx, key, value).map_err(sql_error)?;
        if digested {
            batch
                .put(tx, index_flag_key(t, index), vec![1])
                .map_err(sql_error)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod row_format_tests {
    use super::*;

    #[test]
    fn first_insert_checks_child_width_before_reading_foreign_key_columns() {
        let scratch = TemporaryStore::new().unwrap();
        let mut db = Database::open(&scratch.0).unwrap();
        db.execute_atomic(
            "CREATE TABLE parent(id INT PRIMARY KEY);
             CREATE TABLE child(id INT, owner INT REFERENCES parent(id));
             INSERT INTO child VALUES(1,NULL)",
        )
        .unwrap();
        let child = db.snapshot().unwrap().table_id("child").unwrap();
        drop(db);

        // A decodable row can still be too short for the declared schema.
        let mut store = DiskStore::open(&scratch.0, Default::default()).unwrap();
        let mut tx = store.begin().unwrap();
        let sequence = tx.sequence();
        let row = encode_row(&vec![Value::Integer(1)], 4096).unwrap();
        tx.put(
            row_key(child, RowId(1)),
            versions::initial_live(&row, sequence).unwrap(),
        )
        .unwrap();
        store.commit(tx).unwrap();
        drop(store);

        let mut db = Database::open(&scratch.0).unwrap();
        let err = db
            .execute_batch("INSERT INTO parent VALUES(2)")
            .unwrap_err();
        assert!(
            err.to_string().contains("has 1 values, expected 2"),
            "{err}"
        );
        assert!(!db.in_transaction());
    }

    #[test]
    fn small_rows_keep_exact_types_read_old_batches_and_reject_malformed_bytes() {
        let row = vec![
            Value::Integer(7),
            Value::Integer(i64::MIN),
            Value::Integer(i64::MAX),
            Value::Real(-0.0),
            Value::Real(f64::from_bits(0x7ff8000000000007)),
            Value::Null,
            Value::Text("سلام".into()),
            Value::Blob(vec![255; 8]),
            Value::Boolean(true),
            Value::Boolean(false),
        ];
        let old = codec::encode(
            &super::super::WriteBatch {
                puts: vec![(TableId(1), RowId(1), row.clone())],
                ..Default::default()
            },
            4096,
        )
        .unwrap();
        let new = encode_row(&row, 4096).unwrap();
        for bytes in [&old, &new] {
            assert!(super::super::write_batch::same_stored_row(
                &row,
                &decode_row(bytes).unwrap()
            ));
        }
        assert!(new.len() < old.len() / 2, "{} vs {}", new.len(), old.len());
        assert_eq!(encode_row(&row, new.len()).unwrap(), new);
        assert!(encode_row(&row, new.len() - 1).is_err());
        for i in 0..new.len() {
            assert!(decode_row(&new[..i]).is_err());
        }
        let mut trailing = new;
        trailing.push(0);
        assert!(decode_row(&trailing).is_err());
    }
}
