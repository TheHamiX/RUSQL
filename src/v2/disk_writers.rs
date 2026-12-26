//! Multi-writer admission and first-committer-wins commit sequencing.
//!
//! Connections share one disk store and coordinator. Each transaction stages
//! on a private page root. The first commit publishes through the existing
//! root-journal path; later commits are rebased onto the current committed
//! root after comparing their changed keys and merging disjoint catalog and
//! metadata state. Overlapping changes produce a typed
//! `StorageErrorKind::Conflict` without waiting or publishing partial work.
use crate::storage::pager::{PagedSnapshot, RangeCursor};
use crate::v2::disk_store::{DiskSnapshot, DiskStore, DiskTxn, PageBatch};
use super::versions::{self, Versioning};
use super::*;
use crate::ast::TableConstraint;
use crate::catalog::{Catalog, Table};
use crate::execution::PragmaSettings;
use crate::params::Bindings;
use crate::storage::wal::{CommitReceipt, StorageError, StorageErrorKind, StorageResult};
use crate::v2::write_batch::Identity;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
};

/// Uniform read access over committed, private and earlier page roots.
trait PageSource {
    fn page_get(&self, key: &[Value]) -> StorageResult<Option<Vec<u8>>>;
    fn page_scan(&self, lower: Option<Vec<Value>>, upper: Option<Vec<Value>>) -> RangeCursor;
}

impl PageSource for PagedSnapshot {
    fn page_get(&self, key: &[Value]) -> StorageResult<Option<Vec<u8>>> {
        self.get(key)
    }
    fn page_scan(&self, lower: Option<Vec<Value>>, upper: Option<Vec<Value>>) -> RangeCursor {
        self.scan(lower, upper)
    }
}

impl PageSource for DiskSnapshot {
    fn page_get(&self, key: &[Value]) -> StorageResult<Option<Vec<u8>>> {
        self.get(key)
    }
    fn page_scan(&self, lower: Option<Vec<Value>>, upper: Option<Vec<Value>>) -> RangeCursor {
        self.scan(lower, upper)
    }
}

impl PageSource for DiskTxn {
    fn page_get(&self, key: &[Value]) -> StorageResult<Option<Vec<u8>>> {
        self.get(key)
    }
    fn page_scan(&self, lower: Option<Vec<Value>>, upper: Option<Vec<Value>>) -> RangeCursor {
        self.scan(lower, upper)
    }
}

#[derive(Clone, Copy)]
enum DiffStep {
    Base,
    Staged,
    Both,
    Done,
}

fn diff_step(
    base: &Option<(Vec<Value>, Vec<u8>)>,
    staged: &Option<(Vec<Value>, Vec<u8>)>,
) -> DiffStep {
    match (base, staged) {
        (None, None) => DiffStep::Done,
        (Some((base_key, _)), Some((staged_key, _))) => match base_key.cmp(staged_key) {
            std::cmp::Ordering::Less => DiffStep::Base,
            std::cmp::Ordering::Greater => DiffStep::Staged,
            std::cmp::Ordering::Equal => DiffStep::Both,
        },
        (Some(_), None) => DiffStep::Base,
        (None, Some(_)) => DiffStep::Staged,
    }
}

/// Shared monotonic identity allocation across concurrent transactions. Gaps
/// left by rollbacks are never reused while the store is open.
#[derive(Default)]
pub(super) struct IdAllocator {
    next_table: AtomicU64,
    next_column: AtomicU64,
    next_row: AtomicU64,
}

impl IdAllocator {
    pub(super) fn observe(&self, state: &State) {
        self.next_table.fetch_max(state.next_table, Ordering::SeqCst);
        self.next_column.fetch_max(state.next_column, Ordering::SeqCst);
        self.next_row.fetch_max(state.next_row, Ordering::SeqCst);
    }

    fn next(counter: &AtomicU64) -> Option<u64> {
        let mut current = counter.load(Ordering::SeqCst);
        loop {
            let next = current.checked_add(1)?;
            match counter.compare_exchange(
                current,
                next,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return Some(next),
                Err(actual) => current = actual,
            }
        }
    }

    pub(super) fn allocate_table(&self) -> Option<u64> {
        Self::next(&self.next_table)
    }

    pub(super) fn allocate_column(&self) -> Option<u64> {
        Self::next(&self.next_column)
    }

    pub(super) fn allocate_row(&self) -> Option<u64> {
        Self::next(&self.next_row)
    }
}

pub(super) fn conflict(message: impl Into<String>) -> StorageError {
    StorageError::new(StorageErrorKind::Conflict, message)
}

fn storage_error(error: crate::Error) -> StorageError {
    StorageError::new(StorageErrorKind::NotCommitted, error.message)
}

fn corrupt(error: crate::Error) -> StorageError {
    StorageError::new(StorageErrorKind::Corruption, error.message)
}

fn v2_error(error: Error) -> StorageError {
    let kind = match error.kind {
        ErrorKind::NotCommitted => StorageErrorKind::NotCommitted,
        ErrorKind::OutcomeUnknown => StorageErrorKind::OutcomeUnknown,
        ErrorKind::Busy => StorageErrorKind::Busy,
        ErrorKind::Corruption => StorageErrorKind::Corruption,
        ErrorKind::ResourceLimit => StorageErrorKind::Limit,
        ErrorKind::RetryConflict => StorageErrorKind::Conflict,
        ErrorKind::Sql => StorageErrorKind::NotCommitted,
    };
    StorageError::new(kind, error.message)
}

/// Logical live payload at `sequence`, or `None` when absent/deleted. A key
/// physically present in a versioned root may hold a tombstone.
fn logical_raw(
    raw: Option<&[u8]>,
    versioned: bool,
    sequence: u64,
) -> StorageResult<Option<Vec<u8>>> {
    match raw {
        None => Ok(None),
        Some(raw) if versioned => Ok(versions::visible_payload(raw, sequence)
            .map_err(corrupt)?
            .map(<[u8]>::to_vec)),
        Some(raw) => Ok(Some(raw.to_vec())),
    }
}

fn marker_versioned(raw: Option<Vec<u8>>) -> StorageResult<bool> {
    match raw.as_deref() {
        None => Ok(false),
        Some(versions::MVCC_MARKER) => Ok(true),
        Some(_) => Err(StorageError::new(
            StorageErrorKind::Corruption,
            "unknown disk MVCC marker",
        )),
    }
}

/// Active writer admission and the single-writer lease.
#[derive(Default)]
pub(super) struct WriterRegistry {
    // connection id -> holds the exclusive lease
    active: BTreeMap<u64, bool>,
    exclusive: Option<u64>,
    count: Arc<AtomicUsize>,
}

impl WriterRegistry {
    pub(super) fn counter(&self) -> Arc<AtomicUsize> {
        self.count.clone()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.active.is_empty()
    }

    pub(super) fn contains(&self, connection: u64) -> bool {
        self.active.contains_key(&connection)
    }

    /// Admit a transaction. In default single-writer mode every transaction
    /// holds the lease. With `multi_writer`, independent connections stage
    /// concurrently unless a connection explicitly requested the lease.
    pub(super) fn begin(
        &mut self,
        connection: u64,
        multi_writer: bool,
        exclusive: bool,
    ) -> StorageResult<()> {
        if self.active.contains_key(&connection) {
            return Err(StorageError::new(
                StorageErrorKind::Busy,
                "transaction already active",
            ));
        }
        if self.exclusive.is_some() {
            return Err(StorageError::new(
                StorageErrorKind::Busy,
                "writer is active",
            ));
        }
        let holds_lease = exclusive || !multi_writer;
        if holds_lease && !self.active.is_empty() {
            return Err(StorageError::new(
                StorageErrorKind::Busy,
                "writer is active",
            ));
        }
        self.active.insert(connection, holds_lease);
        if holds_lease {
            self.exclusive = Some(connection);
        }
        self.count.store(self.active.len(), Ordering::SeqCst);
        Ok(())
    }

    pub(super) fn end(&mut self, connection: u64) {
        if let Some(holds_lease) = self.active.remove(&connection) {
            if holds_lease && self.exclusive == Some(connection) {
                self.exclusive = None;
            }
            self.count.store(self.active.len(), Ordering::SeqCst);
        }
    }
}

fn state_table<'a>(state: &'a State, name: &str) -> Option<Resolver<'a>> {
    let table = state.catalog.tables.get(name)?;
    let constraints = state
        .catalog
        .constraints
        .get(name)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let identity = state.identities.get(name)?;
    Some(Resolver {
        table,
        constraints,
        identity,
    })
}

struct Resolver<'a> {
    table: &'a Table,
    constraints: &'a [TableConstraint],
    identity: &'a Identity,
}

fn identity_key(identity: &Identity) -> String {
    let mut key = format!("{}:{}:", identity.id.0, identity.rows.len());
    for column in &identity.columns {
        key.push_str(&column.0.to_string());
        key.push(',');
    }
    key
}

fn table_key(state: &State, name: &str) -> Option<String> {
    let entry = state_table(state, name)?;
    let mut table = entry.table.clone();
    table.rows.clear();
    for index in table.indexes.values_mut() {
        index.map.clear();
    }
    let mut catalog = Catalog::default();
    catalog.tables.insert(name.to_string(), table);
    if !entry.constraints.is_empty() {
        catalog
            .constraints
            .insert(name.to_string(), entry.constraints.to_vec());
    }
    Some(format!(
        "{}|{}",
        identity_key(entry.identity),
        catalog.to_storage_string()
    ))
}

fn merge_i64_metadata(left: &[u8], right: &[u8]) -> StorageResult<Option<Vec<u8>>> {
    let parse = |bytes: &[u8]| -> StorageResult<i64> {
        let raw = <[u8; 8]>::try_from(bytes)
            .map_err(|_| conflict("write conflict on AUTOINCREMENT counter"))?;
        Ok(i64::from_le_bytes(raw))
    };
    let value = parse(left)?.max(parse(right)?);
    Ok(Some(value.to_le_bytes().to_vec()))
}

struct SchemaChange {
    table: u64,
    staged: bool,
    current: bool,
}

/// Three-way merge of schema-only disk catalog state. Also reports every table
/// identity whose definition changed on either side; concurrent row changes
/// in such a table conflict because each side's index entries were rebuilt
/// against its own private schema snapshot.
fn merge_state(
    base: &State,
    staged: &State,
    current: &State,
) -> StorageResult<(State, Vec<SchemaChange>)> {
    let mut names = BTreeSet::new();
    names.extend(base.catalog.tables.keys().cloned());
    names.extend(staged.catalog.tables.keys().cloned());
    names.extend(current.catalog.tables.keys().cloned());
    let mut tables = BTreeMap::new();
    let mut constraints_map = BTreeMap::new();
    let mut identities = BTreeMap::new();
    let mut seen_tables = BTreeSet::new();
    let mut seen_columns = BTreeSet::new();
    let mut schema_changes = Vec::new();
    for name in names {
        let b = table_key(base, &name);
        let t = table_key(staged, &name);
        let c = table_key(current, &name);
        let chosen = if t == b {
            current
        } else if c == b {
            staged
        } else if t == c {
            current
        } else {
            return Err(conflict(format!("write conflict on table {name}")));
        };
        let staged_changed = t != b;
        let current_changed = c != b;
        let mut affected = BTreeSet::new();
        for state in [base, staged, current] {
            if let Some(identity) = state.identities.get(&name) {
                affected.insert(identity.id.0);
            }
        }
        if let Some(entry) = state_table(chosen, &name) {
            affected.insert(entry.identity.id.0);
            if !seen_tables.insert(entry.identity.id.0) {
                return Err(conflict(format!(
                    "write conflict on table identity {}",
                    entry.identity.id.0
                )));
            }
            for column in &entry.identity.columns {
                if !seen_columns.insert(column.0) {
                    return Err(conflict(format!(
                        "write conflict on column identity {}",
                        column.0
                    )));
                }
            }
            let mut schema_table = entry.table.clone();
            schema_table.rows.clear();
            for index in schema_table.indexes.values_mut() {
                index.map.clear();
            }
            let constraints = entry.constraints.to_vec();
            let schema_identity = Identity {
                id: entry.identity.id,
                columns: entry.identity.columns.clone(),
                rows: Vec::new(),
            };
            if !constraints.is_empty() {
                constraints_map.insert(name.clone(), constraints);
            }
            tables.insert(name.clone(), schema_table);
            identities.insert(name.clone(), schema_identity);
        }
        if staged_changed || current_changed {
            for table in affected {
                schema_changes.push(SchemaChange {
                    table,
                    staged: staged_changed,
                    current: current_changed,
                });
            }
        }
    }

    let mut metadata_keys = BTreeSet::new();
    metadata_keys.extend(base.metadata.keys().cloned());
    metadata_keys.extend(staged.metadata.keys().cloned());
    metadata_keys.extend(current.metadata.keys().cloned());
    let mut metadata = BTreeMap::new();
    for key in metadata_keys {
        let b = base.metadata.get(&key);
        let t = staged.metadata.get(&key);
        let c = current.metadata.get(&key);
        if t == b {
            if let Some(value) = c {
                metadata.insert(key, value.clone());
            }
        } else if c == b {
            if let Some(value) = t {
                metadata.insert(key, value.clone());
            }
        } else if t == c {
            if let Some(value) = t {
                metadata.insert(key, value.clone());
            }
        } else if let (Some(tv), Some(cv)) = (t, c) {
            if key.starts_with("autoinc:") {
                if let Some(value) = merge_i64_metadata(tv, cv)? {
                    metadata.insert(key, value);
                }
            } else {
                return Err(conflict(format!("write conflict on metadata {key}")));
            }
        } else {
            return Err(conflict(format!("write conflict on metadata {key}")));
        }
    }

    let next_table = base
        .next_table
        .max(staged.next_table)
        .max(current.next_table)
        .max(seen_tables.iter().copied().max().unwrap_or(0));
    let next_column = base
        .next_column
        .max(staged.next_column)
        .max(current.next_column)
        .max(seen_columns.iter().copied().max().unwrap_or(0));
    let next_row = base
        .next_row
        .max(staged.next_row)
        .max(current.next_row);
    let tx_delta = staged.schema_version.saturating_sub(base.schema_version);
    let schema_version = if tx_delta > 0 {
        current
            .schema_version
            .checked_add(tx_delta)
            .ok_or_else(|| conflict("schema version exhausted"))?
    } else {
        current.schema_version
    };

    let mut merged = current.clone();
    merged.catalog.tables = tables;
    merged.catalog.constraints = constraints_map;
    merged.identities = identities;
    let mut metadata_changes = Vec::new();
    for (key, value) in &metadata {
        if current.metadata.get(key) != Some(value) {
            metadata_changes.push((key.clone(), Some(value.clone())));
        }
    }
    for key in current.metadata.keys() {
        if !metadata.contains_key(key) {
            metadata_changes.push((key.clone(), None));
        }
    }
    let batch = WriteBatch {
        metadata: metadata_changes,
        schema_version: current.schema_version,
        next_table,
        next_column,
        next_row,
        ..WriteBatch::default()
    };
    merged
        .apply(batch)
        .map_err(|e| conflict(format!("write conflict: {}", e.message)))?;
    merged.schema_version = schema_version;
    Ok((merged, schema_changes))
}

fn keyspace(key: &[Value]) -> Option<i64> {
    match key.first() {
        Some(Value::Integer(space)) => Some(*space),
        _ => None,
    }
}

fn marker_key(key: &[Value]) -> bool {
    keyspace(key).is_some_and(|space| space >= 3)
}

fn data_or_index(key: &[Value]) -> bool {
    matches!(keyspace(key), Some(1 | 2))
}

fn key_table(key: &[Value]) -> StorageResult<Option<u64>> {
    if !data_or_index(key) {
        return Ok(None);
    }
    let table = key
        .get(1)
        .ok_or_else(|| StorageError::new(StorageErrorKind::Corruption, "invalid disk key"))?;
    Ok(Some(super::id(table).map_err(corrupt)?))
}

fn key_table_live(key: &[Value], live_tables: &BTreeSet<u64>) -> StorageResult<bool> {
    match key_table(key)? {
        Some(table) => Ok(live_tables.contains(&table)),
        None => Ok(true),
    }
}

struct PagedChange {
    key: Vec<Value>,
    base: Option<Vec<u8>>,
    value: Option<Vec<u8>>,
}

fn next_entry(cursor: &mut RangeCursor) -> StorageResult<Option<(Vec<Value>, Vec<u8>)>> {
    cursor.next().transpose()
}

/// Sorted key diff between the transaction base and its private root. META is
/// excluded because catalog state is merged separately. DATA/INDEX changes
/// carry logical payloads (absent/deleted is `None`) so upgrades that wrap an
/// unversioned root without changing its values do not look like writes.
fn changed_keys(
    tx: &super::Transaction,
    base_pages: &PagedSnapshot,
    base_versioned: bool,
    staged_versioned: bool,
) -> StorageResult<Vec<PagedChange>> {
    let lower = vec![Value::Integer(super::META + 1)];
    let base_seq = base_pages.commit_seq;
    let staged_seq = tx.rows.sequence();
    let mut base_cursor = base_pages.page_scan(Some(lower.clone()), None);
    let mut staged_cursor = tx.rows.page_scan(Some(lower), None);
    let mut base_entry = next_entry(&mut base_cursor)?;
    let mut staged_entry = next_entry(&mut staged_cursor)?;
    let mut changes = Vec::new();
    loop {
        match diff_step(&base_entry, &staged_entry) {
            DiffStep::Done => break,
            DiffStep::Base => {
                let (key, base_raw) = base_entry.take().expect("base entry");
                if data_or_index(&key) {
                    let base_logical = logical_raw(Some(&base_raw), base_versioned, base_seq)?;
                    if base_versioned == staged_versioned || base_logical.is_some() {
                        changes.push(PagedChange {
                            key,
                            base: base_logical,
                            value: None,
                        });
                    }
                } else {
                    changes.push(PagedChange {
                        key,
                        base: Some(base_raw),
                        value: None,
                    });
                }
                base_entry = next_entry(&mut base_cursor)?;
            }
            DiffStep::Staged => {
                let (key, staged_raw) = staged_entry.take().expect("staged entry");
                if data_or_index(&key) {
                    let staged_logical =
                        logical_raw(Some(&staged_raw), staged_versioned, staged_seq)?;
                    if base_versioned == staged_versioned || staged_logical.is_some() {
                        changes.push(PagedChange {
                            key,
                            base: None,
                            value: staged_logical,
                        });
                    }
                } else {
                    changes.push(PagedChange {
                        key,
                        base: None,
                        value: Some(staged_raw),
                    });
                }
                staged_entry = next_entry(&mut staged_cursor)?;
            }
            DiffStep::Both => {
                let (key, base_raw) = base_entry.take().expect("base entry");
                let (_, staged_raw) = staged_entry.take().expect("staged entry");
                if data_or_index(&key) {
                    let base_logical = logical_raw(Some(&base_raw), base_versioned, base_seq)?;
                    let staged_logical =
                        logical_raw(Some(&staged_raw), staged_versioned, staged_seq)?;
                    let changed = if base_versioned == staged_versioned {
                        base_raw != staged_raw
                    } else {
                        base_logical != staged_logical
                    };
                    if changed {
                        changes.push(PagedChange {
                            key,
                            base: base_logical,
                            value: staged_logical,
                        });
                    }
                } else if base_raw != staged_raw {
                    changes.push(PagedChange {
                        key,
                        base: Some(base_raw),
                        value: Some(staged_raw),
                    });
                }
                base_entry = next_entry(&mut base_cursor)?;
                staged_entry = next_entry(&mut staged_cursor)?;
            }
        }
    }
    Ok(changes)
}

/// Whether a committed root changed any row or index entry of one table
/// relative to the transaction base, compared logically across a versioning
/// upgrade. Used to reject concurrent row changes to a table whose schema was
/// changed by the other side.
fn table_data_changed(
    base_pages: &PagedSnapshot,
    current_pages: &DiskSnapshot,
    table: u64,
    base_versioned: bool,
    base_seq: u64,
    current_versioned: bool,
    current_seq: u64,
) -> StorageResult<bool> {
    for space in [super::DATA, super::INDEX] {
        let lower = vec![Value::Integer(space), super::number(table)];
        let upper = table
            .checked_add(1)
            .map(|next| vec![Value::Integer(space), super::number(next)]);
        let mut base_cursor = base_pages.page_scan(Some(lower.clone()), upper.clone());
        let mut current_cursor = current_pages.page_scan(Some(lower), upper);
        let mut base_entry = next_entry(&mut base_cursor)?;
        let mut current_entry = next_entry(&mut current_cursor)?;
        loop {
            match diff_step(&base_entry, &current_entry) {
                DiffStep::Done => break,
                DiffStep::Base => {
                    let (_, raw) = base_entry.take().expect("base entry");
                    let logical = logical_raw(Some(&raw), base_versioned, base_seq)?;
                    if logical.is_some() {
                        return Ok(true);
                    }
                    base_entry = next_entry(&mut base_cursor)?;
                }
                DiffStep::Staged => {
                    let (_, raw) = current_entry.take().expect("current entry");
                    let logical = logical_raw(Some(&raw), current_versioned, current_seq)?;
                    if logical.is_some() {
                        return Ok(true);
                    }
                    current_entry = next_entry(&mut current_cursor)?;
                }
                DiffStep::Both => {
                    let (_, base_raw) = base_entry.take().expect("base entry");
                    let (_, current_raw) = current_entry.take().expect("current entry");
                    let base_logical = logical_raw(Some(&base_raw), base_versioned, base_seq)?;
                    let current_logical =
                        logical_raw(Some(&current_raw), current_versioned, current_seq)?;
                    if base_logical != current_logical {
                        return Ok(true);
                    }
                    base_entry = next_entry(&mut base_cursor)?;
                    current_entry = next_entry(&mut current_cursor)?;
                }
            }
        }
    }
    Ok(false)
}

fn apply_raw(fresh: &mut DiskTxn, key: Vec<Value>, value: Option<Vec<u8>>) -> StorageResult<()> {
    match value {
        Some(value) => fresh.put(key, value),
        None => fresh.remove(key),
    }
}

fn pages_versioned(pages: &DiskSnapshot) -> StorageResult<bool> {
    marker_versioned(pages.get(&versions::mvcc_marker_key())?)
}

fn base_pages_versioned(pages: &PagedSnapshot) -> StorageResult<bool> {
    marker_versioned(pages.page_get(&versions::mvcc_marker_key())?)
}

/// Wrap an unversioned committed root before applying tag-at-publication
/// versioned writes. No snapshots can be pinned to a versioned view yet.
fn upgrade_root_to_versioned(fresh: &mut DiskTxn, final_seq: u64) -> StorageResult<()> {
    let data_low = vec![Value::Integer(super::DATA)];
    let data_high = vec![Value::Integer(super::DATA + 1)];
    let mut batch = PageBatch::default();
    for item in fresh.scan(Some(data_low), Some(data_high)) {
        let (key, raw) = item?;
        if key.len() != 3 || key[0] != Value::Integer(super::DATA) {
            return Err(StorageError::new(
                StorageErrorKind::Corruption,
                "invalid disk row key",
            ));
        }
        let wrapped = versions::initial_live(&raw, final_seq).map_err(corrupt)?;
        batch.put(fresh, key, wrapped)?;
    }
    batch.flush(fresh)?;
    let index_low = vec![Value::Integer(super::INDEX)];
    let index_high = vec![Value::Integer(super::INDEX + 1)];
    let mut batch = PageBatch::default();
    for item in fresh.scan(Some(index_low), Some(index_high)) {
        let (key, raw) = item?;
        if key.len() < 4 || key[0] != Value::Integer(super::INDEX) {
            return Err(StorageError::new(
                StorageErrorKind::Corruption,
                "invalid disk index key",
            ));
        }
        if !raw.is_empty() {
            return Err(StorageError::new(
                StorageErrorKind::Corruption,
                "invalid legacy disk index payload",
            ));
        }
        let wrapped = versions::initial_live(versions::EMPTY, final_seq).map_err(corrupt)?;
        batch.put(fresh, key, wrapped)?;
    }
    batch.flush(fresh)
}

/// Rebase and publish a transaction whose base root is no longer current.
/// The caller holds the coordinator lock, so `final_seq` is reserved.
pub(super) fn rebase_commit(
    store: &mut DiskStore,
    tx: &super::Transaction,
    current_state: &State,
    current_pages: &DiskSnapshot,
    options: &Options,
    spill: Config,
    pragmas: PragmaSettings,
) -> StorageResult<CommitReceipt> {
    let current_root = store.live_root()?;
    let final_seq = current_root
        .generation
        .checked_add(1)
        .ok_or_else(|| StorageError::new(StorageErrorKind::NotCommitted, "commit sequence exhausted"))?;
    let current_versioned = pages_versioned(current_pages)?;
    let current_seq = current_pages.commit_seq();

    let base_pages = store.snapshot_at(tx.rows.base_root())?;
    let base_versioned = base_pages_versioned(&base_pages)?;
    let base_seq = base_pages.commit_seq;
    let changes = changed_keys(tx, &base_pages, base_versioned, tx.versioned)?;
    let staged_tables: BTreeSet<u64> = {
        let mut tables = BTreeSet::new();
        for change in &changes {
            if let Some(table) = key_table(&change.key)? {
                tables.insert(table);
            }
        }
        tables
    };
    let (mut merged_state, schema_changes) =
        merge_state(tx.base_state.as_ref(), &tx.state, current_state)?;
    for schema in &schema_changes {
        if schema.staged
            && table_data_changed(
                &base_pages,
                current_pages,
                schema.table,
                base_versioned,
                base_seq,
                current_versioned,
                current_seq,
            )?
        {
            return Err(conflict(format!(
                "write conflict on table schema {}",
                schema.table
            )));
        }
        if schema.current && staged_tables.contains(&schema.table) {
            return Err(conflict(format!(
                "write conflict on table schema {}",
                schema.table
            )));
        }
    }
    let mut apply = Vec::with_capacity(changes.len());
    for change in changes {
        if data_or_index(&change.key) {
            // Compare logical payloads, not raw version-record bytes: cleanup
            // may prune older versions from a committed chain without changing
            // the value any snapshot sees, and that is not a write conflict.
            let current_raw = current_pages.page_get(&change.key)?;
            let current_logical = logical_raw(current_raw.as_deref(), current_versioned, current_seq)?;
            if current_logical != change.base {
                return Err(conflict(format!("write conflict on key {:?}", change.key)));
            }
        } else {
            let current = current_pages.page_get(&change.key)?;
            if current != change.base {
                let same_marker = marker_key(&change.key) && current == change.value;
                if !same_marker {
                    return Err(conflict(format!(
                        "write conflict on key {:?}",
                        change.key
                    )));
                }
                // Idempotent layout/index-digest/MVCC marker written by both.
                continue;
            }
        }
        apply.push(change);
    }

    let mut fresh = store.begin()?;
    if fresh.sequence() != final_seq {
        return Err(StorageError::new(
            StorageErrorKind::NotCommitted,
            "disk transaction sequence mismatch",
        ));
    }
    let use_versioning = tx.versioned || current_versioned;
    if tx.versioned && !current_versioned {
        upgrade_root_to_versioned(&mut fresh, final_seq)?;
    }
    let watermark = Versioning::new(final_seq, fresh.oldest_pinned_commit_seq()).watermark;
    let live_tables: BTreeSet<u64> = merged_state
        .identities
        .values()
        .map(|identity| identity.id.0)
        .collect();

    // Markers and non-data metadata first: versioned record writes may add the
    // history marker again afterwards.
    for change in apply.iter().filter(|change| !data_or_index(&change.key)) {
        apply_raw(&mut fresh, change.key.clone(), change.value.clone())?;
    }
    if use_versioning {
        let versioning = Versioning::new(final_seq, Some(watermark));
        for change in apply.iter().filter(|change| data_or_index(&change.key)) {
            if !key_table_live(&change.key, &live_tables)? {
                // Dropped/rebuilt table ranges need no tombstone in the new
                // catalog root; old snapshots keep their own immutable root.
                fresh.remove(change.key.clone())?;
                continue;
            }
            let encoded = versions::write_record(
                &mut fresh,
                &change.key,
                change.value.as_deref(),
                versioning,
            )
            .map_err(corrupt)?;
            match encoded {
                Some(value) => fresh.put(change.key.clone(), value)?,
                None => fresh.remove(change.key.clone())?,
            }
        }
        if tx.versioned {
            fresh.put(
                versions::mvcc_marker_key(),
                versions::MVCC_MARKER.to_vec(),
            )?;
        }
    } else {
        for change in apply.iter().filter(|change| data_or_index(&change.key)) {
            if !key_table_live(&change.key, &live_tables)? {
                fresh.remove(change.key.clone())?;
                continue;
            }
            apply_raw(&mut fresh, change.key.clone(), change.value.clone())?;
        }
    }
    if use_versioning {
        if let Some(layout) = fresh.get(&super::layout_marker())? {
            if layout.as_slice() != super::INDEX_LAYOUT {
                return Err(StorageError::new(
                    StorageErrorKind::Corruption,
                    "unknown disk index layout marker",
                ));
            }
        }
    }

    merged_state.commit_seq = final_seq;
    let meta = codec::checkpoint(&merged_state, 0, options.max_wal_payload_bytes)
        .map_err(v2_error)?;
    fresh.put(vec![Value::Integer(super::META)], meta)?;
    super::gc_pages(&mut fresh).map_err(storage_error)?;

    let merged_snapshot = Snapshot {
        state: Arc::new(merged_state),
        layout: Arc::default(),
        versioned: Arc::default(),
        pages: fresh.snapshot(),
        options: options.clone(),
        spill,
        pragmas,
        active_writers: Arc::new(AtomicUsize::new(0)),
        resources: crate::v2::resources::current_or_new(options.resource_limits),
    };
    let control = ExecutionControl::new(
        options.execution_limits,
        options.cancellation.clone(),
    );
    control.set_pragmas(pragmas);
    let empty = Bindings::empty();
    let bindings = Bindings::Controlled {
        bindings: &empty,
        control: &control,
    };
    bindings.step(0).map_err(storage_error)?;
    super::validate(&merged_snapshot, &bindings, spill, true)
        .map_err(|error| conflict(format!("write conflict: {}", error.message)))?;
    drop(merged_snapshot);

    store.commit(fresh)
}
