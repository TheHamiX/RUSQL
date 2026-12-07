//! Catalog: tables, indexes, constraint validation and durable storage.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::ast::ColumnDef;
use crate::error::{Error, Result};
use crate::value::{DataType, Row, Value};

const MAGIC: &str = "RUSQL";
static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// `(index name, [(row offset, key)])` for rows waiting to be appended.
type PendingKeys = (String, Vec<(usize, Vec<Value>)>);
/// `(index name, [(row position, old key, new key)])` for rows being updated.
type UpdatePlan = (String, Vec<(usize, Vec<Value>, Vec<Value>)>);

#[derive(Debug, Clone)]
pub struct IndexDef {
    pub name: String,
    pub columns: Vec<String>,
    pub unique: bool,
    /// Derived structure: indexed key -> row positions. Rebuilt on mutation.
    pub map: BTreeMap<Vec<Value>, Vec<usize>>,
}

#[derive(Debug, Clone)]
pub struct Table {
    pub name: String,
    pub columns: Vec<ColumnDef>,
    pub rows: Vec<Row>,
    pub indexes: BTreeMap<String, IndexDef>,
}

#[derive(Debug, Clone, Default)]
pub struct Catalog {
    pub tables: BTreeMap<String, Table>,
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
    fn validate_schema(&self) -> Result<()> {
        if self.name.is_empty() || self.columns.is_empty() {
            return Err(Error::new("table needs a name and at least one column"));
        }
        let mut names = HashSet::new();
        for c in &self.columns {
            if c.name.is_empty() || !names.insert(c.name.to_ascii_lowercase()) {
                return Err(Error::new("empty or duplicate column name"));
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
            if idx.columns.is_empty() {
                return Err(Error::new("an index needs at least one column"));
            }
            let positions = resolve_columns(&self.columns, &idx.columns)?;
            if positions.iter().collect::<HashSet<_>>().len() != positions.len() {
                return Err(Error::new("duplicate index column"));
            }
        }
        Ok(())
    }

    fn validate_row(&self, row: &Row) -> Result<()> {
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
        let columns = &self.columns;
        let rows = &self.rows;
        let mut rebuilt = Vec::new();
        for (name, idx) in &self.indexes {
            let col_idxs = resolve_columns(columns, &idx.columns)?;
            let mut map: BTreeMap<Vec<Value>, Vec<usize>> = BTreeMap::new();
            for (ri, row) in rows.iter().enumerate() {
                let key: Vec<Value> = col_idxs.iter().map(|&c| row[c].clone()).collect();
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
            let cols = resolve_columns(&self.columns, &idx.columns)?;
            let mut seen: BTreeMap<Vec<Value>, ()> = BTreeMap::new();
            let mut keys = Vec::with_capacity(new_rows.len());
            for (offset, row) in new_rows.iter().enumerate() {
                let key: Vec<Value> = cols.iter().map(|&c| row[c].clone()).collect();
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
            let cols = resolve_columns(&self.columns, &idx.columns)?;
            let mut seen: BTreeMap<Vec<Value>, ()> = BTreeMap::new();
            let mut plan = Vec::with_capacity(updates.len());
            for (pos, row) in &updates {
                let old_key: Vec<Value> =
                    cols.iter().map(|&c| self.rows[*pos][c].clone()).collect();
                let new_key: Vec<Value> = cols.iter().map(|&c| row[c].clone()).collect();
                if idx.unique && !new_key.iter().any(Value::is_null) {
                    // Rows being updated leave the table, so only untouched
                    // rows can clash with them.
                    let clash = idx
                        .map
                        .get(&new_key)
                        .is_some_and(|ps| ps.iter().any(|p| !touched.contains(p)))
                        || seen.insert(new_key.clone(), ()).is_some();
                    if clash {
                        return Err(Error::new(format!(
                            "duplicate value violates unique constraint '{name}'"
                        )));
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
                idx.map.entry(new_key.clone()).or_default().push(*pos);
            }
        }
        for (pos, row) in updates {
            self.rows[pos] = row;
        }
        Ok(())
    }
}

impl Catalog {
    pub fn get_table(&self, name: &str) -> Result<&Table> {
        self.tables
            .get(&name.to_ascii_lowercase())
            .ok_or_else(|| Error::new(format!("no such table: {name}")))
    }

    pub fn get_table_mut(&mut self, name: &str) -> Result<&mut Table> {
        let key = name.to_ascii_lowercase();
        self.tables
            .get_mut(&key)
            .ok_or_else(|| Error::new(format!("no such table: {name}")))
    }

    /// Tagged text fields encode identifiers, so quoted SQL names
    /// containing tabs, newlines, backslashes or commas roundtrip without loss.
    pub fn to_storage_string(&self) -> String {
        let mut s = format!("{MAGIC}\n");
        for t in self.tables.values() {
            s.push_str(&format!("TABLE\t{}\n", encode_name(&t.name)));
            for c in &t.columns {
                s.push_str(&format!(
                    "COL\t{}\t{}\t{}\t{}\t{}\t{}\n",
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
            }
            for idx in t.indexes.values() {
                s.push_str(&format!(
                    "IDX\t{}\t{}",
                    encode_name(&idx.name),
                    u8::from(idx.unique)
                ));
                for col in &idx.columns {
                    s.push('\t');
                    s.push_str(&encode_name(col));
                }
                s.push('\n');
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
        s
    }

    /// Read the RUSQL storage format. Malformed files
    /// fail before a Catalog is returned; constraints are revalidated on load.
    pub fn from_storage_string(data: &str) -> Result<Catalog> {
        let mut lines = data.lines();
        match lines.next() {
            Some(MAGIC) => {}
            Some(_) => return Err(Error::new("invalid database file header")),
            None => return Err(Error::new("empty database file")),
        }
        let mut cat = Catalog::default();
        let mut current: Option<Table> = None;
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
                "TABLE" => {
                    if current.is_some() || parts.len() != 2 {
                        return Err(invalid());
                    }
                    let name = decode_name(parts[1])?;
                    if cat.tables.contains_key(&name.to_ascii_lowercase()) {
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
                    // Column records always contain all seven fields.
                    if parts.len() != 7 {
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
                    if primary_key && !not_null {
                        return Err(Error::new("PRIMARY KEY must be NOT NULL"));
                    }
                    t.columns.push(ColumnDef {
                        name,
                        data_type,
                        not_null,
                        primary_key,
                        unique,
                        default,
                    });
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
                other => return Err(Error::new(format!("unknown record type: {other}"))),
            }
        }
        if current.is_some() {
            return Err(Error::new("unexpected end of database file"));
        }
        Ok(cat)
    }

    /// Write to an exclusively-created temporary file in the target directory,
    /// sync it, then atomically rename it over the target. The target remains
    /// untouched if writing, syncing or renaming fails. No cross-process lock
    /// is provided; independent writers must be coordinated by the caller.
    pub fn save_to(&self, path: &Path) -> Result<()> {
        let name = path
            .file_name()
            .ok_or_else(|| Error::new("database path needs a file name"))?;
        let dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let data = self.to_storage_string();
        let (tmp, mut f) = loop {
            let seq = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let mut temp_name = std::ffi::OsString::from(".");
            temp_name.push(name);
            temp_name.push(format!(".{}.{}.tmp", std::process::id(), seq));
            let tmp = dir.join(temp_name);
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            match options.open(&tmp) {
                Ok(f) => break (tmp, f),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        };
        let result = (|| -> std::io::Result<()> {
            // Preserve existing permissions when replacing an existing file.
            if let Ok(meta) = fs::metadata(path) {
                f.set_permissions(meta.permissions())?;
            }
            f.write_all(data.as_bytes())?;
            f.sync_all()?;
            drop(f);
            fs::rename(&tmp, path)?;
            Ok(())
        })();
        if let Err(e) = result {
            let _ = fs::remove_file(&tmp);
            return Err(e.into());
        }
        // The rename has already committed: a directory sync error cannot be
        // rolled back. Best effort here matches the original durability policy.
        if let Ok(d) = fs::File::open(dir) {
            let _ = d.sync_all();
        }
        Ok(())
    }

    pub fn load_from(path: &Path) -> Result<Catalog> {
        Self::load_from_limited(path, 256 * 1024 * 1024)
    }

    pub fn load_from_limited(path: &Path, max_bytes: u64) -> Result<Catalog> {
        use std::io::Read;
        if !fs::metadata(path)?.is_file() {
            return Err(Error::new("database must be a regular file"));
        }
        let file = fs::File::open(path)?;
        if !file.metadata()?.is_file() {
            return Err(Error::new("database must be a regular file"));
        }
        let mut data = String::new();
        file.take(max_bytes.saturating_add(1))
            .read_to_string(&mut data)?;
        if data.len() as u64 > max_bytes {
            return Err(Error::new("storage input exceeds byte limit"));
        }
        Catalog::from_storage_string(&data)
    }
}
