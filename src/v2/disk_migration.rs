//! Streaming format migration and exact portable snapshots.
use super::*;
use std::{
    collections::HashSet,
    fs::{File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

const PORTABLE: &[u8; 8] = b"RUSQLX1\0";
const MAX_LINE: usize = 64 * 1024 * 1024;
fn corrupt(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Corruption, message)
}
fn ioerr(error: io::Error) -> Error {
    Error::new(ErrorKind::NotCommitted, error.to_string())
}
fn side(path: &Path, suffix: &str) -> PathBuf {
    crate::storage::wal::sidecar(path, suffix)
}
fn directory_sync(path: &Path) -> Result<()> {
    crate::storage::wal::sync_directory(
        path.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new(".")),
    )
    .map_err(ioerr)
}

#[derive(Clone, Copy)]
struct Crc(u32, fn(u32, &[u8]) -> u32);
impl Crc {
    fn new() -> Self {
        Self(0, crate::storage::wal::extend_checksum)
    }
    fn ieee() -> Self {
        Self(0, crate::storage::extend_ieee)
    }
    fn add(&mut self, bytes: &[u8]) {
        self.0 = (self.1)(self.0, bytes);
    }
    fn finish(self) -> u32 {
        self.0
    }
}
fn regular(path: &Path) -> Result<()> {
    let m = std::fs::symlink_metadata(path).map_err(ioerr)?;
    if !m.is_file() {
        return Err(corrupt("migration source must be a regular file"));
    }
    crate::storage::wal::cleanup_stale_creates(path);
    crate::storage::wal::reject_file_alias(&File::open(path).map_err(ioerr)?)?;
    Ok(())
}
struct SourceLock(File);
impl Drop for SourceLock {
    fn drop(&mut self) {
        // Unlock explicitly so an inherited descriptor in a concurrently spawned
        // process does not keep the source locked after migration returns.
        let _ = self.0.unlock();
    }
}
fn lock_source(path: &Path) -> Result<SourceLock> {
    regular(path)?;
    let p = side(path, ".lock");
    if std::fs::symlink_metadata(&p).is_ok_and(|m| !m.is_file()) {
        return Err(corrupt("source lock is not a regular file"));
    }
    let mut o = OpenOptions::new();
    o.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    let f = o.open(p).map_err(ioerr)?;
    crate::storage::wal::reject_file_alias(&f)?;
    f.try_lock()
        .map_err(|e| Error::new(ErrorKind::Busy, e.to_string()))?;
    Ok(SourceLock(f))
}
fn create_private(path: &Path) -> Result<File> {
    let mut o = OpenOptions::new();
    o.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path).map_err(ioerr)
}
fn fresh(path: &Path) -> Result<()> {
    for suffix in [
        "",
        ".lock",
        ".checkpoint",
        ".pages",
        ".pages.root",
        ".pages.lock",
        ".gate.lock",
        ".migration-incomplete",
    ] {
        if std::fs::symlink_metadata(side(path, suffix)).is_ok() {
            return Err(Error::new(
                ErrorKind::NotCommitted,
                "migration destination must be fresh",
            ));
        }
    }
    Ok(())
}
fn normalize_leaf(path: &Path) -> Result<PathBuf> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent = parent.canonicalize().map_err(ioerr)?;
    let name = path.file_name().ok_or_else(|| {
        Error::new(
            ErrorKind::NotCommitted,
            "migration path requires a file name",
        )
    })?;
    Ok(parent.join(name))
}
fn reject_overlap(source: &Path, destination: &Path) -> Result<()> {
    const SOURCE: [&str; 12] = [
        "",
        ".lock",
        ".gate.lock",
        ".checkpoint",
        ".journal",
        ".wal",
        ".pages",
        ".pages.root",
        ".pages.lock",
        ".migration-incomplete",
        "-wal",
        "-journal",
    ];
    const DESTINATION: [&str; 8] = [
        "",
        ".lock",
        ".gate.lock",
        ".checkpoint",
        ".pages",
        ".pages.root",
        ".pages.lock",
        ".migration-incomplete",
    ];
    for destination_suffix in DESTINATION {
        for source_suffix in SOURCE {
            if side(destination, destination_suffix) == side(source, source_suffix) {
                return Err(Error::new(
                    ErrorKind::NotCommitted,
                    "migration destination overlaps the source or its sidecars",
                ));
            }
        }
    }
    Ok(())
}

struct Input<R> {
    reader: R,
    left: u64,
    crc: Crc,
    max: usize,
}
impl<R: Read> Input<R> {
    fn new(reader: R, len: u64, max: usize) -> Self {
        Self {
            reader,
            left: len,
            crc: Crc::new(),
            max,
        }
    }
    fn bytes(&mut self, n: usize) -> Result<Vec<u8>> {
        if n > self.max || n as u64 > self.left {
            return Err(corrupt(
                "logical value length exceeds record or configured bound",
            ));
        }
        let mut b = vec![0; n];
        self.exact(&mut b)?;
        Ok(b)
    }
    fn exact(&mut self, b: &mut [u8]) -> Result<()> {
        if b.len() as u64 > self.left {
            return Err(corrupt("truncated logical record"));
        }
        self.reader
            .read_exact(b)
            .map_err(|_| corrupt("truncated migration input"))?;
        self.left -= b.len() as u64;
        self.crc.add(b);
        Ok(())
    }
    fn byte(&mut self) -> Result<u8> {
        let mut b = [0];
        self.exact(&mut b)?;
        Ok(b[0])
    }
    fn number(&mut self) -> Result<u64> {
        let mut b = [0; 8];
        self.exact(&mut b)?;
        Ok(u64::from_le_bytes(b))
    }
    fn count(&mut self) -> Result<u64> {
        let n = self.number()?;
        if n > self.left {
            return Err(corrupt("logical count exceeds record"));
        }
        Ok(n)
    }
    fn blob(&mut self) -> Result<Vec<u8>> {
        let n = usize::try_from(self.number()?).map_err(|_| corrupt("logical length overflow"))?;
        self.bytes(n)
    }
    fn text(&mut self) -> Result<String> {
        String::from_utf8(self.blob()?).map_err(|_| corrupt("invalid UTF-8"))
    }
    fn value(&mut self) -> Result<Value> {
        match self.byte()? {
            0 => Ok(Value::Null),
            1 => Ok(Value::Integer(self.number()? as i64)),
            2 => Ok(Value::Real(f64::from_bits(self.number()?))),
            3 => Ok(Value::Text(self.text()?)),
            4 => Ok(Value::Blob(self.blob()?)),
            5 => match self.byte()? {
                0 => Ok(Value::Boolean(false)),
                1 => Ok(Value::Boolean(true)),
                _ => Err(corrupt("invalid boolean")),
            },
            _ => Err(corrupt("unknown value type")),
        }
    }
    fn skip(&mut self) -> Result<()> {
        let mut b = [0; 8192];
        while self.left > 0 {
            let n = self.left.min(b.len() as u64) as usize;
            self.exact(&mut b[..n])?
        }
        Ok(())
    }
}

fn read_line(input: &mut impl BufRead, max: usize) -> Result<Option<String>> {
    let mut bytes = Vec::new();
    loop {
        let b = input.fill_buf().map_err(ioerr)?;
        if b.is_empty() {
            if bytes.is_empty() {
                return Ok(None);
            }
            break;
        }
        let n = b
            .iter()
            .position(|&c| c == b'\n')
            .map_or(b.len(), |i| i + 1);
        if n > max.saturating_sub(bytes.len()) {
            return Err(corrupt("migration line exceeds bound"));
        }
        bytes.extend_from_slice(&b[..n]);
        let done = b[n - 1] == b'\n';
        input.consume(n);
        if done {
            break;
        }
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| corrupt("invalid UTF-8"))
}
fn line(input: &mut impl BufRead) -> Result<String> {
    read_line(input, MAX_LINE)?.ok_or_else(|| corrupt("truncated migration envelope"))
}
fn parse_u64(s: &str) -> Result<u64> {
    s.parse().map_err(|_| corrupt("invalid format number"))
}

struct Legacy {
    path: PathBuf,
    start: u64,
    len: u64,
    generation: u64,
}
fn legacy(path: &Path) -> Result<Legacy> {
    regular(path)?;
    let mut input = BufReader::new(File::open(path).map_err(ioerr)?);
    if line(&mut input)? != "RUSQL\n" {
        return Err(corrupt("invalid legacy header"));
    }
    let Some(second) = read_line(&mut input, MAX_LINE)? else {
        return Ok(Legacy {
            path: path.into(),
            start: 6,
            len: 0,
            generation: 0,
        });
    };
    if !second.starts_with("STORAGE\t") {
        return Ok(Legacy {
            path: path.into(),
            start: 6,
            len: std::fs::metadata(path).map_err(ioerr)?.len() - 6,
            generation: 0,
        });
    }
    let f: Vec<_> = second.trim_end_matches('\n').split('\t').collect();
    if f.len() != 6 || f[1] != "1" {
        return Err(corrupt("invalid legacy envelope"));
    }
    let generation = parse_u64(f[2])?;
    let len = parse_u64(f[3])?;
    let page = parse_u64(f[4])?;
    let count = parse_u64(f[5])?;
    if generation == 0 || page != crate::pager::PAGE_SIZE as u64 || count != len.div_ceil(page) {
        return Err(corrupt("inconsistent legacy envelope"));
    }
    let directory_start = input.stream_position().map_err(ioerr)?;
    let mut total = Crc::ieee();
    total.add(b"RUSQL\n");
    total.add(second.as_bytes());
    for expected in 0..count {
        let l = line(&mut input)?;
        total.add(l.as_bytes());
        let f: Vec<_> = l.trim_end_matches('\n').split('\t').collect();
        if f.len() != 4 || f[0] != "PAGE" || parse_u64(f[1])? != expected {
            return Err(corrupt("invalid legacy page directory"));
        }
    }
    let data = line(&mut input)?;
    if data != "DATA\n" {
        return Err(corrupt("missing legacy payload marker"));
    }
    total.add(data.as_bytes());
    let start = input.stream_position().map_err(ioerr)?;
    let mut directory = BufReader::new(File::open(path).map_err(ioerr)?);
    directory
        .seek(SeekFrom::Start(directory_start))
        .map_err(ioerr)?;
    let mut buffer = vec![0; page as usize];
    let mut remaining = len;
    for expected in 0..count {
        let l = line(&mut directory)?;
        let f: Vec<_> = l.trim_end_matches('\n').split('\t').collect();
        let n = remaining.min(page) as usize;
        if parse_u64(f[1])? != expected || parse_u64(f[2])? != n as u64 {
            return Err(corrupt("invalid legacy page size"));
        }
        input
            .read_exact(&mut buffer[..n])
            .map_err(|_| corrupt("truncated legacy payload"))?;
        let mut crc = Crc::ieee();
        crc.add(&buffer[..n]);
        if u32::from_str_radix(f[3], 16).ok() != Some(crc.finish()) {
            return Err(corrupt("legacy page checksum mismatch"));
        }
        total.add(&buffer[..n]);
        remaining -= n as u64;
    }
    let footer = line(&mut input)?;
    let f: Vec<_> = footer.trim_end_matches('\n').split('\t').collect();
    if f.len() != 4
        || f[0] != "COMPLETE"
        || parse_u64(f[1])? != generation
        || parse_u64(f[2])? != len
        || u32::from_str_radix(f[3], 16).ok() != Some(total.finish())
        || read_line(&mut input, 1)?.is_some()
    {
        return Err(corrupt("legacy completion checksum mismatch"));
    }
    Ok(Legacy {
        path: path.into(),
        start,
        len,
        generation,
    })
}
fn same_files(a: &Path, b: &Path) -> Result<bool> {
    let mut a = File::open(a).map_err(ioerr)?;
    let mut b = File::open(b).map_err(ioerr)?;
    if a.metadata().map_err(ioerr)?.len() != b.metadata().map_err(ioerr)?.len() {
        return Ok(false);
    }
    let mut x = [0; 8192];
    let mut y = [0; 8192];
    loop {
        let n = a.read(&mut x).map_err(ioerr)?;
        if n == 0 {
            return Ok(true);
        }
        b.read_exact(&mut y[..n]).map_err(ioerr)?;
        if x[..n] != y[..n] {
            return Ok(false);
        }
    }
}
fn legacy_source(path: &Path) -> Result<Legacy> {
    let journal = side(path, ".journal");
    if !journal.try_exists().map_err(ioerr)? {
        return legacy(path);
    }
    let committed = legacy(&journal)?;
    if committed.generation == 0 {
        return Err(corrupt("legacy journal has no integrity envelope"));
    }
    match legacy(path) {
        Ok(current) if current.generation > committed.generation => Ok(current),
        Ok(current) if current.generation == committed.generation => {
            if same_files(path, &journal)? {
                Ok(current)
            } else {
                Err(corrupt("conflicting legacy journal generation"))
            }
        }
        Ok(current) => {
            if current.generation.checked_add(1) != Some(committed.generation) {
                return Err(corrupt("noncontiguous legacy journal"));
            }
            Ok(committed)
        }
        Err(_) => Ok(committed),
    }
}

fn install_schema(tx: &mut Transaction, mut state: State, options: &Options) -> Result<()> {
    state.metadata = tx.state.metadata.clone();
    let existing = view(tx, options, Config::default());
    let new_ids: HashSet<_> = state.identities.values().map(|i| i.id).collect();
    for (name, identity) in &tx.state.identities {
        if !new_ids.contains(&identity.id) {
            for item in existing.scan_main(name)? {
                let (rid, _) = item?;
                tx.rows.remove(row_key(identity.id, RowId(rid)))?;
                tx.rows.remove(vec![Value::Integer(8), number(rid)])?;
            }
        }
    }
    tx.state = state;
    super::super::write_batch::load_user_version(&mut tx.state.catalog, &tx.state.metadata)?;
    super::super::write_batch::load_stats(&mut tx.state.catalog, &tx.state.metadata)?;
    Ok(())
}

fn schema_catalog(text: &str) -> Result<Catalog> {
    if text
        .lines()
        .any(|line| line == "ROW" || line.starts_with("ROW\t"))
    {
        return Err(corrupt("data in schema record"));
    }
    Ok(Catalog::from_storage_string(text)?)
}
fn rebuild_indexes(tx: &mut Transaction, options: &Options) -> Result<()> {
    let control = ExecutionControl::new(options.execution_limits, options.cancellation.clone());
    let empty = Bindings::empty();
    let bindings = Bindings::Controlled {
        bindings: &empty,
        control: &control,
    };
    super::rebuild_indexes(tx, options, Config::default(), &bindings)?;
    Ok(())
}

fn import_legacy(plan: Legacy, tx: &mut Transaction, options: &Options) -> Result<u64> {
    let control = ExecutionControl::new(options.execution_limits, options.cancellation.clone());
    let mut f = File::open(&plan.path).map_err(ioerr)?;
    f.seek(SeekFrom::Start(plan.start)).map_err(ioerr)?;
    let mut schema = String::from("RUSQL\n");
    if schema.len() > options.max_wal_payload_bytes {
        return Err(corrupt("schema exceeds migration bound"));
    }
    let mut input = BufReader::new(f.take(plan.len));
    let mut batch = PageBatch::default();
    let mut active = None;
    let mut row_seen = false;
    let mut index_seen = false;
    while let Some(l) = read_line(
        &mut input,
        options
            .pager_options
            .max_value_bytes
            .saturating_mul(3)
            .max(4096),
    )? {
        control.step(1)?;
        let record = l.trim_end_matches(['\n', '\r']);
        if record.is_empty() {
            continue;
        }
        let p: Vec<_> = record.split('\t').collect();
        if p[0] != "ROW" && l.len() > options.max_wal_payload_bytes.saturating_sub(schema.len()) {
            return Err(corrupt("schema exceeds migration bound"));
        }
        match p[0] {
            "FORMAT" | "USER_VERSION" | "VIEW" | "TRIGGER" | "STATS" if active.is_none() => {
                schema.push_str(&l)
            }
            "TABLE" => {
                if active.is_some() || p.len() != 2 {
                    return Err(corrupt("invalid legacy TABLE"));
                }
                let name = match Value::decode(p[1])? {
                    Value::Text(s) if !s.is_empty() => s,
                    _ => return Err(corrupt("invalid table name")),
                };
                active = Some(name);
                row_seen = false;
                index_seen = false;
                schema.push_str(&l)
            }
            "COL" | "CONS" | "IDX" | "IDX2" | "AUTO" => {
                if active.is_none() || row_seen || (p[0] == "COL" && index_seen) {
                    return Err(corrupt("invalid legacy schema order"));
                }
                if p[0] == "IDX" || p[0] == "IDX2" {
                    index_seen = true
                }
                schema.push_str(&l)
            }
            "ROW" => {
                let name = active
                    .as_ref()
                    .ok_or_else(|| corrupt("ROW outside table"))?;
                row_seen = true;
                let tid = match tx.state.identities.get(&name.to_ascii_lowercase()) {
                    Some(i) => i.id,
                    None => {
                        let id = TableId(next(&mut tx.state.next_table)?);
                        tx.state.identities.insert(
                            name.to_ascii_lowercase(),
                            Identity {
                                id,
                                columns: vec![],
                                rows: vec![],
                            },
                        );
                        id
                    }
                };
                let row = p[1..]
                    .iter()
                    .map(|s| Value::decode(s))
                    .collect::<crate::Result<Row>>()?;
                let rid = RowId(next(&mut tx.state.next_row)?);
                batch.put(
                    &mut tx.rows,
                    row_key(tid, rid),
                    encode_row(&row, options.pager_options.max_value_bytes)?,
                )?;
            }
            "ENDTABLE" => {
                if p.len() != 1 {
                    return Err(corrupt("invalid ENDTABLE"));
                }
                let name = active
                    .take()
                    .ok_or_else(|| corrupt("ENDTABLE outside table"))?;
                if !tx.state.identities.contains_key(&name.to_ascii_lowercase()) {
                    let id = TableId(next(&mut tx.state.next_table)?);
                    tx.state.identities.insert(
                        name.to_ascii_lowercase(),
                        Identity {
                            id,
                            columns: vec![],
                            rows: vec![],
                        },
                    );
                }
                schema.push_str(&l)
            }
            _ => return Err(corrupt("unknown legacy record")),
        }
    }
    if active.is_some() {
        return Err(corrupt("unterminated legacy table"));
    }
    batch.flush(&mut tx.rows)?;
    tx.state.catalog = Catalog::from_storage_string(&schema)?;
    super::super::write_batch::sync_user_version(&tx.state.catalog, &mut tx.state.metadata);
    super::super::write_batch::sync_stats(&tx.state.catalog, &mut tx.state.metadata);
    for (name, t) in &tx.state.catalog.tables {
        let ids = tx
            .state
            .identities
            .get_mut(name)
            .ok_or_else(|| corrupt("missing legacy identity"))?;
        for _ in &t.columns {
            ids.columns.push(ColumnId(next(&mut tx.state.next_column)?));
        }
    }
    tx.state.schema_version = tx.state.catalog.tables.len() as u64;
    rebuild_indexes(tx, options)?;
    Ok(1)
}

fn logical<R: Read>(
    input: &mut Input<R>,
    tx: &mut Transaction,
    options: &Options,
    epoch: u64,
) -> Result<()> {
    let prior_row = tx.state.next_row;
    let control = ExecutionControl::new(options.execution_limits, options.cancellation.clone());
    let magic = input.bytes(4)?;
    if magic != b"R2B1" && magic != b"R2B2" {
        return Err(corrupt("unsupported logical version"));
    }
    let front = [
        input.number()?,
        input.number()?,
        input.number()?,
        input.number()?,
    ];
    if front[0] < tx.state.schema_version
        || front[1] < tx.state.next_table
        || front[2] < tx.state.next_column
        || front[3] < tx.state.next_row
    {
        return Err(corrupt("regressed logical frontier"));
    }
    match input.byte()? {
        0 => {
            if front[0] != tx.state.schema_version {
                return Err(corrupt("changed schema without definition"));
            }
        }
        1 => {
            let n = input.count()?;
            let mut schema_bytes = 0usize;
            let mut names = Vec::new();
            let mut schemas = Vec::new();
            for _ in 0..n {
                control.step(1)?;
                let id = TableId(input.number()?);
                let n = input.count()?;
                if n as usize > options.max_wal_payload_bytes / 8 {
                    return Err(corrupt("schema column bound"));
                }
                let mut columns = Vec::new();
                for _ in 0..n {
                    columns.push(ColumnId(input.number()?));
                }
                let text = input.text()?;
                schema_bytes = schema_bytes
                    .saturating_add(text.len())
                    .saturating_add(columns.len().saturating_mul(8))
                    .saturating_add(64);
                if schema_bytes > options.max_wal_payload_bytes {
                    return Err(corrupt("schema exceeds migration bound"));
                }
                let identity = Identity {
                    id,
                    columns,
                    rows: vec![],
                };
                if magic == b"R2B1" {
                    let mut cat = schema_catalog(&text)?;
                    if cat.tables.len() != 1 || !cat.constraints.is_empty() {
                        return Err(corrupt("invalid R2B1 schema"));
                    }
                    let table = cat.tables.pop_first().unwrap().1;
                    if !table.rows.is_empty() {
                        return Err(corrupt("rows in schema record"));
                    }
                    schemas.push(super::super::write_batch::TableSchema {
                        table,
                        identity,
                        constraints: vec![],
                    })
                } else {
                    names.push((text, identity))
                }
            }
            if magic == b"R2B2" {
                let text = input.text()?;
                if text.len() > options.max_wal_payload_bytes.saturating_sub(schema_bytes) {
                    return Err(corrupt("schema exceeds migration bound"));
                }
                let mut catalog = schema_catalog(&text)?;
                if catalog.tables.len() != names.len() {
                    return Err(corrupt("schema count mismatch"));
                }
                for (name, identity) in names {
                    let table = catalog
                        .tables
                        .remove(&name)
                        .ok_or_else(|| corrupt("missing/duplicate table"))?;
                    if !table.rows.is_empty() {
                        return Err(corrupt("rows in schema record"));
                    }
                    let constraints = catalog.constraints.remove(&name).unwrap_or_default();
                    schemas.push(super::super::write_batch::TableSchema {
                        table,
                        identity,
                        constraints,
                    })
                }
            }
            let mut state = tx.state.clone();
            state.apply(WriteBatch {
                schema: Some(schemas),
                schema_version: front[0],
                next_table: front[1],
                next_column: front[2],
                next_row: front[3],
                ..Default::default()
            })?;
            install_schema(tx, state, options)?;
        }
        _ => return Err(corrupt("invalid schema flag")),
    }
    let mut batch = PageBatch::default();
    let mut index = 0u64;
    let n = input.count()?;
    for _ in 0..n {
        control.step(1)?;
        let t = TableId(input.number()?);
        let r = RowId(input.number()?);
        mark(&mut batch, tx, epoch, t, r)?;
        if batch.get(&tx.rows, &row_key(t, r))?.is_none() {
            return Err(corrupt("delete refers to missing row"));
        }
        batch.set(&mut tx.rows, row_key(t, r), None)?;
        batch.set(&mut tx.rows, vec![Value::Integer(8), number(r.0)], None)?;
        index += 1;
    }
    let n = input.count()?;
    for _ in 0..n {
        control.step(1)?;
        let t = TableId(input.number()?);
        let r = RowId(input.number()?);
        mark(&mut batch, tx, epoch, t, r)?;
        let count = input.count()?;
        let name = tx
            .state
            .identities
            .iter()
            .find(|(_, i)| i.id == t)
            .map(|(name, _)| name)
            .ok_or_else(|| corrupt("put refers to missing table"))?;
        if count as usize != tx.state.catalog.tables[name].columns.len()
            || r.0 == 0
            || r.0 > front[3]
        {
            return Err(corrupt("invalid row identity or width"));
        }
        let old = batch.get(&tx.rows, &row_key(t, r))?;
        if r.0 <= prior_row && old.is_none() {
            return Err(corrupt("reused row identity"));
        }
        if let Some(owner) = batch.get(&tx.rows, &[Value::Integer(8), number(r.0)])? {
            if owner != t.0.to_le_bytes() {
                return Err(corrupt("duplicate global row identity"));
            }
        }
        let mut row = Vec::new();
        let row_start = input.left;
        let record_bound = input.max;
        input.max = options.pager_options.max_value_bytes;
        for _ in 0..count {
            row.push(input.value()?);
            if row_start - input.left > options.pager_options.max_value_bytes as u64 {
                return Err(corrupt("decoded row exceeds pager bound"));
            }
        }
        input.max = record_bound;
        batch.put(
            &mut tx.rows,
            row_key(t, r),
            encode_row(&row, options.pager_options.max_value_bytes)?,
        )?;
        batch.put(
            &mut tx.rows,
            vec![Value::Integer(8), number(r.0)],
            t.0.to_le_bytes().to_vec(),
        )?;
        index += 1;
    }
    let n = input.count()?;
    let mut seen = HashSet::new();
    let mut seen_bytes = 0usize;
    for _ in 0..n {
        control.step(1)?;
        let k = input.text()?;
        seen_bytes = seen_bytes.saturating_add(k.len()).saturating_add(32);
        if seen_bytes > options.max_metadata_bytes {
            return Err(corrupt("metadata operation keys exceed migration bound"));
        }
        if k.is_empty() || !seen.insert(k.clone()) {
            return Err(corrupt("empty/duplicate metadata key"));
        }
        match input.byte()? {
            0 => {
                tx.state.metadata.remove(&k);
            }
            1 => {
                tx.state.metadata.insert(k, input.blob()?);
            }
            _ => return Err(corrupt("invalid metadata flag")),
        }
        super::super::check_metadata(&tx.state, options)?;
    }
    super::super::write_batch::load_user_version(&mut tx.state.catalog, &tx.state.metadata)?;
    tx.state.schema_version = front[0];
    tx.state.next_table = front[1];
    tx.state.next_column = front[2];
    tx.state.next_row = front[3];
    batch.flush(&mut tx.rows)?;
    if index > 0 {
        let low = vec![Value::Integer(9), number(epoch)];
        let high = vec![Value::Integer(9), number(epoch), Value::Blob(vec![255; 9])];
        for item in tx.rows.scan_transient(Some(low), Some(high)) {
            let (k, _) = item?;
            batch.set(&mut tx.rows, k, None)?;
        }
        batch.flush(&mut tx.rows)?;
    }
    Ok(())
}
fn mark(
    batch: &mut PageBatch,
    tx: &mut Transaction,
    epoch: u64,
    t: TableId,
    r: RowId,
) -> Result<()> {
    let k = vec![Value::Integer(9), number(epoch), number(t.0), number(r.0)];
    if batch.get(&tx.rows, &k)?.is_some() {
        return Err(corrupt("duplicate/conflicting logical operation"));
    }
    batch.put(&mut tx.rows, k, vec![])?;
    Ok(())
}

fn import_portable(path: &Path, tx: &mut Transaction, options: &Options) -> Result<u64> {
    let mut file = File::open(path).map_err(ioerr)?;
    let len = file.metadata().map_err(ioerr)?.len();
    if len < 44 {
        return Err(corrupt("truncated portable snapshot"));
    }
    let mut header = [0; 32];
    file.read_exact(&mut header).map_err(ioerr)?;
    if &header[..8] != PORTABLE {
        return Err(corrupt("invalid portable header"));
    }
    let sequence = u64::from_le_bytes(header[8..16].try_into().unwrap());
    let n = u64::from_le_bytes(header[16..24].try_into().unwrap());
    if n.checked_add(44) != Some(len)
        || crate::storage::wal::checksum(&header[..24])
            != u32::from_le_bytes(header[24..28].try_into().unwrap())
        || header[28..] != [0; 4]
    {
        return Err(corrupt("invalid portable size/header"));
    }
    let mut input = Input::new(
        &mut file,
        n,
        options
            .max_wal_payload_bytes
            .max(options.pager_options.max_value_bytes),
    );
    logical(&mut input, tx, options, 1)?;
    if input.left != 0 {
        return Err(corrupt("trailing portable payload"));
    }
    let sum = input.crc.finish();
    let mut tail = [0; 12];
    file.read_exact(&mut tail).map_err(ioerr)?;
    if &tail[..8] != b"COMPLETE" || u32::from_le_bytes(tail[8..].try_into().unwrap()) != sum {
        return Err(corrupt("portable checksum mismatch"));
    }
    rebuild_indexes(tx, options)?;
    Ok(sequence)
}

fn import_v2(path: &Path, tx: &mut Transaction, options: &Options) -> Result<u64> {
    let mut file = BufReader::new(File::open(path).map_err(ioerr)?);
    let len = file.get_ref().metadata().map_err(ioerr)?.len();
    let mut header = [0; 64];
    file.read_exact(&mut header)
        .map_err(|_| corrupt("truncated WAL header"))?;
    if &header[..8] != b"RUSQLW2\0"
        || u32::from_le_bytes(header[8..12].try_into().unwrap()) != 1
        || u32::from_le_bytes(header[12..16].try_into().unwrap()) != 64
        || crate::storage::wal::checksum(&header[..48])
            != u32::from_le_bytes(header[48..52].try_into().unwrap())
        || header[52..] != [0; 12]
    {
        return Err(corrupt("invalid WAL header"));
    }
    let mut sequence = u64::from_le_bytes(header[32..40].try_into().unwrap());
    let mut checkpoint_seq = 0;
    let checkpoint = side(path, ".checkpoint");
    if checkpoint.try_exists().map_err(ioerr)? {
        regular(&checkpoint)?;
        let mut f = BufReader::new(File::open(&checkpoint).map_err(ioerr)?);
        let length = f.get_ref().metadata().map_err(ioerr)?.len();
        let mut h = [0; 40];
        f.read_exact(&mut h)
            .map_err(|_| corrupt("truncated checkpoint"))?;
        let n = u64::from_le_bytes(h[32..40].try_into().unwrap());
        checkpoint_seq = u64::from_le_bytes(h[24..32].try_into().unwrap());
        if &h[..8] != b"RUSQLC2\0"
            || h[8..24] != header[16..32]
            || n.checked_add(48) != Some(length)
        {
            return Err(corrupt("checkpoint identity/length mismatch"));
        }
        let mut input = Input::new(
            &mut f,
            n,
            options
                .max_wal_payload_bytes
                .max(options.pager_options.max_value_bytes),
        );
        input.crc.add(&h);
        let snapshot = input.bytes(4)?;
        if snapshot != b"R2S1" || input.number()? != checkpoint_seq {
            return Err(corrupt("invalid logical snapshot"));
        }
        let _last_tx = input.number()?;
        logical(&mut input, tx, options, 1)?;
        if input.left != 0 {
            return Err(corrupt("trailing checkpoint bytes"));
        }
        let sum = input.crc.finish();
        let mut tail = [0; 8];
        f.read_exact(&mut tail).map_err(ioerr)?;
        if &tail[..4] != b"DONE" || u32::from_le_bytes(tail[4..].try_into().unwrap()) != sum {
            return Err(corrupt("checkpoint checksum mismatch"));
        }
    }
    if sequence > checkpoint_seq {
        return Err(corrupt("WAL depends on missing checkpoint"));
    }
    let mut offset = 64u64;
    let mut epoch = 2;
    while offset < len {
        if len - offset < 40 {
            break;
        }
        let mut h = [0; 40];
        file.read_exact(&mut h).map_err(ioerr)?;
        if &h[..4] != b"TXN2"
            || u32::from_le_bytes(h[4..8].try_into().unwrap()) != 1
            || u32::from_le_bytes(h[32..36].try_into().unwrap())
                != crate::storage::wal::checksum(&h[..32])
            || h[36..] != [0; 4]
        {
            return Err(corrupt("invalid WAL frame"));
        }
        let n = u64::from_le_bytes(h[8..16].try_into().unwrap());
        let frame = n
            .checked_add(64)
            .ok_or_else(|| corrupt("frame size overflow"))?;
        if len - offset < frame {
            break;
        }
        let seq = u64::from_le_bytes(h[24..32].try_into().unwrap());
        if sequence.checked_add(1) != Some(seq) {
            return Err(corrupt("noncontiguous WAL sequence"));
        }
        let mut input = Input::new(
            &mut file,
            n,
            options
                .max_wal_payload_bytes
                .max(options.pager_options.max_value_bytes),
        );
        input.crc.add(&h);
        if seq > checkpoint_seq {
            logical(&mut input, tx, options, epoch)?;
        } else {
            input.skip()?
        }
        if input.left != 0 {
            return Err(corrupt("trailing WAL logical bytes"));
        }
        let sum = input.crc.finish();
        let mut tail = [0; 24];
        file.read_exact(&mut tail).map_err(ioerr)?;
        if &tail[..4] != b"CMIT"
            || tail[4..12] != h[16..24]
            || tail[12..20] != h[24..32]
            || u32::from_le_bytes(tail[20..].try_into().unwrap()) != sum
        {
            return Err(corrupt("invalid WAL commit checksum"));
        }
        sequence = seq;
        offset += frame;
        epoch += 1;
    }
    if sequence < checkpoint_seq {
        return Err(corrupt("incomplete WAL before checkpoint frontier"));
    }
    rebuild_indexes(tx, options)?;
    Ok(sequence)
}

pub fn ensure_complete(path: &Path) -> Result<()> {
    if crate::storage::wal::sidecar(path, ".migration-incomplete")
        .try_exists()
        .map_err(sql_error)?
    {
        return Err(Error::new(
            ErrorKind::Corruption,
            "migration destination is incomplete",
        ));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MigrationStep {
    MarkerCreated,
    MarkerWritten,
    MarkerSynced,
    MarkerDirSynced,
    DestinationCreated,
    Imported,
    Committed,
    BeforeMarkerRemove,
    AfterMarkerRemove,
    MarkerRemovedSynced,
}

pub fn migrate(
    source: impl AsRef<Path>,
    destination: impl AsRef<Path>,
    options: Options,
) -> Result<Database> {
    migrate_with_hook(source, destination, options, &mut |_| Ok(()))
}

fn migrate_with_hook(
    source: impl AsRef<Path>,
    destination: impl AsRef<Path>,
    options: Options,
    hook: &mut dyn FnMut(MigrationStep) -> Result<()>,
) -> Result<Database> {
    let source = normalize_leaf(source.as_ref())?;
    let destination = normalize_leaf(destination.as_ref())?;
    let _lock = lock_source(&source)?;
    fresh(&destination)?;
    reject_overlap(&source, &destination)?;
    let marker = side(&destination, ".migration-incomplete");
    let mut mark = create_private(&marker)?;
    let marker_result = (|| -> Result<()> {
        hook(MigrationStep::MarkerCreated)?;
        mark.write_all(b"RUSQL disk migration incomplete\n")
            .map_err(ioerr)?;
        hook(MigrationStep::MarkerWritten)?;
        mark.sync_all().map_err(ioerr)?;
        hook(MigrationStep::MarkerSynced)?;
        directory_sync(&marker)?;
        hook(MigrationStep::MarkerDirSynced)?;
        Ok(())
    })();
    drop(mark);
    marker_result?;
    let store = DiskStore::create_new_with_limits(
        &destination,
        options.pager_options,
        options.resource_limits.pager_limits(),
    )?;
    hook(MigrationStep::DestinationCreated)?;
    let writers = super::writers::WriterRegistry::default();
    let active_writers = writers.counter();
    let mut db = Database {
        shared: Arc::new(Mutex::new(Shared {
            store,
            catalog_cache: None,
            writers,
            ids: Arc::new(super::writers::IdAllocator::default()),
            checked_references_at: None,
            layout_hint: None,
            versioned_hint: None,
            next_connection: 1,
            next_tx: 1,
        })),
        tx: None,
        temp: crate::catalog::TempCatalog::default(),
        pragmas: crate::execution::PragmaSettings::default(),
        options: options.clone(),
        spill: Config::default(),
        connection: 1,
        statement_cache: Mutex::default(),
        changes: 0,
        last_insert_rowid: 0,
        active_writers,
        resources: Arc::new(crate::v2::resources::ConnectionResources::new(
            options.resource_limits,
        )),
    };
    let _resources = crate::v2::resources::enter(&db.resources);
    db.begin()?;
    let mut magic = [0; 16];
    let mut source_file = File::open(&source).map_err(ioerr)?;
    let magic_length = source_file.read(&mut magic).map_err(ioerr)?;
    if magic_length < 6 {
        return Err(corrupt("truncated source header"));
    }
    let sequence = if &magic[..8] == PORTABLE {
        import_portable(&source, db.tx.as_mut().unwrap(), &options)?
    } else if &magic[..8] == b"RUSQLW2\0" {
        import_v2(&source, db.tx.as_mut().unwrap(), &options)?
    } else if super::sqlite::is_sqlite(&magic[..magic_length]) {
        super::sqlite::import(&source, &mut db, &options)?
    } else {
        import_legacy(legacy_source(&source)?, db.tx.as_mut().unwrap(), &options)?
    };
    hook(MigrationStep::Imported)?;
    if sequence == 0 {
        let tx = db.tx.as_ref().unwrap();
        if !tx.state.catalog.tables.is_empty()
            || !tx.state.identities.is_empty()
            || !tx.state.metadata.is_empty()
            || tx.state.schema_version != 0
            || tx.state.next_table != 0
            || tx.state.next_column != 0
            || tx.state.next_row != 0
        {
            return Err(corrupt("nonempty source has zero commit sequence"));
        }
        db.rollback()?;
    } else {
        let control = ExecutionControl::new(options.execution_limits, options.cancellation.clone());
        control.set_pragmas(crate::execution::PragmaSettings {
            foreign_keys: false,
            ..Default::default()
        });
        let empty = Bindings::empty();
        let bindings = Bindings::Controlled {
            bindings: &empty,
            control: &control,
        };
        let spill = db.spill;
        {
            let tx = db.tx.as_mut().unwrap();
            super::upgrade_layout(tx, &options, spill, &bindings)?;
        }
        let snapshot = db.snapshot()?;
        validate(&snapshot, &bindings, spill, true)?;
        let tx = db.tx.as_mut().unwrap();
        tx.state.commit_seq = sequence;
        tx.rows.put(
            vec![Value::Integer(META)],
            codec::checkpoint(&tx.state, 0, options.max_wal_payload_bytes)?,
        )?;
        let tx = db.tx.take().unwrap();
        let connection = db.connection;
        let mut shared = db
            .shared
            .lock()
            .map_err(|_| corrupt("migration lock poisoned"))?;
        shared.store.commit_migration(tx.rows, sequence)?;
        shared.writers.end(connection);
    }
    hook(MigrationStep::Committed)?;
    hook(MigrationStep::BeforeMarkerRemove)?;
    std::fs::remove_file(&marker).map_err(ioerr)?;
    hook(MigrationStep::AfterMarkerRemove)?;
    directory_sync(&marker).map_err(|e| Error::new(ErrorKind::OutcomeUnknown, e.to_string()))?;
    hook(MigrationStep::MarkerRemovedSynced)?;
    Ok(db)
}

pub fn export(snapshot: &Snapshot, destination: impl AsRef<Path>) -> Result<()> {
    export_with_observer(snapshot, destination, None)
}

pub(crate) fn export_with_observer(
    snapshot: &Snapshot,
    destination: impl AsRef<Path>,
    observer: Option<&dyn Fn(crate::storage::wal::CreateBarrier) -> io::Result<()>>,
) -> Result<()> {
    let path = normalize_leaf(destination.as_ref())?;
    snapshot.validate_export_path(&path)?;
    let mut stream_error = None;
    let result = crate::storage::wal::atomic_create_with(&path, observer, |file| {
        match write_portable(snapshot, file) {
            Ok(()) => Ok(()),
            Err(error) => {
                stream_error = Some(error);
                Err(io::Error::other("portable export write failed"))
            }
        }
    });
    match result {
        Ok(()) => Ok(()),
        Err(error) => match stream_error {
            Some(original) => Err(original),
            None => Err(Error::from(error)),
        },
    }
}

fn write_portable(snapshot: &Snapshot, file: &mut File) -> Result<()> {
    let control = ExecutionControl::new(
        snapshot.options.execution_limits,
        snapshot.options.cancellation.clone(),
    );
    control.step(0)?;
    let mut header = [0; 32];
    header[..8].copy_from_slice(PORTABLE);
    header[8..16].copy_from_slice(&snapshot.commit_seq().to_le_bytes());
    file.write_all(&header).map_err(ioerr)?;
    let batch = WriteBatch {
        schema: Some(snapshot.state.schemas()),
        schema_version: snapshot.state.schema_version,
        next_table: snapshot.state.next_table,
        next_column: snapshot.state.next_column,
        next_row: snapshot.state.next_row,
        ..Default::default()
    };
    let encoded = codec::encode(&batch, snapshot.options.max_wal_payload_bytes)?;
    // The schema-only encoder ends with three empty counts. Write its prefix,
    // then stream the exact row and metadata sequences without collecting them.
    let mut out = Export {
        file,
        crc: Crc::new(),
        bytes: 0,
    };
    out.raw(&encoded[..encoded.len() - 16])?;
    let mut count = 0u64;
    for name in snapshot.state.catalog.tables.keys() {
        for item in snapshot.scan_main(name)? {
            control.step(1)?;
            item?;
            count = count
                .checked_add(1)
                .ok_or_else(|| corrupt("row count overflow"))?;
        }
    }
    out.number(count)?;
    for (name, identity) in &snapshot.state.identities {
        for item in snapshot.scan_main(name)? {
            control.step(1)?;
            let (rid, row) = item?;
            out.number(identity.id.0)?;
            out.number(rid)?;
            out.number(row.len() as u64)?;
            for value in row {
                out.value(&value)?;
            }
        }
    }
    out.number(snapshot.state.metadata.len() as u64)?;
    for (key, value) in &snapshot.state.metadata {
        out.blob(key.as_bytes())?;
        out.raw(&[1])?;
        out.blob(value)?;
    }
    let bytes = out.bytes;
    let sum = out.crc.finish();
    out.file.write_all(b"COMPLETE").map_err(ioerr)?;
    out.file.write_all(&sum.to_le_bytes()).map_err(ioerr)?;
    header[16..24].copy_from_slice(&bytes.to_le_bytes());
    let sum = crate::storage::wal::checksum(&header[..24]);
    header[24..28].copy_from_slice(&sum.to_le_bytes());
    out.file.seek(SeekFrom::Start(0)).map_err(ioerr)?;
    out.file.write_all(&header).map_err(ioerr)?;
    Ok(())
}

/// Compatibility text export. Legacy text has no stable identities or metadata;
/// metadata is rejected, while a subsequent import assigns fresh identities.
/// Use `export` for an exact identity-preserving portable snapshot.
pub fn export_legacy(snapshot: &Snapshot, destination: impl AsRef<Path>) -> Result<()> {
    export_legacy_with_observer(snapshot, destination, None)
}

pub(crate) fn export_legacy_with_observer(
    snapshot: &Snapshot,
    destination: impl AsRef<Path>,
    observer: Option<&dyn Fn(crate::storage::wal::CreateBarrier) -> io::Result<()>>,
) -> Result<()> {
    if snapshot
        .state
        .metadata
        .keys()
        .any(|key| key != crate::pragma::USER_VERSION_KEY)
    {
        return Err(Error::new(
            ErrorKind::NotCommitted,
            "legacy export cannot represent metadata",
        ));
    }
    let path = normalize_leaf(destination.as_ref())?;
    snapshot.validate_export_path(&path)?;
    let mut stream_error = None;
    let result =
        crate::storage::wal::atomic_create_with(&path, observer, |file| {
            match write_legacy(snapshot, file) {
                Ok(()) => Ok(()),
                Err(error) => {
                    stream_error = Some(error);
                    Err(io::Error::other("legacy export write failed"))
                }
            }
        });
    match result {
        Ok(()) => Ok(()),
        Err(error) => match stream_error {
            Some(original) => Err(original),
            None => Err(Error::from(error)),
        },
    }
}

fn write_legacy(snapshot: &Snapshot, file: &mut File) -> Result<()> {
    let control = ExecutionControl::new(
        snapshot.options.execution_limits,
        snapshot.options.cancellation.clone(),
    );
    control.step(0)?;
    let schema = snapshot.state.catalog.to_storage_string();
    let mut table = None;
    for line in schema.lines() {
        if let Some(encoded) = line.strip_prefix("TABLE\t") {
            table = Some(match Value::decode(encoded)? {
                Value::Text(name) => name,
                _ => return Err(corrupt("invalid schema name")),
            });
        }
        if line == "ENDTABLE" {
            let name = table
                .take()
                .ok_or_else(|| corrupt("invalid schema table"))?;
            for item in snapshot.scan_main(&name)? {
                control.step(1)?;
                let (_, row) = item?;
                file.write_all(b"ROW").map_err(ioerr)?;
                for value in row {
                    file.write_all(b"\t").map_err(ioerr)?;
                    file.write_all(value.encode().as_bytes()).map_err(ioerr)?;
                }
                file.write_all(b"\n").map_err(ioerr)?;
            }
        }
        writeln!(file, "{line}").map_err(ioerr)?;
    }
    Ok(())
}

struct Export<'a> {
    file: &'a mut File,
    crc: Crc,
    bytes: u64,
}
impl Export<'_> {
    fn raw(&mut self, bytes: &[u8]) -> Result<()> {
        self.file.write_all(bytes).map_err(ioerr)?;
        self.crc.add(bytes);
        self.bytes = self
            .bytes
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| corrupt("export length overflow"))?;
        Ok(())
    }
    fn number(&mut self, n: u64) -> Result<()> {
        self.raw(&n.to_le_bytes())
    }
    fn blob(&mut self, bytes: &[u8]) -> Result<()> {
        self.number(bytes.len() as u64)?;
        self.raw(bytes)
    }
    fn value(&mut self, value: &Value) -> Result<()> {
        match value {
            Value::Null => self.raw(&[0]),
            Value::Integer(n) => {
                self.raw(&[1])?;
                self.raw(&n.to_le_bytes())
            }
            Value::Real(n) => {
                self.raw(&[2])?;
                self.raw(&n.to_bits().to_le_bytes())
            }
            Value::Text(s) => {
                self.raw(&[3])?;
                self.blob(s.as_bytes())
            }
            Value::Blob(b) => {
                self.raw(&[4])?;
                self.blob(b)
            }
            Value::Boolean(b) => self.raw(&[5, u8::from(*b)]),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::wal::CreateBarrier;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "rusql-migration-unit-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn disk_source(path: &Path) {
        let mut db = Database::open(path).unwrap();
        db.execute_sql("CREATE TABLE t(n INT); INSERT INTO t VALUES(7)")
            .unwrap();
    }

    fn legacy_source(path: &Path) {
        let mut db = crate::db::Database::open(path).unwrap();
        db.execute_sql("CREATE TABLE t(n INT); INSERT INTO t VALUES(7)")
            .unwrap();
    }

    fn row_count(path: &Path) -> Vec<Value> {
        let db = Database::open(path).unwrap();
        db.query("SELECT COUNT(*) FROM t")
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
    }

    fn run_child(dir: &Dir, kind: &str, step: &str) {
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["migration_crash_child", "--nocapture"])
            .env("RUSQL_MIGRATION_UNIT_ROOT", &dir.0)
            .env("RUSQL_MIGRATION_UNIT_KIND", kind)
            .env("RUSQL_MIGRATION_UNIT_STEP", step)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(86), "{kind} {step}: {output:?}");
    }

    #[test]
    fn migration_crash_child() {
        let Some(root) = std::env::var_os("RUSQL_MIGRATION_UNIT_ROOT") else {
            return;
        };
        let root = PathBuf::from(root);
        let kind = std::env::var("RUSQL_MIGRATION_UNIT_KIND").unwrap();
        let step = std::env::var("RUSQL_MIGRATION_UNIT_STEP").unwrap();
        let source = root.join("source");
        let destination = root.join("destination");
        match kind.as_str() {
            "migrate" => {
                let mut hook = |observed: MigrationStep| -> Result<()> {
                    if format!("{observed:?}") == step {
                        std::process::exit(86);
                    }
                    Ok(())
                };
                migrate_with_hook(
                    &source,
                    &destination,
                    Database::default_options(),
                    &mut hook,
                )
                .unwrap();
            }
            "export" | "export_legacy" => {
                let db = Database::open(root.join("db")).unwrap();
                let snapshot = db.snapshot().unwrap();
                let observer = |observed: CreateBarrier| -> std::io::Result<()> {
                    if format!("{observed:?}") == step {
                        std::process::exit(86);
                    }
                    Ok(())
                };
                if kind == "export" {
                    export_with_observer(&snapshot, &destination, Some(&observer)).unwrap();
                } else {
                    export_legacy_with_observer(&snapshot, &destination, Some(&observer)).unwrap();
                }
            }
            other => panic!("unknown child kind {other}"),
        }
        panic!("barrier was not reached: {kind} {step}");
    }

    const CREATE_STEPS: [CreateBarrier; 8] = [
        CreateBarrier::BeforeWrite,
        CreateBarrier::AfterWrite,
        CreateBarrier::BeforeSync,
        CreateBarrier::AfterSync,
        CreateBarrier::BeforeLink,
        CreateBarrier::AfterLink,
        CreateBarrier::BeforeDirectorySync,
        CreateBarrier::AfterDirectorySync,
    ];
    const MIGRATE_STEPS: [MigrationStep; 10] = [
        MigrationStep::MarkerCreated,
        MigrationStep::MarkerWritten,
        MigrationStep::MarkerSynced,
        MigrationStep::MarkerDirSynced,
        MigrationStep::DestinationCreated,
        MigrationStep::Imported,
        MigrationStep::Committed,
        MigrationStep::BeforeMarkerRemove,
        MigrationStep::AfterMarkerRemove,
        MigrationStep::MarkerRemovedSynced,
    ];

    fn export_linked(barrier: CreateBarrier) -> bool {
        matches!(
            barrier,
            CreateBarrier::AfterLink
                | CreateBarrier::BeforeDirectorySync
                | CreateBarrier::AfterDirectorySync
        )
    }

    fn migration_published(step: MigrationStep) -> bool {
        matches!(
            step,
            MigrationStep::AfterMarkerRemove | MigrationStep::MarkerRemovedSynced
        )
    }

    fn no_hidden_temp(dir: &Dir) {
        for entry in std::fs::read_dir(&dir.0).unwrap() {
            let name = entry.unwrap().file_name();
            assert!(
                !name.to_string_lossy().ends_with(".new"),
                "left temporary file {name:?}"
            );
        }
    }

    #[test]
    fn export_publication_crash_steps_publish_complete_or_nothing() {
        for kind in ["export", "export_legacy"] {
            for barrier in CREATE_STEPS {
                let dir = Dir::new();
                let db_path = dir.path("db");
                disk_source(&db_path);
                let before = std::fs::read(&db_path).unwrap();
                run_child(&dir, kind, &format!("{barrier:?}"));
                assert_eq!(std::fs::read(&db_path).unwrap(), before);
                assert_eq!(row_count(&db_path), vec![Value::Integer(1)]);
                let destination = dir.path("destination");
                if export_linked(barrier) {
                    let restored = dir.path("restored");
                    migrate(&destination, &restored, Database::default_options()).unwrap();
                    assert_eq!(row_count(&restored), vec![Value::Integer(1)]);
                } else {
                    assert!(!destination.exists(), "{kind} {barrier:?}");
                    let db = Database::open(&db_path).unwrap();
                    let snapshot = db.snapshot().unwrap();
                    if kind == "export" {
                        export(&snapshot, &destination).unwrap();
                    } else {
                        export_legacy(&snapshot, &destination).unwrap();
                    }
                    drop(snapshot);
                    drop(db);
                    let restored = dir.path("restored");
                    migrate(&destination, &restored, Database::default_options()).unwrap();
                    assert_eq!(row_count(&restored), vec![Value::Integer(1)]);
                }
            }
        }
    }

    #[test]
    fn export_errors_cleanup_temporary_files_and_keep_outcome_kind() {
        for kind in ["export", "export_legacy"] {
            for barrier in CREATE_STEPS {
                let dir = Dir::new();
                let db_path = dir.path("db");
                disk_source(&db_path);
                let db = Database::open(&db_path).unwrap();
                let snapshot = db.snapshot().unwrap();
                let destination = dir.path("destination");
                let observer = |observed: CreateBarrier| -> std::io::Result<()> {
                    if observed == barrier {
                        Err(std::io::Error::other("injected export failure"))
                    } else {
                        Ok(())
                    }
                };
                let result = if kind == "export" {
                    export_with_observer(&snapshot, &destination, Some(&observer))
                } else {
                    export_legacy_with_observer(&snapshot, &destination, Some(&observer))
                };
                let error = result.unwrap_err();
                assert_eq!(
                    error.kind,
                    if export_linked(barrier) {
                        ErrorKind::OutcomeUnknown
                    } else {
                        ErrorKind::NotCommitted
                    },
                    "{kind} {barrier:?}"
                );
                drop(snapshot);
                drop(db);
                no_hidden_temp(&dir);
                if export_linked(barrier) {
                    let restored = dir.path("restored");
                    migrate(&destination, &restored, Database::default_options()).unwrap();
                    assert_eq!(row_count(&restored), vec![Value::Integer(1)]);
                } else {
                    assert!(!destination.exists());
                    let db = Database::open(&db_path).unwrap();
                    let snapshot = db.snapshot().unwrap();
                    if kind == "export" {
                        export(&snapshot, &destination).unwrap();
                    } else {
                        export_legacy(&snapshot, &destination).unwrap();
                    }
                }
            }
        }
    }

    #[test]
    fn cancelled_export_cleans_temporary_file() {
        let dir = Dir::new();
        let db_path = dir.path("db");
        disk_source(&db_path);
        let options = Database::default_options();
        options.cancellation.cancel();
        let db = Database::open_with_options(&db_path, options).unwrap();
        let snapshot = db.snapshot().unwrap();
        let destination = dir.path("destination");
        assert!(export(&snapshot, &destination).is_err());
        drop(snapshot);
        drop(db);
        assert!(!destination.exists());
        no_hidden_temp(&dir);
    }

    #[test]
    fn migration_crash_at_each_step_preserves_source_and_marker_gate() {
        for step in MIGRATE_STEPS {
            let dir = Dir::new();
            let source = dir.path("source");
            legacy_source(&source);
            let before = std::fs::read(&source).unwrap();
            run_child(&dir, "migrate", &format!("{step:?}"));
            assert_eq!(std::fs::read(&source).unwrap(), before);
            drop(crate::db::Database::open(&source).unwrap());
            let destination = dir.path("destination");
            let marker = side(&destination, ".migration-incomplete");
            if migration_published(step) {
                assert!(!marker.exists(), "{step:?}");
                assert_eq!(row_count(&destination), vec![Value::Integer(1)]);
            } else {
                assert!(marker.exists(), "{step:?}");
                assert!(Database::open(&destination).is_err(), "{step:?}");
            }
            let retry = dir.path("retry");
            migrate(&source, &retry, Database::default_options()).unwrap();
            assert_eq!(row_count(&retry), vec![Value::Integer(1)]);
        }
    }

    #[test]
    fn migration_hook_errors_leave_documented_destination_state() {
        for step in MIGRATE_STEPS {
            let dir = Dir::new();
            let source = dir.path("source");
            legacy_source(&source);
            let before = std::fs::read(&source).unwrap();
            let destination = dir.path("destination");
            let result = migrate_with_hook(
                &source,
                &destination,
                Database::default_options(),
                &mut |observed| {
                    if observed == step {
                        Err(Error::new(
                            ErrorKind::NotCommitted,
                            "injected migration failure",
                        ))
                    } else {
                        Ok(())
                    }
                },
            );
            assert!(result.is_err(), "{step:?}");
            assert_eq!(std::fs::read(&source).unwrap(), before);
            let marker = side(&destination, ".migration-incomplete");
            if migration_published(step) {
                assert!(!marker.exists(), "{step:?}");
                assert_eq!(row_count(&destination), vec![Value::Integer(1)]);
            } else {
                assert!(marker.exists(), "{step:?}");
                assert!(Database::open(&destination).is_err(), "{step:?}");
            }
            let retry = dir.path("retry");
            migrate(&source, &retry, Database::default_options()).unwrap();
            assert_eq!(row_count(&retry), vec![Value::Integer(1)]);
        }
    }

    #[cfg(unix)]
    #[test]
    fn migration_and_export_reject_symlinks_and_overlapping_sidecars() {
        use std::os::unix::fs::symlink;
        let dir = Dir::new();
        let source = dir.path("source");
        legacy_source(&source);
        let before = std::fs::read(&source).unwrap();
        let overlap = side(&source, ".journal");
        assert!(migrate(&source, &overlap, Database::default_options()).is_err());
        assert!(!overlap.exists());
        assert_eq!(std::fs::read(&source).unwrap(), before);

        let v2_source = dir.path("v2");
        {
            let mut db = crate::v2::MemoryDatabase::open(&v2_source).unwrap();
            db.execute_sql("CREATE TABLE t(n INT); INSERT INTO t VALUES(7)")
                .unwrap();
        }
        let v2_before = std::fs::read(&v2_source).unwrap();
        let v2_overlap = side(&v2_source, ".checkpoint");
        assert!(migrate(&v2_source, &v2_overlap, Database::default_options()).is_err());
        assert!(!v2_overlap.exists());
        assert_eq!(std::fs::read(&v2_source).unwrap(), v2_before);
        let v2_copy = dir.path("v2-copy");
        migrate(&v2_source, &v2_copy, Database::default_options()).unwrap();
        assert_eq!(row_count(&v2_copy), vec![Value::Integer(1)]);

        let keep = dir.path("keep");
        std::fs::write(&keep, b"keep").unwrap();
        let destination = dir.path("symlink-destination");
        symlink(&keep, &destination).unwrap();
        assert!(migrate(&source, &destination, Database::default_options()).is_err());
        assert_eq!(std::fs::read(&keep).unwrap(), b"keep");

        let sidecar_destination = dir.path("symlink-sidecar");
        let lock = side(&sidecar_destination, ".lock");
        symlink(&keep, &lock).unwrap();
        assert!(migrate(&source, &sidecar_destination, Database::default_options()).is_err());
        assert_eq!(std::fs::read(&keep).unwrap(), b"keep");
        assert!(!sidecar_destination.exists());

        let symlink_source = dir.path("symlink-source");
        legacy_source(&symlink_source);
        let lock = side(&symlink_source, ".lock");
        std::fs::remove_file(&lock).unwrap();
        symlink(&keep, &lock).unwrap();
        let symlink_source_before = std::fs::read(&symlink_source).unwrap();
        assert!(migrate(
            &symlink_source,
            dir.path("symlink-source-copy"),
            Database::default_options()
        )
        .is_err());
        assert_eq!(
            std::fs::read(&symlink_source).unwrap(),
            symlink_source_before
        );
        assert_eq!(std::fs::read(&keep).unwrap(), b"keep");

        let v2_checkpoint = side(&v2_source, ".checkpoint");
        symlink(&keep, &v2_checkpoint).unwrap();
        assert!(migrate(
            &v2_source,
            dir.path("v2-sidecar-copy"),
            Database::default_options()
        )
        .is_err());
        assert_eq!(std::fs::read(&keep).unwrap(), b"keep");
        assert_eq!(std::fs::read(&v2_source).unwrap(), v2_before);

        let db_path = dir.path("disk");
        disk_source(&db_path);
        let db = Database::open(&db_path).unwrap();
        let snapshot = db.snapshot().unwrap();
        let export_destination = dir.path("export-symlink");
        symlink(&keep, &export_destination).unwrap();
        assert!(export(&snapshot, &export_destination).is_err());
        assert_eq!(std::fs::read(&keep).unwrap(), b"keep");
        no_hidden_temp(&dir);
    }
}
