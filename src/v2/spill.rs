//! Temporary disk relations and stable external sorting without a relation-sized
//! allocation. These files are execution scratch space, never durable commits.
//! `RUSQL_TEMP_DIR` selects an existing trusted scratch directory; otherwise the
//! operating system's temporary directory is used. Set it on a child process to
//! choose disk storage when the host's default temporary directory is a tmpfs.
use super::resources::{self, ConnectionResources, SortReservation};
use crate::{storage::wal::checksum, CancellationToken, Error, Result, Row, Value};
use std::cmp::Ordering;
use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::Arc;

const MAGIC: &[u8; 8] = b"RSPILL2\0";
const LEVELS: usize = 64;

#[path = "buffered.rs"]
pub(crate) mod buffered;
#[path = "spill_index.rs"]
pub(crate) mod indexed;

/// `run_bytes` limits the sort run buffer, not the relation's disk size.
/// A row larger than this buffer forms a singleton run. `max_row_bytes` bounds
/// encoded and decoded rows separately. Decoding needs at most one such encoded
/// record plus its bounded decoded values per open reader;
/// merging has at most `merge_fan_in` readers. Stable sorting can use additional
/// temporary row slots proportional to the bounded run buffer.
#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub run_bytes: usize,
    pub max_row_bytes: usize,
    pub merge_fan_in: usize,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            run_bytes: 4 * 1024 * 1024,
            max_row_bytes: 16 * 1024 * 1024,
            merge_fan_in: 8,
        }
    }
}
impl Config {
    fn validate(self) -> Result<Self> {
        if self.run_bytes == 0 || self.max_row_bytes < 8 || !(2..=64).contains(&self.merge_fan_in) {
            return Err(Error::new(
                "invalid spill buffer, row bound or merge fan-in",
            ));
        }
        Ok(self)
    }
}

#[derive(Debug)]
struct Lease {
    directory: PathBuf,
    file: PathBuf,
    resources: Option<Arc<ConnectionResources>>,
    accounted: AtomicU64,
}
impl Lease {
    fn charge(&self, bytes: u64) -> Result<()> {
        if let Some(resources) = &self.resources {
            let amount = usize::try_from(bytes)
                .map_err(|_| resources::budget_error("spill file bytes"))?;
            resources.reserve_spill(amount)?;
            self.accounted.fetch_add(bytes, AtomicOrdering::Relaxed);
        }
        Ok(())
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(resources) = &self.resources {
            let bytes = self.accounted.load(AtomicOrdering::Relaxed);
            let bytes = usize::try_from(bytes).unwrap_or(usize::MAX);
            resources.release_spill(bytes);
            resources.release_temp_dir(&self.directory);
        } else {
            let _ = std::fs::remove_dir_all(&self.directory);
        }
    }
}
fn open_private(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    Ok(options.open(path)?)
}
fn temporary() -> Result<(Arc<Lease>, File)> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    if let Some(resources) = resources::active() {
        let directory = resources.create_temp_dir()?;
        let lease = Arc::new(Lease {
            file: directory.join("rows"),
            directory,
            resources: Some(resources),
            accounted: AtomicU64::new(0),
        });
        let file = open_private(&lease.file)?;
        return Ok((lease, file));
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| Error::new("spill clock predates epoch"))?
        .as_nanos();
    let parent = std::env::var_os("RUSQL_TEMP_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    for _ in 0..64 {
        let directory = parent.join(format!(
            "rusql-spill-{}-{stamp}-{}",
            std::process::id(),
            NEXT.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        let options = std::fs::DirBuilder::new();
        #[cfg(unix)]
        let options = {
            use std::os::unix::fs::DirBuilderExt;
            let mut options = options;
            options.mode(0o700);
            options
        };
        match options.create(&directory) {
            Ok(()) => {
                let lease = Arc::new(Lease {
                    file: directory.join("rows"),
                    directory,
                    resources: None,
                    accounted: AtomicU64::new(0),
                });
                let file = open_private(&lease.file)?;
                return Ok((lease, file));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err(Error::new("unable to allocate unique spill directory"))
}
fn check_cancel(token: &CancellationToken) -> Result<()> {
    if token.is_cancelled() {
        Err(Error::new("spill execution cancelled"))
    } else {
        Ok(())
    }
}

/// Append-only relation construction. I/O failures poison this builder; a
/// rejected oversized row leaves previously accepted rows intact.
pub struct RelationBuilder {
    writer: Option<BufWriter<File>>,
    lease: Arc<Lease>,
    config: Config,
    token: CancellationToken,
    rows: u64,
    bytes: u64,
    failed: bool,
}
impl RelationBuilder {
    pub fn new(config: Config) -> Result<Self> {
        Self::with_cancellation(config, CancellationToken::new())
    }
    pub fn with_cancellation(config: Config, token: CancellationToken) -> Result<Self> {
        let config = config.validate()?;
        check_cancel(&token)?;
        let (lease, file) = temporary()?;
        lease.charge(MAGIC.len() as u64)?;
        let mut writer = BufWriter::new(file);
        writer.write_all(MAGIC)?;
        Ok(Self {
            writer: Some(writer),
            lease,
            config,
            token,
            rows: 0,
            bytes: MAGIC.len() as u64,
            failed: false,
        })
    }
    pub fn push(&mut self, row: &[Value]) -> Result<()> {
        check_cancel(&self.token)?;
        if self.failed {
            return Err(Error::new(
                "spill builder requires discard after I/O failure",
            ));
        }
        let payload = encode(row, self.config.max_row_bytes)?;
        let next_rows = self
            .rows
            .checked_add(1)
            .ok_or_else(|| Error::new("spill row count overflow"))?;
        let next_bytes = self
            .bytes
            .checked_add(payload.len() as u64)
            .and_then(|n| n.checked_add(12))
            .ok_or_else(|| Error::new("spill size overflow"))?;
        self.lease.charge(next_bytes - self.bytes)?;
        let writer = self.writer.as_mut().expect("unfinished builder");
        self.failed = true;
        writer.write_all(&(payload.len() as u64).to_le_bytes())?;
        writer.write_all(&checksum(&payload).to_le_bytes())?;
        writer.write_all(&payload)?;
        self.failed = false;
        self.rows = next_rows;
        self.bytes = next_bytes;
        Ok(())
    }
    pub fn finish(mut self) -> Result<Relation> {
        check_cancel(&self.token)?;
        if self.failed {
            return Err(Error::new(
                "spill builder requires discard after I/O failure",
            ));
        }
        self.writer.as_mut().expect("unfinished builder").flush()?;
        // Close before the final lease can be dropped, including on Windows.
        self.writer.take();
        Ok(Relation {
            lease: self.lease.clone(),
            config: self.config,
            token: self.token.clone(),
            rows: self.rows,
            bytes: self.bytes,
        })
    }
}

/// Immutable temporary rows. Clones and iterators share the cleanup lease.
#[derive(Clone)]
pub struct Relation {
    lease: Arc<Lease>,
    config: Config,
    token: CancellationToken,
    rows: u64,
    bytes: u64,
}
impl Relation {
    pub fn len(&self) -> u64 {
        self.rows
    }
    pub fn is_empty(&self) -> bool {
        self.rows == 0
    }
    pub fn bytes(&self) -> u64 {
        self.bytes
    }
    /// Diagnostic path only. Mutating a live relation invalidates its readers.
    pub fn file_path(&self) -> &Path {
        &self.lease.file
    }
    pub fn iter(&self) -> Result<RowIter> {
        check_cancel(&self.token)?;
        let mut reader = BufReader::new(File::open(&self.lease.file)?);
        let mut magic = [0; 8];
        reader.read_exact(&mut magic)?;
        if &magic != MAGIC {
            return Err(Error::new("invalid spill header"));
        }
        Ok(RowIter {
            reader: Some(reader),
            _lease: self.lease.clone(),
            token: self.token.clone(),
            max: self.config.max_row_bytes,
            remaining: self.rows,
            bytes_left: self.bytes - 8,
        })
    }
    fn builder(&self) -> Result<RelationBuilder> {
        RelationBuilder::with_cancellation(self.config, self.token.clone())
    }
    // Read at most two rows at once. Ordered inputs (e.g. an index scan or
    // a preceding GROUP BY) need no new scratch files. On most unordered
    // inputs the first inversion ends this check after only a few records.
    fn adjacent(&self, requires_work: impl Fn(&Row, &Row) -> bool) -> Result<bool> {
        let mut rows = self.iter()?;
        let Some(mut previous) = rows.next().transpose()? else {
            return Ok(false);
        };
        for row in rows {
            let row = row?;
            if requires_work(&previous, &row) {
                check_cancel(&self.token)?;
                return Ok(true);
            }
            previous = row;
        }
        check_cancel(&self.token)?;
        Ok(false)
    }
    /// Stable external merge sort. Run descriptors are bounded to 64 levels of
    /// at most fan-in minus one handles, rather than a relation-sized run list.
    pub fn sort_by<F>(&self, compare: F) -> Result<Self>
    where
        F: Fn(&Row, &Row) -> Ordering,
    {
        if !self.adjacent(|left, right| compare(left, right).is_gt())? {
            return Ok(self.clone());
        }
        let mut levels: Vec<Vec<Relation>> = (0..LEVELS).map(|_| Vec::new()).collect();
        let mut buffer = Vec::new();
        let mut used = 0usize;
        let mut reservation = SortReservation::empty(resources::active());
        for row in self.iter()? {
            let row = row?;
            let resident = resident_bytes(&row);
            let charge = owned_row_bytes(&row);
            let mut flush = !buffer.is_empty()
                && used.saturating_add(resident) > self.config.run_bytes;
            if !flush {
                match reservation.grow(charge) {
                    Ok(()) => {}
                    Err(_) if !buffer.is_empty() => flush = true,
                    Err(error) => return Err(error),
                }
            }
            if flush {
                let run = self.write_run(&mut buffer, &compare, &mut reservation)?;
                self.insert_run(&mut levels, run, &compare)?;
                used = 0;
                reservation.grow(charge)?;
            }
            used = used.saturating_add(resident);
            buffer.push(row);
        }
        if !buffer.is_empty() {
            let run = self.write_run(&mut buffer, &compare, &mut reservation)?;
            self.insert_run(&mut levels, run, &compare)?;
        }
        drop(reservation);
        // Higher levels cover older contiguous input; concatenate their run
        // descriptors in that order to preserve input order across equal keys.
        let mut pending = Vec::new();
        for level in levels.into_iter().rev() {
            for run in level {
                pending.push(run);
                if pending.len() == self.config.merge_fan_in {
                    let merged = self.merge(&pending, &compare)?;
                    pending.clear();
                    pending.push(merged);
                }
            }
        }
        if pending.is_empty() {
            self.builder()?.finish()
        } else if pending.len() == 1 {
            Ok(pending.pop().expect("one run"))
        } else {
            self.merge(&pending, &compare)
        }
    }
    fn write_run<F>(
        &self,
        rows: &mut Vec<Row>,
        compare: &F,
        reservation: &mut SortReservation,
    ) -> Result<Self>
    where
        F: Fn(&Row, &Row) -> Ordering,
    {
        check_cancel(&self.token)?;
        let scratch = rows.len().saturating_mul(std::mem::size_of::<Row>());
        reservation.grow(scratch)?;
        rows.sort_by(compare);
        reservation.release(scratch);
        let mut writer = self.builder()?;
        for row in rows.drain(..) {
            let charge = owned_row_bytes(&row);
            writer.push(&row)?;
            drop(row);
            reservation.release(charge);
        }
        rows.clear();
        writer.finish()
    }
    fn insert_run<F>(&self, levels: &mut [Vec<Self>], mut run: Self, compare: &F) -> Result<()>
    where
        F: Fn(&Row, &Row) -> Ordering,
    {
        for level in levels {
            level.push(run);
            if level.len() < self.config.merge_fan_in {
                return Ok(());
            }
            run = self.merge(level, compare)?;
            level.clear();
        }
        Err(Error::new("spill merge level overflow"))
    }
    fn merge<F>(&self, runs: &[Self], compare: &F) -> Result<Self>
    where
        F: Fn(&Row, &Row) -> Ordering,
    {
        let mut reservation = SortReservation::empty(resources::active());
        let mut readers = runs.iter().map(Self::iter).collect::<Result<Vec<_>>>()?;
        let mut heads: Vec<Option<Row>> = Vec::with_capacity(readers.len());
        for reader in readers.iter_mut() {
            let next = reader.next().transpose()?;
            if let Some(row) = &next {
                reservation.grow(owned_row_bytes(row))?;
            }
            heads.push(next);
        }
        let mut writer = self.builder()?;
        loop {
            check_cancel(&self.token)?;
            let mut best: Option<usize> = None;
            for (i, row) in heads.iter().enumerate() {
                if let Some(row) = row {
                    if best.is_none_or(|j| {
                        compare(row, heads[j].as_ref().expect("head")) == Ordering::Less
                    }) {
                        best = Some(i);
                    }
                }
            }
            let Some(i) = best else {
                break;
            };
            let row = heads[i].take().expect("head");
            let charge = owned_row_bytes(&row);
            writer.push(&row)?;
            drop(row);
            reservation.release(charge);
            let next = readers[i].next().transpose()?;
            if let Some(row) = &next {
                reservation.grow(owned_row_bytes(row))?;
            }
            heads[i] = next;
        }
        writer.finish()
    }
    /// Remove adjacent equal keys from a relation already sorted by this
    /// comparator, retaining the first (stable) representative.
    pub fn dedup_sorted_by<F>(&self, compare: F) -> Result<Self>
    where
        F: Fn(&Row, &Row) -> Ordering,
    {
        if !self.adjacent(|left, right| compare(left, right).is_eq())? {
            return Ok(self.clone());
        }
        let mut reservation = SortReservation::empty(resources::active());
        let mut writer = self.builder()?;
        let mut previous: Option<Row> = None;
        for row in self.iter()? {
            let row = row?;
            if previous
                .as_ref()
                .is_none_or(|old| compare(old, &row) != Ordering::Equal)
            {
                writer.push(&row)?;
                let charge = owned_row_bytes(&row);
                reservation.grow(charge)?;
                if let Some(old) = previous.replace(row) {
                    let old_charge = owned_row_bytes(&old);
                    drop(old);
                    reservation.release(old_charge);
                }
            }
        }
        writer.finish()
    }
}

fn read_record(reader: &mut BufReader<File>, max: usize, bytes_left: &mut u64) -> Result<Row> {
    let mut header = [0; 12];
    reader.read_exact(&mut header)?;
    let len = u64::from_le_bytes(header[..8].try_into().expect("header width"));
    if len > max as u64 || len.checked_add(12).is_none_or(|n| n > *bytes_left) {
        return Err(Error::new("invalid spill record length"));
    }
    let mut bytes = vec![0; len as usize];
    reader.read_exact(&mut bytes)?;
    if checksum(&bytes) != u32::from_le_bytes(header[8..].try_into().expect("checksum width")) {
        return Err(Error::new("spill record checksum mismatch"));
    }
    let row = decode(&bytes, max)?;
    *bytes_left -= len + 12;
    Ok(row)
}

/// An independent sequential reader. Every read/decode/cancellation error is
/// terminal; remaining owners continue to retain the underlying scratch file.
pub struct RowIter {
    reader: Option<BufReader<File>>,
    _lease: Arc<Lease>,
    token: CancellationToken,
    max: usize,
    remaining: u64,
    bytes_left: u64,
}
impl Iterator for RowIter {
    type Item = Result<Row>;
    fn next(&mut self) -> Option<Self::Item> {
        self.reader.as_ref()?;
        let result = (|| {
            check_cancel(&self.token)?;
            if self.remaining == 0 {
                let mut extra = [0];
                if self.bytes_left != 0
                    || self.reader.as_mut().expect("reader").read(&mut extra)? != 0
                {
                    return Err(Error::new("trailing spill data"));
                }
                return Ok(None);
            }
            let row = read_record(
                self.reader.as_mut().expect("reader"),
                self.max,
                &mut self.bytes_left,
            )?;
            self.remaining -= 1;
            Ok(Some(row))
        })();
        match result {
            Ok(Some(row)) => Some(Ok(row)),
            Ok(None) => {
                self.reader.take();
                None
            }
            Err(error) => {
                self.reader.take();
                Some(Err(error))
            }
        }
    }
}
impl std::iter::FusedIterator for RowIter {}

pub(crate) fn resident_bytes(row: &[Value]) -> usize {
    row.iter().fold(
        std::mem::size_of::<Row>() + std::mem::size_of_val(row),
        |n, v| {
            n.saturating_add(match v {
                Value::Text(s) => s.capacity(),
                Value::Blob(b) => b.capacity(),
                _ => 0,
            })
        },
    )
}
/// Resident bytes of an owned row, using the row vector's real capacity.
pub(crate) fn owned_row_bytes(row: &Row) -> usize {
    std::mem::size_of::<Row>()
        .saturating_add(
            row.capacity()
                .saturating_mul(std::mem::size_of::<Value>()),
        )
        .saturating_add(row.iter().fold(0usize, |n, v| {
            n.saturating_add(match v {
                Value::Text(s) => s.capacity(),
                Value::Blob(b) => b.capacity(),
                _ => 0,
            })
        }))
}
fn encoded_len(row: &[Value]) -> Option<usize> {
    row.iter().try_fold(8usize, |n, v| {
        n.checked_add(match v {
            Value::Null => 1,
            Value::Boolean(_) => 2,
            Value::Integer(_) | Value::Real(_) => 9,
            Value::Text(s) => 9usize.checked_add(s.len())?,
            Value::Blob(b) => 9usize.checked_add(b.len())?,
        })
    })
}
fn encode(row: &[Value], max: usize) -> Result<Vec<u8>> {
    if resident_bytes(row) > max {
        return Err(Error::new("spill decoded row exceeds byte bound"));
    }
    let len = encoded_len(row)
        .filter(|&n| n <= max)
        .ok_or_else(|| Error::new("spill row exceeds byte bound"))?;
    let mut bytes = Vec::with_capacity(len);
    bytes.extend_from_slice(&(row.len() as u64).to_le_bytes());
    for value in row {
        match value {
            Value::Null => bytes.push(0),
            Value::Boolean(b) => {
                bytes.push(1);
                bytes.push(u8::from(*b));
            }
            Value::Integer(n) => {
                bytes.push(2);
                bytes.extend_from_slice(&n.to_le_bytes());
            }
            Value::Real(n) => {
                bytes.push(3);
                bytes.extend_from_slice(&n.to_bits().to_le_bytes());
            }
            Value::Text(s) => {
                bytes.push(4);
                bytes.extend_from_slice(&(s.len() as u64).to_le_bytes());
                bytes.extend_from_slice(s.as_bytes());
            }
            Value::Blob(b) => {
                bytes.push(5);
                bytes.extend_from_slice(&(b.len() as u64).to_le_bytes());
                bytes.extend_from_slice(b);
            }
        }
    }
    Ok(bytes)
}
fn decode(mut bytes: &[u8], max: usize) -> Result<Row> {
    fn take<'a>(bytes: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
        if n > bytes.len() {
            return Err(Error::new("truncated spill row"));
        }
        let (head, tail) = bytes.split_at(n);
        *bytes = tail;
        Ok(head)
    }
    fn number(bytes: &mut &[u8]) -> Result<u64> {
        Ok(u64::from_le_bytes(
            take(bytes, 8)?.try_into().expect("number width"),
        ))
    }
    let count =
        usize::try_from(number(&mut bytes)?).map_err(|_| Error::new("spill row width overflow"))?;
    if count > bytes.len() {
        return Err(Error::new("invalid spill row width"));
    }
    let mut resident = count
        .checked_mul(std::mem::size_of::<Value>())
        .and_then(|n| n.checked_add(std::mem::size_of::<Row>()))
        .filter(|&n| n <= max)
        .ok_or_else(|| Error::new("spill decoded row exceeds byte bound"))?;
    let mut row = Vec::with_capacity(count);
    for _ in 0..count {
        let tag = take(&mut bytes, 1)?[0];
        row.push(match tag {
            0 => Value::Null,
            1 => match take(&mut bytes, 1)?[0] {
                0 => Value::Boolean(false),
                1 => Value::Boolean(true),
                _ => return Err(Error::new("invalid spill boolean")),
            },
            2 => Value::Integer(i64::from_le_bytes(
                take(&mut bytes, 8)?.try_into().expect("integer width"),
            )),
            3 => Value::Real(f64::from_bits(number(&mut bytes)?)),
            4 | 5 => {
                let len = usize::try_from(number(&mut bytes)?)
                    .map_err(|_| Error::new("spill value length overflow"))?;
                resident = resident
                    .checked_add(len)
                    .filter(|&n| n <= max)
                    .ok_or_else(|| Error::new("spill decoded row exceeds byte bound"))?;
                let value = take(&mut bytes, len)?;
                if tag == 4 {
                    Value::Text(
                        std::str::from_utf8(value)
                            .map_err(|_| Error::new("invalid spill UTF-8"))?
                            .into(),
                    )
                } else {
                    Value::Blob(value.to_vec())
                }
            }
            _ => return Err(Error::new("invalid spill value tag")),
        });
    }
    if !bytes.is_empty() {
        return Err(Error::new("trailing spill row bytes"));
    }
    Ok(row)
}
