//! Catalog: tables, indexes, constraint validation and durable storage.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use crate::ast::{Collation, ColumnDef, Statement, TableConstraint};
use crate::error::{Error, Result};
use crate::value::{DataType, Row, Value};

const MAGIC: &str = "RUSQL";

/// `(index name, [(row offset, indexed key)])` for rows waiting to be appended.
type PendingKeys = (String, Vec<(usize, Vec<Value>)>);
/// `(index name, [(row position, old key, new key)])` for rows being updated.
type UpdatePlan = (String, Vec<(usize, Option<Vec<Value>>, Option<Vec<Value>>)>);
/// Table constraints plus the table they constrain and whether it is temporary.
type ConstraintEntry<'a> = (String, bool, &'a Table, &'a Vec<TableConstraint>);

#[derive(Debug, Clone, PartialEq)]
pub struct IndexKey {
    pub expr: crate::ast::Expr,
    pub collation: Collation,
}

#[derive(Debug, Clone)]
pub struct IndexDef {
    pub name: String,
    /// Display/plain column names for simple indexes.
    pub columns: Vec<String>,
    pub unique: bool,
    /// Derived structure: normalized indexed key -> row positions.
    pub map: BTreeMap<Vec<Value>, Vec<usize>>,
    /// Indexed column/expression keys and their effective collations.
    pub keys: Vec<IndexKey>,
    /// Partial-index predicate; rows evaluating false/NULL are not indexed.
    pub where_clause: Option<crate::ast::Expr>,
}

#[derive(Debug, Clone)]
pub struct Table {
    pub name: String,
    pub columns: Vec<ColumnDef>,
    pub rows: Vec<Row>,
    pub indexes: BTreeMap<String, IndexDef>,
}

#[derive(Debug, Clone)]
pub struct ViewDef {
    pub name: String,
    pub columns: Vec<String>,
    pub query: Box<Statement>,
}

#[derive(Debug, Clone)]
pub struct TriggerDef {
    pub name: String,
    pub timing: crate::ast::TriggerTiming,
    pub event: crate::ast::TriggerEvent,
    pub table: String,
    pub when: Option<crate::ast::Expr>,
    pub body: Vec<crate::ast::Statement>,
}

#[derive(Debug, Clone, Default)]
pub struct TempCatalog {
    pub tables: BTreeMap<String, Table>,
    pub constraints: BTreeMap<String, Vec<TableConstraint>>,
    pub autoincrement: BTreeMap<String, i64>,
}

impl TempCatalog {
    pub fn is_empty(&self) -> bool {
        self.tables.is_empty() && self.constraints.is_empty() && self.autoincrement.is_empty()
    }
}

#[derive(Debug, Clone, Default)]
pub struct Catalog {
    pub tables: BTreeMap<String, Table>,
    /// Table constraints are separate to preserve existing Table/ColumnDef literals.
    pub constraints: BTreeMap<String, Vec<TableConstraint>>,
    /// Last AUTOINCREMENT value handed out per table name.
    pub autoincrement: BTreeMap<String, i64>,
    /// Connection-local temporary tables and their metadata; never serialized.
    pub temp: TempCatalog,
    /// User version stored by `PRAGMA user_version`.
    pub user_version: i32,
    /// Named read-only views, stored as rendered query text.
    pub views: BTreeMap<String, ViewDef>,
    /// Row triggers keyed by lower-case name.
    pub triggers: BTreeMap<String, TriggerDef>,
    /// Persisted `ANALYZE` statistics keyed by lower-case main table name.
    pub(crate) stats: BTreeMap<String, crate::stats::TableStats>,
    /// Attached databases keyed by lower-case alias. Not serialized with the
    /// main catalog; each attached catalog is saved to its own file.
    pub attached: BTreeMap<String, Catalog>,
    /// Attached file paths with a writable flag (paged attached files are read-only).
    pub attached_files: BTreeMap<String, (std::path::PathBuf, bool)>,
}

pub(crate) fn trigger_from_create(
    name: &str,
    timing: crate::ast::TriggerTiming,
    event: crate::ast::TriggerEvent,
    table: &str,
    when: Option<crate::ast::Expr>,
    body: Vec<crate::ast::Statement>,
) -> Result<TriggerDef> {
    let name = name.to_ascii_lowercase();
    if name.is_empty() {
        return Err(Error::new("trigger name cannot be empty"));
    }
    let table = table.to_ascii_lowercase();
    if table.contains('.') {
        return Err(Error::new("triggers on attached tables are not supported"));
    }
    Ok(TriggerDef {
        name,
        timing,
        event,
        table,
        when,
        body,
    })
}

/// Map a list of column names to column positions, case-insensitively.
pub fn resolve_columns(columns: &[ColumnDef], names: &[String]) -> Result<Vec<usize>> {
    let mut out = Vec::with_capacity(names.len());
    for n in names {
        let idx = columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(n))
            .ok_or_else(|| Error::new(format!("no such column: {n}")))?;
        out.push(idx);
    }
    Ok(out)
}

fn validate_value(column: &ColumnDef, value: &Value, check_null: bool) -> Result<()> {
    if value.is_null() {
        if check_null && (column.not_null || column.primary_key) {
            return Err(Error::new(format!(
                "column '{}' cannot be NULL",
                column.name
            )));
        }
        return Ok(());
    }
    let valid = matches!(
        (column.data_type, value),
        (DataType::Integer, Value::Integer(_))
            | (DataType::Real, Value::Real(_))
            | (DataType::Text, Value::Text(_))
            | (DataType::Blob, Value::Blob(_))
            | (DataType::Boolean, Value::Boolean(_))
    );
    if !valid {
        return Err(Error::new(format!(
            "column '{}' requires {}, found {}",
            column.name,
            column.data_type.name(),
            value.type_name()
        )));
    }
    Ok(())
}

fn encode_name(name: &str) -> String {
    Value::Text(name.to_string()).encode()
}

fn decode_name(encoded: &str) -> Result<String> {
    let name = match Value::decode(encoded)? {
        Value::Text(name) => name,
        _ => return Err(Error::new("identifier must use text encoding")),
    };
    if name.is_empty() {
        return Err(Error::new("identifier cannot be empty"));
    }
    Ok(name)
}

fn decode_flag(flag: &str) -> Result<bool> {
    match flag {
        "0" => Ok(false),
        "1" => Ok(true),
        _ => Err(Error::new(format!("invalid storage flag: {flag}"))),
    }
}

impl Table {
    pub(crate) fn integer_primary_key(&self) -> Option<usize> {
        let mut keys = self
            .columns
            .iter()
            .enumerate()
            .filter(|(_, column)| column.primary_key);
        let (index, column) = keys.next()?;
        if keys.next().is_some() || column.data_type != crate::value::DataType::Integer {
            return None;
        }
        Some(index)
    }
    /// Unconditional single-column key, excluding partial or expression
    /// indexes that cannot establish the order of all primary keys. Declared
    /// index ordinals precede implicit composite constraints on disk.
    pub(crate) fn integer_primary_index(&self) -> Option<(usize, &IndexDef)> {
        let primary = &self.columns[self.integer_primary_key()?].name;
        self.indexes.values().enumerate().find(|(_, index)| {
            let [key] = index.keys.as_slice() else { return false };
            index.unique && index.where_clause.is_none()
                && matches!(&key.expr, crate::ast::Expr::Column {table: None, name} if name.eq_ignore_ascii_case(primary))
        })
    }

    pub(crate) fn resident_auto_max(&self, position: usize) -> i64 {
        if let Some((key, _)) = self
            .integer_primary_index()
            .and_then(|(_, index)| index.map.last_key_value())
        {
            if let [Value::Integer(value)] = key.as_slice() {
                return *value;
            }
        }
        // Legacy in-memory catalogs may still have column-only index definitions.
        self.rows
            .iter()
            .filter_map(|row| match row.get(position) {
                Some(Value::Integer(value)) => Some(*value),
                _ => None,
            })
            .max()
            .unwrap_or(0)
    }

    pub(crate) fn validate_schema(&self) -> Result<()> {
        if self.name.is_empty() || self.columns.is_empty() {
            return Err(Error::new("table needs a name and at least one column"));
        }
        let mut names = HashSet::new();
        for c in &self.columns {
            if c.name.is_empty() || !names.insert(c.name.to_ascii_lowercase()) {
                return Err(Error::new("empty or duplicate column name"));
            }
            if c.autoincrement
                && (!c.primary_key || c.data_type != DataType::Integer || !c.not_null)
            {
                return Err(Error::new(
                    "AUTOINCREMENT is only allowed on an INTEGER PRIMARY KEY column",
                ));
            }
            if let Some(v) = &c.default {
                validate_value(c, v, true)?;
            }
            if (c.unique || c.primary_key)
                && !self.indexes.values().any(|idx| {
                    idx.unique
                        && idx.columns.len() == 1
                        && idx.columns[0].eq_ignore_ascii_case(&c.name)
                })
            {
                return Err(Error::new(format!(
                    "missing unique index for column '{}'",
                    c.name
                )));
            }
        }
        if self.columns.iter().filter(|c| c.primary_key).count() > 1 {
            return Err(Error::new("only one PRIMARY KEY column is supported"));
        }
        let mut names = HashSet::new();
        for (name, idx) in &self.indexes {
            if name.is_empty() || name != &idx.name || !names.insert(name.to_ascii_lowercase()) {
                return Err(Error::new("empty, inconsistent or duplicate index name"));
            }
            if idx.keys.is_empty() && idx.columns.is_empty() {
                return Err(Error::new("an index needs at least one column"));
            }
            if !idx.keys.is_empty() {
                crate::index::validate_index(self, idx)?;
            } else {
                let positions = resolve_columns(&self.columns, &idx.columns)?;
                if positions.iter().collect::<HashSet<_>>().len() != positions.len() {
                    return Err(Error::new("duplicate index column"));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn validate_row(&self, row: &Row) -> Result<()> {
        if row.len() != self.columns.len() {
            return Err(Error::new(format!(
                "row in table '{}' has {} values, expected {}",
                self.name,
                row.len(),
                self.columns.len()
            )));
        }
        for (c, v) in self.columns.iter().zip(row) {
            validate_value(c, v, true)?;
        }
        Ok(())
    }

    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(name))
    }

    /// Rebuild every derived index map from the current rows.
    pub fn rebuild_indexes(&mut self) -> Result<()> {
        self.validate_schema()?;
        for row in &self.rows {
            self.validate_row(row)?;
        }
        let rows = &self.rows;
        let mut rebuilt = Vec::new();
        for (name, idx) in &self.indexes {
            let mut map: BTreeMap<Vec<Value>, Vec<usize>> = BTreeMap::new();
            for (ri, row) in rows.iter().enumerate() {
                let Some(key) = crate::index::key_for_row(self, idx, row)? else {
                    continue;
                };
                if idx.unique && !key.iter().any(Value::is_null) && map.contains_key(&key) {
                    return Err(Error::new(format!(
                        "duplicate value violates unique constraint '{name}'"
                    )));
                }
                map.entry(key).or_default().push(ri);
            }
            rebuilt.push((name.clone(), map));
        }
        for (name, map) in rebuilt {
            self.indexes.get_mut(&name).expect("index vanished").map = map;
        }
        Ok(())
    }

    /// Append rows, checking NOT NULL and unique constraints against the
    /// existing table through its index maps. Nothing changes on error.
    pub fn append_rows(&mut self, new_rows: Vec<Row>) -> Result<()> {
        self.validate_schema()?;
        for row in &new_rows {
            self.validate_row(row)?;
        }
        let base = self.rows.len();
        let mut pending: Vec<PendingKeys> = Vec::new();
        for (name, idx) in &self.indexes {
            let mut seen: BTreeMap<Vec<Value>, ()> = BTreeMap::new();
            let mut keys = Vec::with_capacity(new_rows.len());
            for (offset, row) in new_rows.iter().enumerate() {
                let Some(key) = crate::index::key_for_row(self, idx, row)? else {
                    continue;
                };
                // SQL allows multiple NULLs in a unique index.
                if idx.unique && !key.iter().any(Value::is_null) {
                    let duplicate =
                        idx.map.contains_key(&key) || seen.insert(key.clone(), ()).is_some();
                    if duplicate {
                        return Err(Error::new(format!(
                            "duplicate value violates unique constraint '{name}'"
                        )));
                    }
                }
                keys.push((offset, key));
            }
            pending.push((name.clone(), keys));
        }

        self.rows.extend(new_rows);
        for (name, keys) in pending {
            let idx = self.indexes.get_mut(&name).expect("index vanished");
            for (offset, key) in keys {
                idx.map.entry(key).or_default().push(base + offset);
            }
        }
        Ok(())
    }

    /// Remove rows by position. Removing rows cannot violate a constraint, so
    /// only the derived index entries are remapped to the new positions.
    pub fn remove_rows(&mut self, removed: &HashSet<usize>) -> Result<()> {
        if removed.iter().any(|&pos| pos >= self.rows.len()) {
            return Err(Error::new("row position is out of bounds"));
        }
        if removed.is_empty() {
            return Ok(());
        }
        let mut sorted: Vec<usize> = removed.iter().copied().collect();
        sorted.sort_unstable();

        // Compact rows in one pass with a cursor into the sorted removals, so
        // the surviving rows are copied once and no hash lookup runs per row.
        let mut kept = Vec::with_capacity(self.rows.len() - sorted.len());
        let mut next = 0usize;
        for (ri, row) in std::mem::take(&mut self.rows).into_iter().enumerate() {
            if next < sorted.len() && sorted[next] == ri {
                next += 1;
            } else {
                kept.push(row);
            }
        }
        crate::v2::identity_tracking::removed(&self.name, removed);
        self.rows = kept;

        // Index entries are position-keyed: drop removed positions, then shift
        // survivors by the number of removed positions before them. Both
        // lookups use the sorted list instead of hashing every entry.
        for idx in self.indexes.values_mut() {
            idx.map.retain(|_, positions| {
                positions.retain(|p| sorted.binary_search(p).is_err());
                for p in positions.iter_mut() {
                    *p -= sorted.partition_point(|&r| r < *p);
                }
                !positions.is_empty()
            });
        }
        Ok(())
    }

    /// Apply `(row position, replacement row)` pairs. Constraints are checked
    /// against the untouched table first, so a failure leaves it unchanged.
    pub fn apply_updates(&mut self, updates: Vec<(usize, Row)>) -> Result<()> {
        if updates.is_empty() {
            return Ok(());
        }
        self.validate_schema()?;
        let mut positions = HashSet::new();
        for (pos, row) in &updates {
            let old = self
                .rows
                .get(*pos)
                .ok_or_else(|| Error::new("row position is out of bounds"))?;
            if !positions.insert(*pos) {
                return Err(Error::new("duplicate row position in update"));
            }
            self.validate_row(old)?;
            self.validate_row(row)?;
        }
        let touched: HashSet<usize> = updates.iter().map(|(pos, _)| *pos).collect();
        let mut plans: Vec<UpdatePlan> = Vec::new();
        for (name, idx) in &self.indexes {
            let mut seen: BTreeMap<Vec<Value>, ()> = BTreeMap::new();
            let mut plan = Vec::with_capacity(updates.len());
            for (pos, row) in &updates {
                let old_key = crate::index::key_for_row(self, idx, &self.rows[*pos])?;
                let new_key = crate::index::key_for_row(self, idx, row)?;
                if idx.unique {
                    if let Some(new_key) = &new_key {
                        if !new_key.iter().any(Value::is_null) {
                            // Rows being updated leave the table, so only
                            // untouched rows can clash with them.
                            let clash = idx
                                .map
                                .get(new_key)
                                .is_some_and(|ps| ps.iter().any(|p| !touched.contains(p)))
                                || seen.insert(new_key.clone(), ()).is_some();
                            if clash {
                                return Err(Error::new(format!(
                                    "duplicate value violates unique constraint '{name}'"
                                )));
                            }
                        }
                    }
                }
                plan.push((*pos, old_key, new_key));
            }
            plans.push((name.clone(), plan));
        }

        for (name, plan) in plans {
            let idx = self.indexes.get_mut(&name).expect("index vanished");
            for (pos, old_key, new_key) in &plan {
                if old_key == new_key {
                    continue;
                }
                if let Some(old_key) = old_key {
                    let now_empty = match idx.map.get_mut(old_key) {
                        Some(ps) => {
                            ps.retain(|p| p != pos);
                            ps.is_empty()
                        }
                        None => false,
                    };
                    if now_empty {
                        idx.map.remove(old_key);
                    }
                }
                if let Some(new_key) = new_key {
                    idx.map.entry(new_key.clone()).or_default().push(*pos);
                }
            }
        }
        for (pos, row) in updates {
            self.rows[pos] = row;
        }
        Ok(())
    }
}

impl Catalog {
    /// Bare table name for temp/main qualified references; attached names stay
    /// qualified.
    pub fn bare_table_name(name: &str) -> String {
        let key = name.to_ascii_lowercase();
        if let Some((schema, table)) = key.split_once('.') {
            if schema == "temp" || schema == "main" {
                return table.to_string();
            }
        }
        key
    }

    /// Whether `name` resolves to a temporary table (explicit `temp.name` or
    /// an unqualified name shadowed by a temp table).
    pub fn constraint_entries(&self) -> Result<Vec<ConstraintEntry<'_>>> {
        let mut out = Vec::new();
        for (name, constraints) in &self.constraints {
            let table = self
                .tables
                .get(name)
                .ok_or_else(|| Error::new(format!("no such table: {name}")))?;
            out.push((name.clone(), false, table, constraints));
        }
        for (name, constraints) in &self.temp.constraints {
            let table = self
                .temp
                .tables
                .get(name)
                .ok_or_else(|| Error::new(format!("no such table: {name}")))?;
            out.push((name.clone(), true, table, constraints));
        }
        Ok(out)
    }

    pub fn table_is_temp(&self, name: &str) -> bool {
        let key = name.to_ascii_lowercase();
        if let Some((schema, table)) = key.split_once('.') {
            return schema == "temp" && self.temp.tables.contains_key(table);
        }
        self.temp.tables.contains_key(&key)
    }

    pub fn temp_qualified(name: &str) -> Option<&str> {
        let (schema, table) = name.split_once('.')?;
        if schema.eq_ignore_ascii_case("temp") {
            Some(table)
        } else {
            None
        }
    }

    pub fn main_qualified(name: &str) -> Option<&str> {
        let (schema, table) = name.split_once('.')?;
        if schema.eq_ignore_ascii_case("main") {
            Some(table)
        } else {
            None
        }
    }

    /// View addressed by a DML target name: unqualified names respect temp
    /// shadows, `main.name` selects the main view, and attached schemas are
    /// left to the table path.
    pub(crate) fn dml_view(&self, name: &str) -> Option<&ViewDef> {
        let key = name.to_ascii_lowercase();
        let bare = if let Some((schema, table)) = key.split_once('.') {
            if schema == "main" {
                table
            } else {
                return None;
            }
        } else {
            if self.temp.tables.contains_key(&key) {
                return None;
            }
            key.as_str()
        };
        self.views.get(bare)
    }

    /// Check loaded or replayed triggers against their table/view targets.
    pub(crate) fn validate_trigger_targets(&self) -> Result<()> {
        for trigger in self.triggers.values() {
            let key = trigger.table.to_ascii_lowercase();
            let is_view = self.views.contains_key(&key);
            let is_table = self.tables.contains_key(&key);
            match trigger.timing {
                crate::ast::TriggerTiming::InsteadOf => {
                    if !is_view || is_table {
                        return Err(Error::new(format!(
                            "INSTEAD OF trigger '{}' must target a view",
                            trigger.name
                        )));
                    }
                }
                crate::ast::TriggerTiming::Before | crate::ast::TriggerTiming::After => {
                    if !is_table || is_view {
                        return Err(Error::new(format!(
                            "trigger '{}' targets missing table '{}'",
                            trigger.name, trigger.table
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    pub fn get_table(&self, name: &str) -> Result<&Table> {
        let key = name.to_ascii_lowercase();
        if let Some((schema, table)) = key.split_once('.') {
            let found = match schema {
                "temp" => self.temp.tables.get(table),
                "main" => self.tables.get(table),
                _ => self
                    .attached
                    .get(schema)
                    .ok_or_else(|| Error::new(format!("no such table: {name}")))?
                    .tables
                    .get(table),
            };
            return found.ok_or_else(|| Error::new(format!("no such table: {name}")));
        }
        self.temp
            .tables
            .get(&key)
            .or_else(|| self.tables.get(&key))
            .ok_or_else(|| Error::new(format!("no such table: {name}")))
    }

    pub fn get_table_mut(&mut self, name: &str) -> Result<&mut Table> {
        let key = name.to_ascii_lowercase();
        if let Some((schema, table)) = key.split_once('.') {
            let found = match schema {
                "temp" => self.temp.tables.get_mut(table),
                "main" => self.tables.get_mut(table),
                _ => self
                    .attached
                    .get_mut(schema)
                    .ok_or_else(|| Error::new(format!("no such table: {name}")))?
                    .tables
                    .get_mut(table),
            };
            return found.ok_or_else(|| Error::new(format!("no such table: {name}")));
        }
        if self.temp.tables.contains_key(&key) {
            return self
                .temp
                .tables
                .get_mut(&key)
                .ok_or_else(|| Error::new(format!("no such table: {name}")));
        }
        self.tables
            .get_mut(&key)
            .ok_or_else(|| Error::new(format!("no such table: {name}")))
    }

    pub fn contains_table(&self, name: &str) -> bool {
        self.get_table(name).is_ok()
    }

    pub fn constraints_for(&self, name: &str) -> Option<&Vec<TableConstraint>> {
        let key = name.to_ascii_lowercase();
        if let Some((schema, table)) = key.split_once('.') {
            return match schema {
                "temp" => self.temp.constraints.get(table),
                "main" => self.constraints.get(table),
                _ => self
                    .attached
                    .get(schema)
                    .and_then(|catalog| catalog.constraints.get(table)),
            };
        }
        if self.temp.tables.contains_key(&key) {
            self.temp.constraints.get(&key)
        } else {
            self.constraints.get(&key)
        }
    }

    /// Constraints for a table descriptor in an explicit namespace.
    pub fn constraints_for_table_in(
        &self,
        table: &Table,
        temporary: bool,
    ) -> Option<&Vec<TableConstraint>> {
        let key = table.name.to_ascii_lowercase();
        if temporary {
            self.temp.constraints.get(&key)
        } else {
            self.constraints.get(&key)
        }
    }

    /// Constraints belonging to `table`, using namespace resolution with a
    /// pointer fallback for cloned descriptors.
    pub fn constraints_for_table(&self, table: &Table) -> Option<&Vec<TableConstraint>> {
        let key = table.name.to_ascii_lowercase();
        if let Some(temp) = self.temp.tables.get(&key) {
            if std::ptr::eq(temp, table) {
                return self.temp.constraints.get(&key);
            }
        }
        if let Some(main) = self.tables.get(&key) {
            if std::ptr::eq(main, table) || !self.temp.tables.contains_key(&key) {
                return self.constraints.get(&key);
            }
        }
        self.temp.constraints.get(&key)
    }

    pub fn set_table_constraints(
        &mut self,
        name: &str,
        temporary: bool,
        constraints: Vec<TableConstraint>,
    ) {
        let key = Catalog::bare_table_name(name);
        if temporary {
            self.temp.constraints.insert(key, constraints);
        } else {
            self.constraints.insert(key, constraints);
        }
    }

    pub fn remove_table_constraints(&mut self, name: &str) -> Option<Vec<TableConstraint>> {
        let key = name.to_ascii_lowercase();
        if key.starts_with("temp.") {
            return self
                .temp
                .constraints
                .remove(key.strip_prefix("temp.").unwrap());
        }
        if key.starts_with("main.") {
            return self.constraints.remove(key.strip_prefix("main.").unwrap());
        }
        if self.temp.tables.contains_key(&key) {
            self.temp.constraints.remove(&key)
        } else {
            self.constraints.remove(&key)
        }
    }

    pub fn remove_table(&mut self, name: &str) -> Option<Table> {
        let key = name.to_ascii_lowercase();
        let (temporary, table_key) = if let Some((schema, table)) = key.split_once('.') {
            match schema {
                "temp" => (true, table.to_string()),
                "main" => (false, table.to_string()),
                _ => return None,
            }
        } else if self.temp.tables.contains_key(&key) {
            (true, key.clone())
        } else {
            (false, key.clone())
        };
        let removed = if temporary {
            self.temp.tables.remove(&table_key)
        } else {
            self.tables.remove(&table_key)
        }?;
        if temporary {
            self.temp.constraints.remove(&table_key);
            self.temp.autoincrement.remove(&table_key);
        } else {
            self.constraints.remove(&table_key);
            self.autoincrement.remove(&table_key);
        }
        Some(removed)
    }

    /// Reject writes to a read-only (paged, attached) database.
    pub fn ensure_writable(&self, name: &str) -> Result<()> {
        let key = name.to_ascii_lowercase();
        if let Some((schema, _)) = key.split_once('.') {
            if schema == "temp" || schema == "main" {
                return Ok(());
            }
            if matches!(self.attached_files.get(schema), Some((_, false))) {
                return Err(Error::new(format!(
                    "attached database {schema} is read-only"
                )));
            }
        }
        Ok(())
    }

    pub fn get_autoincrement(&self, table: &str) -> Option<i64> {
        let key = table.to_ascii_lowercase();
        if let Some((schema, name)) = key.split_once('.') {
            return match schema {
                "temp" => self.temp.autoincrement.get(name).copied(),
                "main" => self.autoincrement.get(name).copied(),
                _ => self
                    .attached
                    .get(schema)
                    .and_then(|catalog| catalog.autoincrement.get(name).copied()),
            };
        }
        if self.temp.tables.contains_key(&key) {
            self.temp.autoincrement.get(&key).copied()
        } else {
            self.autoincrement.get(&key).copied()
        }
    }

    pub fn set_autoincrement(&mut self, table: &str, value: i64) {
        let key = table.to_ascii_lowercase();
        if let Some((schema, name)) = key.split_once('.') {
            match schema {
                "temp" => {
                    self.temp.autoincrement.insert(name.to_string(), value);
                }
                "main" => {
                    self.autoincrement.insert(name.to_string(), value);
                }
                _ => {
                    if let Some(catalog) = self.attached.get_mut(schema) {
                        catalog.autoincrement.insert(name.to_string(), value);
                    }
                }
            }
            return;
        }
        if self.temp.tables.contains_key(&key) {
            self.temp.autoincrement.insert(key, value);
        } else {
            self.autoincrement.insert(key, value);
        }
    }

    /// Drop persisted statistics for one table affected by DDL.
    pub(crate) fn invalidate_stats_for_table(&mut self, name: &str) {
        let key = name.to_ascii_lowercase();
        if let Some((schema, table)) = key.split_once('.') {
            match schema {
                "main" => {
                    self.stats.remove(table);
                }
                "temp" => {}
                _ => {
                    if let Some(attached) = self.attached.get_mut(schema) {
                        attached.stats.remove(table);
                    }
                }
            }
            return;
        }
        if self.temp.tables.contains_key(&key) {
            return;
        }
        self.stats.remove(&key);
    }

    /// Drop statistics whose rows a DML statement may change, including
    /// trigger and foreign-key cascade targets in the same catalog.
    pub(crate) fn invalidate_stats_for_dml(&mut self, target: &str) {
        let key = target.to_ascii_lowercase();
        if let Some((schema, _)) = key.split_once('.') {
            if schema != "main" && schema != "temp" {
                if let Some(attached) = self.attached.get_mut(schema) {
                    attached.stats.clear();
                }
                return;
            }
        }
        self.stats.clear();
    }

    /// Drop statistics when an index is removed without an explicit table.
    pub(crate) fn invalidate_stats_for_index(&mut self, _name: &str) {
        self.stats.clear();
        for attached in self.attached.values_mut() {
            attached.stats.clear();
        }
    }

    /// Save every writable attached catalog to its own file.
    pub fn save_attached(&self) -> Result<()> {
        for (name, (path, writable)) in &self.attached_files {
            if *writable {
                if let Some(catalog) = self.attached.get(name) {
                    catalog.save_to(path)?;
                }
            }
        }
        Ok(())
    }

    /// Tagged text fields encode identifiers, so quoted SQL names
    /// containing tabs, newlines, backslashes or commas roundtrip without loss.
    pub fn to_storage_string(&self) -> String {
        let format3 = !self.stats.is_empty();
        let format2 = format3
            || self.tables.values().any(|t| {
                t.columns.iter().any(|c| c.collation.is_some())
                    || t.indexes.values().any(|idx| {
                        idx.where_clause.is_some()
                            || !idx.keys.iter().all(|key| {
                                matches!(&key.expr, crate::ast::Expr::Column { table: None, .. })
                            })
                    })
            });
        let mut s = format!("{MAGIC}\n");
        if format3 {
            s.push_str("FORMAT\t3\n");
        } else if format2 {
            s.push_str("FORMAT\t2\n");
        }
        if self.user_version != 0 {
            s.push_str(&format!("USER_VERSION\t{}\n", self.user_version));
        }
        for t in self.tables.values() {
            s.push_str(&format!("TABLE\t{}\n", encode_name(&t.name)));
            for c in &t.columns {
                s.push_str(&format!(
                    "COL\t{}\t{}\t{}\t{}\t{}\t{}",
                    encode_name(&c.name),
                    c.data_type.name(),
                    u8::from(c.not_null),
                    u8::from(c.primary_key),
                    u8::from(c.unique),
                    c.default
                        .as_ref()
                        .map(Value::encode)
                        .unwrap_or_else(|| "-".to_string())
                ));
                if c.autoincrement || c.collation.is_some() {
                    s.push_str(&format!("\t{}", u8::from(c.autoincrement)));
                }
                if let Some(collation) = c.collation {
                    s.push('\t');
                    s.push_str(collation.name());
                }
                s.push('\n');
            }
            for clause in crate::constraints::schema_lines(self, t) {
                s.push_str(&format!("CONS\t{}\n", Value::Text(clause).encode()));
            }
            for idx in t.indexes.values() {
                let legacy = idx.where_clause.is_none()
                    && idx.keys.iter().all(|key| {
                        matches!(&key.expr, crate::ast::Expr::Column { table: None, .. })
                    });
                if legacy {
                    s.push_str(&format!(
                        "IDX\t{}\t{}",
                        encode_name(&idx.name),
                        u8::from(idx.unique)
                    ));
                    for key in &idx.keys {
                        if let crate::ast::Expr::Column { name, .. } = &key.expr {
                            s.push('\t');
                            s.push_str(&encode_name(name));
                        }
                    }
                    s.push('\n');
                } else {
                    let where_sql = idx
                        .where_clause
                        .as_ref()
                        .and_then(|expr| crate::render::expr_sql(expr).ok())
                        .unwrap_or_else(|| "-".to_string());
                    s.push_str(&format!(
                        "IDX2\t{}\t{}\t{}",
                        encode_name(&idx.name),
                        u8::from(idx.unique),
                        Value::Text(where_sql).encode()
                    ));
                    for key in &idx.keys {
                        let key_sql = crate::render::expr_sql(&key.expr)
                            .unwrap_or_else(|_| "NULL".to_string());
                        s.push('\t');
                        s.push_str(&Value::Text(key_sql).encode());
                    }
                    s.push('\n');
                }
            }
            if let Some(value) = self.autoincrement.get(&t.name.to_ascii_lowercase()) {
                s.push_str(&format!("AUTO\t{value}\n"));
            }
            for row in &t.rows {
                s.push_str("ROW");
                for v in row {
                    s.push('\t');
                    s.push_str(&v.encode());
                }
                s.push('\n');
            }
            s.push_str("ENDTABLE\n");
        }
        for (table, stats) in &self.stats {
            s.push_str(&format!(
                "STATS\t{}\t{}\n",
                encode_name(table),
                Value::Text(stats.encode()).encode()
            ));
        }
        for view in self.views.values() {
            let sql = crate::render::statement_sql(&view.query)
                .unwrap_or_else(|_| "SELECT NULL WHERE 0".to_string());
            s.push_str(&format!("VIEW\t{}", encode_name(&view.name)));
            for column in &view.columns {
                s.push('\t');
                s.push_str(&encode_name(column));
            }
            s.push('\t');
            s.push_str(&Value::Text(sql).encode());
            s.push('\n');
        }
        for trigger in self.triggers.values() {
            if let Ok(sql) = crate::render::trigger_sql(trigger) {
                s.push_str(&format!("TRIGGER\t{}\n", Value::Text(sql).encode()));
            }
        }
        s
    }

    /// Read the RUSQL storage format. Malformed files
    /// fail before a Catalog is returned; constraints are revalidated on load.
    pub fn from_storage_string(data: &str) -> Result<Catalog> {
        let decoded = crate::storage::decode(data)?;
        let mut lines = decoded.catalog.lines();
        match lines.next() {
            Some(MAGIC) => {}
            Some(_) => return Err(Error::new("invalid database file header")),
            None => return Err(Error::new("empty database file")),
        }
        let mut cat = Catalog::default();
        let mut current: Option<Table> = None;
        let mut user_version_seen = false;
        // One reusable field buffer keeps loading free of a heap allocation
        // per record.
        let mut parts: Vec<&str> = Vec::new();
        for (line_no, line) in lines.enumerate() {
            if line.is_empty() {
                continue;
            }
            parts.clear();
            parts.extend(line.split('\t'));
            let invalid = || Error::new(format!("bad {} record at line {}", parts[0], line_no + 2));
            match parts[0] {
                "FORMAT" => {
                    if current.is_some() || parts.len() != 2 {
                        return Err(invalid());
                    }
                    let version: u32 = parts[1]
                        .parse()
                        .map_err(|_| Error::new("invalid catalog format version"))?;
                    if version == 0 || version > 3 {
                        return Err(Error::new("unsupported catalog format version"));
                    }
                }
                "USER_VERSION" => {
                    if current.is_some() || parts.len() != 2 || user_version_seen {
                        return Err(invalid());
                    }
                    cat.user_version = parts[1]
                        .parse()
                        .map_err(|_| Error::new("invalid catalog user_version"))?;
                    user_version_seen = true;
                }
                "TABLE" => {
                    if current.is_some() || parts.len() != 2 {
                        return Err(invalid());
                    }
                    let name = decode_name(parts[1])?;
                    if cat.tables.contains_key(&name.to_ascii_lowercase()) {
                        return Err(Error::new(format!("duplicate table: {name}")));
                    }
                    if !name.is_empty() && cat.autoincrement.contains_key(&name) {
                        return Err(Error::new(format!("duplicate table: {name}")));
                    }
                    current = Some(Table {
                        name,
                        columns: Vec::new(),
                        rows: Vec::new(),
                        indexes: BTreeMap::new(),
                    });
                }
                "COL" => {
                    // Seven base fields; optional trailing AUTOINCREMENT flag
                    // and COLLATE name (9 fields when both are present).
                    if parts.len() < 7 || parts.len() > 9 {
                        return Err(invalid());
                    }
                    let t = current
                        .as_mut()
                        .ok_or_else(|| Error::new("COL outside a table"))?;
                    if !t.rows.is_empty() || !t.indexes.is_empty() {
                        return Err(Error::new("COL after index or row records"));
                    }
                    let name = decode_name(parts[1])?;
                    if t.column_index(&name).is_some() {
                        return Err(Error::new(format!("duplicate column: {name}")));
                    }
                    let data_type = DataType::from_name(parts[2])
                        .ok_or_else(|| Error::new(format!("unknown type: {}", parts[2])))?;
                    let default = if parts[6] == "-" {
                        None
                    } else {
                        // Defaults are converted to their declared column type.
                        Some(Value::decode(parts[6])?.coerce_to(data_type)?)
                    };
                    let not_null = decode_flag(parts[3])?;
                    let primary_key = decode_flag(parts[4])?;
                    let unique = decode_flag(parts[5])?;
                    let autoincrement = if parts.len() >= 8 {
                        decode_flag(parts[7])?
                    } else {
                        false
                    };
                    let collation = if parts.len() == 9 {
                        Some(Collation::from_name(parts[8]).ok_or_else(|| {
                            Error::new(format!("unknown collation: {}", parts[8]))
                        })?)
                    } else {
                        None
                    };
                    if primary_key && !not_null {
                        return Err(Error::new("PRIMARY KEY must be NOT NULL"));
                    }
                    if autoincrement
                        && (!primary_key || data_type != DataType::Integer || !not_null)
                    {
                        return Err(Error::new(
                            "AUTOINCREMENT is only allowed on an INTEGER PRIMARY KEY column",
                        ));
                    }
                    t.columns.push(ColumnDef {
                        name,
                        data_type,
                        not_null,
                        primary_key,
                        unique,
                        default,
                        autoincrement,
                        collation,
                        hidden: false,
                    });
                }
                "CONS" => {
                    if parts.len() != 2 {
                        return Err(invalid());
                    }
                    let t = current
                        .as_ref()
                        .ok_or_else(|| Error::new("CONS outside a table"))?;
                    if t.columns.is_empty() || !t.rows.is_empty() {
                        return Err(Error::new(
                            "constraint must follow columns and precede rows",
                        ));
                    }
                    let sql = match Value::decode(parts[1])? {
                        Value::Text(sql) => sql,
                        _ => return Err(Error::new("constraint must use text encoding")),
                    };
                    let constraint = crate::constraints::decode_clause(&sql)?;
                    cat.constraints
                        .entry(t.name.to_ascii_lowercase())
                        .or_default()
                        .push(constraint);
                }
                "IDX" => {
                    if parts.len() < 4 {
                        return Err(invalid());
                    }
                    let t = current
                        .as_mut()
                        .ok_or_else(|| Error::new("IDX outside a table"))?;
                    if t.columns.is_empty() || !t.rows.is_empty() {
                        return Err(Error::new("index must follow columns and precede rows"));
                    }
                    let name = decode_name(parts[1])?;
                    let unique = decode_flag(parts[2])?;
                    let columns = parts[3..]
                        .iter()
                        .map(|s| decode_name(s))
                        .collect::<Result<Vec<_>>>()?;
                    let keys = columns
                        .iter()
                        .map(|column| IndexKey {
                            expr: crate::ast::Expr::Column {
                                table: None,
                                name: column.clone(),
                            },
                            collation: t
                                .column_index(column)
                                .and_then(|position| t.columns[position].collation)
                                .unwrap_or_default(),
                        })
                        .collect();
                    if t.indexes.keys().any(|n| n.eq_ignore_ascii_case(&name)) {
                        return Err(Error::new(format!("duplicate index: {name}")));
                    }
                    t.indexes.insert(
                        name.clone(),
                        IndexDef {
                            name,
                            columns,
                            unique,
                            map: BTreeMap::new(),
                            keys,
                            where_clause: None,
                        },
                    );
                }
                "IDX2" => {
                    if parts.len() < 5 {
                        return Err(invalid());
                    }
                    let t = current
                        .as_mut()
                        .ok_or_else(|| Error::new("IDX2 outside a table"))?;
                    if t.columns.is_empty() || !t.rows.is_empty() {
                        return Err(Error::new("index must follow columns and precede rows"));
                    }
                    let name = decode_name(parts[1])?;
                    let unique = decode_flag(parts[2])?;
                    let where_clause = match Value::decode(parts[3])? {
                        Value::Text(text) if text == "-" => None,
                        Value::Text(text) => Some(crate::parser::parse_expression(&text)?),
                        _ => return Err(Error::new("index predicate must use text encoding")),
                    };
                    let mut keys = Vec::with_capacity(parts.len() - 4);
                    for part in &parts[4..] {
                        let text = match Value::decode(part)? {
                            Value::Text(text) => text,
                            _ => return Err(Error::new("index key must use text encoding")),
                        };
                        let expr = crate::parser::parse_expression(&text)?;
                        let collation = crate::index::collation_for_expression(&expr, t);
                        keys.push(IndexKey { expr, collation });
                    }
                    let columns = keys
                        .iter()
                        .map(|key| {
                            if let crate::ast::Expr::Column { table: None, name } = &key.expr {
                                name.clone()
                            } else {
                                crate::render::expr_sql(&key.expr)
                                    .unwrap_or_else(|_| "expr".to_string())
                            }
                        })
                        .collect();
                    if t.indexes.keys().any(|n| n.eq_ignore_ascii_case(&name)) {
                        return Err(Error::new(format!("duplicate index: {name}")));
                    }
                    t.indexes.insert(
                        name.clone(),
                        IndexDef {
                            name,
                            columns,
                            unique,
                            map: BTreeMap::new(),
                            keys,
                            where_clause,
                        },
                    );
                }
                "ROW" => {
                    let t = current
                        .as_mut()
                        .ok_or_else(|| Error::new("ROW outside a table"))?;
                    let row = parts[1..]
                        .iter()
                        .map(|v| Value::decode(v))
                        .collect::<Result<Row>>()?;
                    t.validate_row(&row)?;
                    t.rows.push(row);
                }
                "AUTO" => {
                    if parts.len() != 2 {
                        return Err(invalid());
                    }
                    let t = current
                        .as_ref()
                        .ok_or_else(|| Error::new("AUTO outside a table"))?;
                    if t.columns.is_empty()
                        || !t.rows.is_empty()
                        || cat.autoincrement.contains_key(&t.name)
                    {
                        return Err(Error::new("AUTO must follow columns and precede rows"));
                    }
                    let value: i64 = parts[1]
                        .parse()
                        .map_err(|_| Error::new("invalid AUTOINCREMENT counter"))?;
                    if value < 0 {
                        return Err(Error::new("invalid AUTOINCREMENT counter"));
                    }
                    if !t.columns.iter().any(|c| c.autoincrement) {
                        return Err(Error::new(
                            "AUTOINCREMENT counter on a table without AUTOINCREMENT",
                        ));
                    }
                    cat.autoincrement.insert(t.name.to_ascii_lowercase(), value);
                }
                "ENDTABLE" => {
                    if parts.len() != 1 {
                        return Err(invalid());
                    }
                    let mut t = current
                        .take()
                        .ok_or_else(|| Error::new("ENDTABLE without TABLE"))?;
                    t.rebuild_indexes()?;
                    cat.tables.insert(t.name.to_ascii_lowercase(), t);
                }
                "STATS" => {
                    if current.is_some() || parts.len() != 3 {
                        return Err(invalid());
                    }
                    let table = decode_name(parts[1])?;
                    let text = match Value::decode(parts[2])? {
                        Value::Text(text) => text,
                        _ => return Err(Error::new("statistics must use text encoding")),
                    };
                    let stats = crate::stats::TableStats::decode(&text)?;
                    if cat
                        .stats
                        .insert(table.to_ascii_lowercase(), stats)
                        .is_some()
                    {
                        return Err(Error::new(format!("duplicate statistics: {table}")));
                    }
                }
                "TRIGGER" => {
                    if current.is_some() || parts.len() != 2 {
                        return Err(invalid());
                    }
                    let sql = match Value::decode(parts[1])? {
                        Value::Text(sql) => sql,
                        _ => return Err(Error::new("trigger must use text encoding")),
                    };
                    let mut parsed = crate::parser::parse_statements(&sql)?;
                    if parsed.len() != 1 {
                        return Err(Error::new("trigger definition must contain one statement"));
                    }
                    if let crate::ast::Statement::CreateTrigger {
                        name,
                        timing,
                        event,
                        table,
                        when,
                        body,
                        ..
                    } = parsed.remove(0)
                    {
                        let def = trigger_from_create(&name, timing, event, &table, when, body)?;
                        cat.triggers.insert(def.name.clone(), def);
                    } else {
                        return Err(Error::new("stored trigger must be a CREATE TRIGGER"));
                    }
                }
                "VIEW" => {
                    if current.is_some() || parts.len() < 3 {
                        return Err(invalid());
                    }
                    let name = decode_name(parts[1])?;
                    let key = name.to_ascii_lowercase();
                    if cat.tables.contains_key(&key) || cat.views.contains_key(&key) {
                        return Err(Error::new(format!("duplicate table or view: {name}")));
                    }
                    let last = parts.len() - 1;
                    let columns = parts[2..last]
                        .iter()
                        .map(|column| decode_name(column))
                        .collect::<Result<Vec<_>>>()?;
                    let sql = match Value::decode(parts[last])? {
                        Value::Text(sql) => sql,
                        _ => return Err(Error::new("view query must use text encoding")),
                    };
                    let mut parsed = crate::parser::parse_statements(&sql)?;
                    if parsed.len() != 1 {
                        return Err(Error::new("view definition must contain one statement"));
                    }
                    let query = parsed.remove(0);
                    if !crate::query::is_read(&query) {
                        return Err(Error::new("view definition must be a read query"));
                    }
                    cat.views.insert(
                        key,
                        ViewDef {
                            name,
                            columns,
                            query: Box::new(query),
                        },
                    );
                }
                other => return Err(Error::new(format!("unknown record type: {other}"))),
            }
        }
        if current.is_some() {
            return Err(Error::new("unexpected end of database file"));
        }
        if cat.stats.keys().any(|key| !cat.tables.contains_key(key)) {
            return Err(Error::new("statistics refer to a missing table"));
        }
        cat.validate_trigger_targets()?;
        crate::constraints::validate_local(&cat)?;
        Ok(cat)
    }

    /// Save a checksummed snapshot through a synced redo journal and atomic
    /// replacement. The caller must coordinate writers in a trusted directory.
    /// An ordinary error preserves the previous commit; an error beginning with
    /// `commit outcome indeterminate:` requires closing and reopening before
    /// further use, since restart may replay the new commit.
    pub fn save_to(&self, path: &Path) -> Result<()> {
        crate::storage::save(path, &self.to_storage_string())
    }

    pub fn load_from(path: &Path) -> Result<Catalog> {
        Self::load_from_limited(path, 256 * 1024 * 1024)
    }

    pub fn load_from_limited(path: &Path, max_bytes: u64) -> Result<Catalog> {
        let data = crate::storage::read(path, max_bytes)?;
        Catalog::from_storage_string(&data)
    }
}
