//! Read-only import of SQLite 3 database files into a fresh disk database.
//!
//! The reader parses the public SQLite file format directly (no dependency):
//! rowid and WITHOUT ROWID B-trees, overflow chains and records for UTF-8
//! and UTF-16 databases. Schema statements from `sqlite_schema` are replayed
//! through the normal SQL parser and rows stream into `bulk_insert`, so the
//! import stays bounded and ends in one validated transaction.
use super::*;
use crate::ast::{Statement, TableConstraint};
use crate::value::DataType;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

const MAGIC: &[u8; 16] = b"SQLite format 3\0";

fn corrupt(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Corruption, format!("SQLite: {}", message.into()))
}

pub(crate) fn is_sqlite(header: &[u8]) -> bool {
    header.len() >= MAGIC.len() && &header[..MAGIC.len()] == MAGIC
}

fn sidecar(path: &Path, suffix: &str) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    std::path::PathBuf::from(name)
}

/// A parsed SQLite 3 database file. Reads one page at a time; RAM holds at most
/// the current page, the b-tree path and one record payload.
pub(crate) struct SqliteFile {
    file: RefCell<File>,
    page_size: usize,
    usable: usize,
    encoding: u32,
    user_version: i32,
    pages: u32,
    max_payload: usize,
}

fn be_u16(bytes: &[u8]) -> u16 {
    u16::from_be_bytes([bytes[0], bytes[1]])
}

fn be_u32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

impl SqliteFile {
    pub(crate) fn open(path: &Path, options: &Options) -> Result<Self> {
        let metadata = std::fs::symlink_metadata(path)
            .map_err(|e| corrupt(format!("cannot open source: {e}")))?;
        if !metadata.is_file() {
            return Err(corrupt("source must be a regular file"));
        }
        for suffix in ["-wal", "-journal"] {
            let pending = sidecar(path, suffix);
            if let Ok(meta) = std::fs::symlink_metadata(&pending) {
                if meta.is_file() && meta.len() > 0 {
                    return Err(corrupt(format!(
                        "source has a pending {suffix} sidecar; close SQLite cleanly or checkpoint it first"
                    )));
                }
            }
        }
        let mut file = File::open(path).map_err(|e| corrupt(format!("cannot open source: {e}")))?;
        let length = file.metadata().map_err(|e| corrupt(e.to_string()))?.len();
        let mut header = [0u8; 100];
        if length < 100 || file.read_exact(&mut header).is_err() {
            return Err(corrupt("truncated source header"));
        }
        if &header[..16] != MAGIC {
            return Err(corrupt("invalid SQLite header"));
        }
        let raw_page = be_u16(&header[16..18]);
        let page_size = if raw_page == 1 {
            65536
        } else {
            raw_page as usize
        };
        if !(512..=65536).contains(&page_size) || !page_size.is_power_of_two() {
            return Err(corrupt("invalid SQLite page size"));
        }
        let reserved = header[20] as usize;
        if reserved >= page_size || page_size - reserved < 480 {
            return Err(corrupt("invalid SQLite reserved page bytes"));
        }
        if header[21] != 64 || header[22] != 32 || header[23] != 32 {
            return Err(corrupt("unsupported SQLite format version"));
        }
        // Legacy (1) and rollback/WAL (2) read versions both store all live
        // pages in the main file once no hot journal or WAL sidecar remains.
        if !matches!(header[18], 1 | 2) || !matches!(header[19], 1 | 2) {
            return Err(corrupt("unsupported SQLite file format version"));
        }
        let encoding = be_u32(&header[56..60]);
        // A version-only database can have no schema format or encoding
        // yet. No textual record can be decoded until these are assigned.
        if !(matches!(encoding, 1..=3) || encoding == 0 && be_u32(&header[44..48]) == 0) {
            return Err(corrupt("unsupported SQLite text encoding"));
        }
        let usable = page_size - reserved;
        let pages = u32::try_from(length / page_size as u64)
            .map_err(|_| corrupt("SQLite file exceeds the supported page count"))?;
        if pages == 0 {
            return Err(corrupt("SQLite file has no complete page"));
        }
        Ok(Self {
            file: RefCell::new(file),
            page_size,
            usable,
            encoding,
            user_version: be_u32(&header[60..64]) as i32,
            pages,
            max_payload: options.pager_options.max_value_bytes,
        })
    }

    fn page(&self, number: u32) -> Result<Vec<u8>> {
        if number == 0 || number > self.pages {
            return Err(corrupt(format!("page {number} is out of range")));
        }
        let offset = (number as u64 - 1)
            .checked_mul(self.page_size as u64)
            .ok_or_else(|| corrupt("page offset overflow"))?;
        let mut page = vec![0; self.page_size];
        let mut file = self.file.borrow_mut();
        file.seek(SeekFrom::Start(offset))
            .and_then(|_| file.read_exact(&mut page))
            .map_err(|_| corrupt(format!("page {number} is truncated")))?;
        Ok(page)
    }

    fn tree_header(&self, page: &[u8], number: u32, tree: Tree) -> Result<TreeHeader> {
        let base = if number == 1 { 100 } else { 0 };
        if base + 8 > self.usable || page.len() != self.page_size {
            return Err(corrupt("invalid page layout"));
        }
        let kind = page[base];
        let cells = be_u16(&page[base + 3..base + 5]) as usize;
        let interior = match (tree, kind) {
            (Tree::Rowid, 0x05) | (Tree::WithoutRowid, 0x02) => true,
            (Tree::Rowid, 0x0d) | (Tree::WithoutRowid, 0x0a) => false,
            _ => {
                return Err(corrupt(format!(
                    "page {number} has the wrong b-tree kind for {tree:?}"
                )))
            }
        };
        let header_len = if interior { 12 } else { 8 };
        if base + header_len > self.usable {
            return Err(corrupt("b-tree header exceeds page"));
        }
        let ptr_start = base + header_len;
        let ptr_end = ptr_start
            .checked_add(
                cells
                    .checked_mul(2)
                    .ok_or_else(|| corrupt("cell count overflow"))?,
            )
            .ok_or_else(|| corrupt("cell count overflow"))?;
        if ptr_end > self.usable {
            return Err(corrupt("cell pointer array exceeds page"));
        }
        let mut offsets = Vec::with_capacity(cells);
        for i in 0..cells {
            let at = ptr_start + i * 2;
            let offset = be_u16(&page[at..at + 2]) as usize;
            if offset < ptr_end || offset >= self.usable {
                return Err(corrupt("cell pointer is outside the page"));
            }
            offsets.push(offset);
        }
        let rightmost = if interior {
            let child = be_u32(&page[base + 8..base + 12]);
            if child == 0 {
                return Err(corrupt("interior page has no rightmost child"));
            }
            Some(child)
        } else {
            None
        };
        Ok(TreeHeader { offsets, rightmost })
    }

    fn varint(bytes: &[u8], at: usize, end: usize) -> Result<(u64, usize)> {
        let mut value = 0u64;
        for i in 0..9 {
            if at + i >= end {
                return Err(corrupt("truncated varint"));
            }
            let byte = bytes[at + i];
            if i == 8 {
                return Ok(((value << 8) | byte as u64, at + 9));
            }
            value = (value << 7) | (byte & 0x7f) as u64;
            if byte & 0x80 == 0 {
                return Ok((value, at + i + 1));
            }
        }
        Err(corrupt("invalid varint"))
    }

    /// Index leaf and interior cells both carry complete records. The caller
    /// skips the interior left-child pointer. Only rowid leaves have an extra
    /// varint and the larger table-leaf limit on local payload bytes.
    fn record_cell(&self, page: &[u8], offset: usize, tree: Tree) -> Result<Record> {
        let (total, mut at) = Self::varint(page, offset, self.usable)?;
        let rowid = if tree == Tree::Rowid {
            let (id, next) = Self::varint(page, at, self.usable)?;
            at = next;
            Some(id as i64)
        } else {
            None
        };
        let total = usize::try_from(total).map_err(|_| corrupt("record size overflow"))?;
        if total > self.max_payload {
            return Err(corrupt(
                "record payload exceeds the configured maximum value size",
            ));
        }
        let usable = self.usable;
        let maximum = match tree {
            Tree::Rowid => usable - 35,
            Tree::WithoutRowid => ((usable - 12) * 64 / 255) - 23,
        };
        let local = if total <= maximum {
            total
        } else {
            let minimum = ((usable - 12) * 32 / 255) - 23;
            let candidate = minimum + (total - minimum) % (usable - 4);
            if candidate <= maximum {
                candidate
            } else {
                minimum
            }
        };
        let overflow = total > local;
        let needed = local + if overflow { 4 } else { 0 };
        if at + needed > usable {
            return Err(corrupt("cell payload exceeds page"));
        }
        let mut payload = Vec::with_capacity(total);
        payload.extend_from_slice(&page[at..at + local]);
        if overflow {
            let mut next_page = be_u32(&page[at + local..at + local + 4]);
            let chunk = usable - 4;
            let mut remaining = total - local;
            let mut guard = 0usize;
            while remaining > 0 {
                if next_page == 0 {
                    return Err(corrupt("truncated overflow chain"));
                }
                guard += 1;
                if guard > self.pages as usize {
                    return Err(corrupt("overflow chain cycle"));
                }
                let overflow_page = self.page(next_page)?;
                let take = remaining.min(chunk);
                payload.extend_from_slice(&overflow_page[4..4 + take]);
                remaining -= take;
                next_page = be_u32(&overflow_page[0..4]);
            }
            if next_page != 0 {
                return Err(corrupt("overflow chain continues past record payload"));
            }
        }
        Ok((rowid, payload))
    }

    #[allow(clippy::manual_is_multiple_of, clippy::chunks_exact_to_as_chunks)]
    fn decode_text(&self, bytes: &[u8]) -> Result<String> {
        match self.encoding {
            1 => String::from_utf8(bytes.to_vec()).map_err(|_| corrupt("invalid UTF-8 text")),
            2 | 3 => {
                if bytes.len() % 2 != 0 {
                    return Err(corrupt("odd UTF-16 text length"));
                }
                let little = self.encoding == 2;
                let units = bytes.chunks_exact(2).map(|pair| {
                    if little {
                        u16::from_le_bytes([pair[0], pair[1]])
                    } else {
                        u16::from_be_bytes([pair[0], pair[1]])
                    }
                });
                let mut text = String::new();
                for unit in char::decode_utf16(units) {
                    text.push(unit.map_err(|_| corrupt("invalid UTF-16 text"))?);
                }
                Ok(text)
            }
            _ => Err(corrupt("unsupported SQLite text encoding")),
        }
    }

    fn decode_record(&self, payload: &[u8], max_fields: usize) -> Result<Vec<Value>> {
        let (header_size, mut at) = Self::varint(payload, 0, payload.len())?;
        let header_size =
            usize::try_from(header_size).map_err(|_| corrupt("record header overflow"))?;
        if header_size < at || header_size > payload.len() {
            return Err(corrupt("invalid record header size"));
        }
        let mut serials = Vec::new();
        while at < header_size {
            let (serial, next) = Self::varint(payload, at, header_size)?;
            at = next;
            serials.push(serial);
            if serials.len() > max_fields {
                return Err(corrupt("too many record fields"));
            }
        }
        let mut body = header_size;
        let mut values = Vec::with_capacity(serials.len());
        for serial in serials {
            let value = match serial {
                0 => Value::Null,
                1..=6 => {
                    let width = match serial {
                        1 => 1,
                        2 => 2,
                        3 => 3,
                        4 => 4,
                        5 => 6,
                        _ => 8,
                    };
                    let bytes = payload
                        .get(body..body + width)
                        .ok_or_else(|| corrupt("truncated record integer"))?;
                    body += width;
                    let mut value = if bytes[0] & 0x80 != 0 { -1i64 } else { 0 };
                    for &byte in bytes {
                        value = (value << 8) | byte as i64;
                    }
                    Value::Integer(value)
                }
                7 => {
                    let bytes = payload
                        .get(body..body + 8)
                        .ok_or_else(|| corrupt("truncated record real"))?;
                    body += 8;
                    let mut raw = [0u8; 8];
                    raw.copy_from_slice(bytes);
                    Value::Real(f64::from_be_bytes(raw))
                }
                8 => Value::Integer(0),
                9 => Value::Integer(1),
                10 | 11 => return Err(corrupt("reserved record serial type")),
                n if n >= 12 && n % 2 == 0 => {
                    let len = usize::try_from((n - 12) / 2)
                        .map_err(|_| corrupt("record blob length overflow"))?;
                    let bytes = payload
                        .get(body..body + len)
                        .ok_or_else(|| corrupt("truncated record blob"))?;
                    body += len;
                    Value::Blob(bytes.to_vec())
                }
                n => {
                    let len = usize::try_from((n - 13) / 2)
                        .map_err(|_| corrupt("record text length overflow"))?;
                    let bytes = payload
                        .get(body..body + len)
                        .ok_or_else(|| corrupt("truncated record text"))?;
                    body += len;
                    Value::Text(self.decode_text(bytes)?)
                }
            };
            values.push(value);
        }
        if body != payload.len() {
            return Err(corrupt("record payload length mismatch"));
        }
        Ok(values)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tree {
    Rowid,
    WithoutRowid,
}

type Record = (Option<i64>, Vec<u8>);

struct TreeHeader {
    offsets: Vec<usize>,
    rightmost: Option<u32>,
}

struct Frame {
    page: Vec<u8>,
    header: TreeHeader,
    next: usize,
}

/// Each interior page visits child 0, key 0, child 1, key 1, ... and the
/// rightmost child. Only index keys represent rows. Rowid separators do not.
struct Cursor<'a> {
    file: &'a SqliteFile,
    tree: Tree,
    stack: Vec<Frame>,
    remaining_pages: u32,
}

impl<'a> Cursor<'a> {
    fn new(file: &'a SqliteFile, root: u32, tree: Tree) -> Result<Self> {
        let mut cursor = Self {
            file,
            tree,
            stack: Vec::new(),
            remaining_pages: file.pages,
        };
        cursor.push(root)?;
        Ok(cursor)
    }
    fn push(&mut self, number: u32) -> Result<()> {
        if self.stack.len() >= 64 {
            return Err(corrupt("b-tree depth exceeds 64"));
        }
        self.remaining_pages = self
            .remaining_pages
            .checked_sub(1)
            .ok_or_else(|| corrupt("b-tree visits more pages than the file contains"))?;
        let page = self.file.page(number)?;
        let header = self.file.tree_header(&page, number, self.tree)?;
        self.stack.push(Frame {
            page,
            header,
            next: 0,
        });
        Ok(())
    }
    fn next_row(&mut self) -> Result<Option<Record>> {
        while let Some(frame) = self.stack.last_mut() {
            let step = frame.next;
            frame.next += 1;
            let cells = &frame.header.offsets;
            let offset = if let Some(rightmost) = frame.header.rightmost {
                if step > 2 * cells.len() {
                    self.stack.pop();
                    continue;
                }
                if step == 2 * cells.len() {
                    self.push(rightmost)?;
                    continue;
                }
                let offset = cells[step / 2];
                if step & 1 == 0 {
                    let child = frame.page[..self.file.usable]
                        .get(offset..offset + 4)
                        .ok_or_else(|| corrupt("interior cell outside page"))?;
                    let child = be_u32(child);
                    self.push(child)?;
                    continue;
                }
                if self.tree == Tree::Rowid {
                    continue;
                }
                offset + 4
            } else if let Some(&offset) = cells.get(step) {
                offset
            } else {
                self.stack.pop();
                continue;
            };
            return self
                .file
                .record_cell(&frame.page, offset, self.tree)
                .map(Some);
        }
        Ok(None)
    }
}

struct SchemaEntry {
    kind: String,
    name: String,
    root: u32,
    sql: Option<String>,
}

struct TableImport {
    entry: SchemaEntry,
    tree: Tree,
    // Map each record field to its column in the declared schema.
    order: Vec<usize>,
    key_len: usize,
    rowid_alias: Option<usize>,
    autoincrement: bool,
}

fn parse_schema_sql(entry: &SchemaEntry) -> Result<(Statement, bool)> {
    let (statement, without_rowid) = crate::parser::parse_sqlite_definition(
        entry.sql.as_deref().unwrap_or_default(),
    )
    .map_err(|e| {
        Error::new(
            ErrorKind::Sql,
            format!(
                "SQLite {} '{}' uses unsupported SQL: {}",
                entry.kind, entry.name, e.message
            ),
        )
    })?;
    let (kind, name) = match &statement {
        Statement::CreateTable {
            name,
            temporary: false,
            ..
        }
        | Statement::CreateConstrainedTable {
            name,
            temporary: false,
            ..
        } => ("table", name),
        Statement::CreateView { name, .. } => ("view", name),
        Statement::CreateTrigger { name, .. } => ("trigger", name),
        Statement::CreateIndex { name, .. } => ("index", name),
        _ => return Err(corrupt("unexpected statement in SQLite schema")),
    };
    if kind != entry.kind || !name.eq_ignore_ascii_case(&entry.name) {
        return Err(corrupt(format!(
            "SQLite {} '{}' has a mismatched definition",
            entry.kind, entry.name
        )));
    }
    Ok((statement, without_rowid))
}

fn primary_key_columns(
    columns: &[crate::ast::ColumnDef],
    constraints: &[TableConstraint],
) -> Vec<usize> {
    let mut keys: Vec<usize> = columns
        .iter()
        .enumerate()
        .filter(|(_, column)| column.primary_key)
        .map(|(index, _)| index)
        .collect();
    for constraint in constraints {
        if let TableConstraint::PrimaryKey { columns: names } = inner(constraint) {
            for name in names {
                if let Some(index) = columns
                    .iter()
                    .position(|c| c.name.eq_ignore_ascii_case(name))
                {
                    if !keys.contains(&index) {
                        keys.push(index);
                    }
                }
            }
        }
    }
    keys
}

/// WITHOUT ROWID uses primary-key order followed by all remaining columns
/// in declaration order. An INTEGER key is an actual field in this layout.
fn table_layout(entry: SchemaEntry) -> Result<(TableImport, Statement)> {
    let (mut statement, without_rowid) = parse_schema_sql(&entry)?;
    let (columns, constraints) = match &mut statement {
        Statement::CreateTable { columns, .. } => (columns, &[][..]),
        Statement::CreateConstrainedTable {
            columns,
            constraints,
            ..
        } => (columns, constraints.as_slice()),
        _ => return Err(corrupt("schema entry is not a CREATE TABLE statement")),
    };
    let keys = primary_key_columns(columns, constraints);
    let autoincrement = columns.iter().any(|column| column.autoincrement);
    let mut layout = TableImport {
        entry,
        tree: Tree::Rowid,
        order: (0..columns.len()).collect(),
        key_len: 0,
        rowid_alias: None,
        autoincrement,
    };
    if without_rowid {
        if keys.is_empty() || autoincrement {
            return Err(corrupt(
                "WITHOUT ROWID requires a primary key without AUTOINCREMENT",
            ));
        }
        for &i in &keys {
            columns[i].not_null = true;
        }
        layout.tree = Tree::WithoutRowid;
        layout.key_len = keys.len();
        layout.order.retain(|i| !keys.contains(i));
        layout.order.splice(..0, keys);
    } else if keys.len() == 1 && columns[keys[0]].data_type == DataType::Integer {
        layout.rowid_alias = Some(keys[0]);
    }
    Ok((layout, statement))
}

pub(crate) fn import(path: &Path, db: &mut Database, options: &Options) -> Result<u64> {
    let reader = SqliteFile::open(path, options)?;
    let schema_limit = options.max_wal_payload_bytes;

    let mut entries = Vec::new();
    let mut sequence_root = None;
    let mut schema_bytes = 0usize;
    {
        let mut cursor = Cursor::new(&reader, 1, Tree::Rowid)?;
        while let Some((_, payload)) = cursor.next_row()? {
            let values = reader.decode_record(&payload, 5)?;
            if values.len() != 5 {
                return Err(corrupt("unexpected sqlite_schema row width"));
            }
            let text = |index: usize| -> Result<String> {
                match &values[index] {
                    Value::Text(text) => Ok(text.clone()),
                    _ => Err(corrupt("sqlite_schema text column has a non-text value")),
                }
            };
            let kind = text(0)?;
            let name = text(1)?;
            let root = match &values[3] {
                Value::Integer(root) if *root >= 0 => {
                    u32::try_from(*root).map_err(|_| corrupt("sqlite_schema root page overflow"))?
                }
                _ => return Err(corrupt("sqlite_schema rootpage is not an integer")),
            };
            let sql = match &values[4] {
                Value::Text(sql) => Some(sql.clone()),
                Value::Null => None,
                _ => return Err(corrupt("sqlite_schema sql column has an invalid value")),
            };
            if name.eq_ignore_ascii_case("sqlite_sequence") && kind == "table" {
                sequence_root = Some(root);
                continue;
            }
            if name.starts_with("sqlite_") {
                continue;
            }
            match kind.as_str() {
                "table" => {
                    let sql = sql.ok_or_else(|| corrupt("table has no CREATE statement"))?;
                    if root == 0
                        || sql
                            .trim_start()
                            .to_ascii_lowercase()
                            .starts_with("create virtual table")
                    {
                        return Err(Error::new(
                            ErrorKind::Sql,
                            format!("SQLite virtual table '{name}' is not supported"),
                        ));
                    }
                    schema_bytes = schema_bytes
                        .checked_add(sql.len())
                        .filter(|total| *total <= schema_limit)
                        .ok_or_else(|| corrupt("SQLite schema exceeds the metadata bound"))?;
                    entries.push(SchemaEntry {
                        kind,
                        name,
                        root,
                        sql: Some(sql),
                    });
                }
                "index" => {
                    let Some(sql) = sql else {
                        continue; // sqlite_autoindex_*: rebuilt by constraints
                    };
                    schema_bytes = schema_bytes
                        .checked_add(sql.len())
                        .filter(|total| *total <= schema_limit)
                        .ok_or_else(|| corrupt("SQLite schema exceeds the metadata bound"))?;
                    entries.push(SchemaEntry {
                        kind,
                        name,
                        root,
                        sql: Some(sql),
                    });
                }
                "view" | "trigger" => {
                    let sql = sql.ok_or_else(|| corrupt("schema object has no definition"))?;
                    schema_bytes = schema_bytes
                        .checked_add(sql.len())
                        .filter(|total| *total <= schema_limit)
                        .ok_or_else(|| corrupt("SQLite schema exceeds the metadata bound"))?;
                    entries.push(SchemaEntry {
                        kind,
                        name,
                        root,
                        sql: Some(sql),
                    });
                }
                other => {
                    return Err(corrupt(format!("unknown sqlite_schema kind '{other}'")));
                }
            }
        }
    }

    // sqlite_sequence keeps AUTOINCREMENT counters, which SQLite preserves
    // even after the largest rows are deleted.
    let mut sequences = BTreeMap::new();
    if let Some(root) = sequence_root {
        let mut cursor = Cursor::new(&reader, root, Tree::Rowid)?;
        while let Some((_, payload)) = cursor.next_row()? {
            let values = reader.decode_record(&payload, 2)?;
            if values.len() == 2 {
                if let (Value::Text(name), Value::Integer(seq)) = (&values[0], &values[1]) {
                    sequences.insert(name.to_ascii_lowercase(), *seq);
                }
            }
        }
    }

    let (mut pending, entries): (Vec<_>, Vec<_>) =
        entries.into_iter().partition(|entry| entry.kind == "table");
    let mut tables: Vec<TableImport> = Vec::with_capacity(pending.len());
    let mut last_error = None;
    while !pending.is_empty() {
        let mut next = Vec::new();
        let mut progress = false;
        for entry in pending {
            let (layout, statement) = table_layout(entry)?;
            match db.execute(&statement) {
                Ok(_) => {
                    progress = true;
                    tables.push(layout);
                }
                Err(error) if error.message.contains("no such table") => {
                    last_error = Some(error);
                    next.push(layout.entry);
                }
                Err(error) => return Err(error),
            }
        }
        if !progress {
            return Err(last_error.unwrap_or_else(|| corrupt("cannot order SQLite tables")));
        }
        pending = next;
    }

    for table in &tables {
        let name = &table.entry.name;
        let columns = db
            .tx
            .as_ref()
            .ok_or_else(|| corrupt("missing migration transaction"))?
            .state
            .catalog
            .get_table(name)?
            .columns
            .clone();
        let mut cursor = Cursor::new(&reader, table.entry.root, table.tree)?;
        let file = &reader;
        let alias = table.rowid_alias;
        let row_columns = columns;
        let max_id = std::rc::Rc::new(std::cell::Cell::new(i64::MIN));
        let seen_max = max_id.clone();
        let mut failed = false;
        let rows = std::iter::from_fn(move || {
            if failed {
                return None;
            }
            match cursor.next_row() {
                Ok(Some((rowid, payload))) => {
                    let result = (|| -> crate::Result<Row> {
                        let values = file
                            .decode_record(&payload, row_columns.len())
                            .map_err(sql_error)?;
                        if values.len() < table.key_len {
                            return Err(sql_error(format!(
                                "SQLite table '{name}' has an invalid record width"
                            )));
                        }
                        let mut row = vec![Value::Null; row_columns.len()];
                        // Columns added with ALTER TABLE may be absent from
                        // older records. Only the missing tail uses defaults.
                        for &index in &table.order[values.len()..] {
                            row[index] = row_columns[index].default.clone().unwrap_or(Value::Null);
                        }
                        for (&index, value) in table.order.iter().zip(values) {
                            row[index] = value;
                        }
                        if let (Some(alias), Some(rowid)) = (alias, rowid) {
                            if row[alias].is_null() {
                                row[alias] = Value::Integer(rowid);
                            }
                        }
                        if let Some(Value::Integer(id)) = row.get(alias.unwrap_or(usize::MAX)) {
                            if *id > seen_max.get() {
                                seen_max.set(*id);
                            }
                        }
                        Ok(row)
                    })();
                    if result.is_err() {
                        failed = true;
                    }
                    Some(result)
                }
                Ok(None) => None,
                Err(error) => {
                    failed = true;
                    Some(Err(sql_error(error)))
                }
            }
        });
        db.bulk_insert(name, &[], rows)?;
        if table.autoincrement {
            if let Some(tx) = db.tx.as_mut() {
                let base = sequences
                    .get(&name.to_ascii_lowercase())
                    .copied()
                    .unwrap_or(0)
                    .max(max_id.get().max(0));
                tx.state.metadata.insert(
                    format!("autoinc:{}", name.to_ascii_lowercase()),
                    base.to_le_bytes().to_vec(),
                );
            }
        }
    }

    // Indexes and views can run in schema order; triggers are created last so
    // imported rows do not fire them.
    for entry in entries
        .iter()
        .filter(|entry| entry.kind == "index" || entry.kind == "view")
    {
        replay(entry, db)?;
    }
    for entry in entries.iter().filter(|entry| entry.kind == "trigger") {
        replay(entry, db)?;
    }
    let tx = db
        .tx
        .as_mut()
        .ok_or_else(|| corrupt("missing migration transaction"))?;
    tx.state.catalog.user_version = reader.user_version;
    super::super::write_batch::sync_user_version(&tx.state.catalog, &mut tx.state.metadata);
    Ok(u64::from(
        !tables.is_empty() || !entries.is_empty() || reader.user_version != 0,
    ))
}

fn replay(entry: &SchemaEntry, db: &mut Database) -> Result<()> {
    let (mut statement, _) = parse_schema_sql(entry)?;
    // SQLite names a qualified projection t.name just name in a view.
    if let Statement::CreateView { columns, query, .. } = &mut statement {
        if columns.is_empty() {
            unqualify_view_columns(query);
        }
    }
    db.execute(&statement)?;
    Ok(())
}

fn unqualify_view_columns(statement: &mut Statement) {
    use crate::ast::SelectItem;
    match statement {
        Statement::Derived(inner) => unqualify_view_columns(inner),
        Statement::With { body, .. } | Statement::WithRecursive { body, .. } => {
            unqualify_view_columns(body)
        }
        Statement::Select(select) => {
            for projection in &mut select.projections {
                if let SelectItem::Expr {
                    expr:
                        Expr::Column {
                            table: Some(_),
                            name,
                        },
                    alias,
                } = projection
                {
                    if alias.is_none() {
                        *alias = Some(name.clone());
                    }
                }
            }
        }
        Statement::CompoundSelect(compound) => {
            for operand in &mut compound.operands {
                for projection in &mut operand.projections {
                    if let SelectItem::Expr {
                        expr:
                            Expr::Column {
                                table: Some(_),
                                name,
                            },
                        alias,
                    } = projection
                    {
                        if alias.is_none() {
                            *alias = Some(name.clone());
                        }
                    }
                }
            }
        }
        _ => {}
    }
}
